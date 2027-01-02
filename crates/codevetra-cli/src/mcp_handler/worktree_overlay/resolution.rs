//! Give names a meaning across the overlay and the index.
//!
//! The worktree is not resolved as a project, so references are matched by name.
//! Every index read is bound to the generation the overlay was compared with.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use codevetra_agent::{ExtractedReference, ExtractedSymbol};
use codevetra_db::{
    CurrentGenerationLookup, CurrentSymbolRecord, CurrentSymbolSetLookup, ExactTextLookup,
    NativeDatabase,
};
use codevetra_domain::{GenerationId, NormalizedPath, SymbolId, SymbolKind};
use codevetra_mcp::ToolError;
use codevetra_search::ExactTextQuery;
use serde_json::{Value, json};

use super::{
    super::{
        CodeVetraMcpHandler,
        worktree_scope::{self, Scope},
    },
    Overlay,
    evidence::{Parsed, symbol_row},
    index_error,
    query::{NameRule, Query},
};

/// Distinct names looked up in the index for one reply.
const MAXIMUM_INDEX_LOOKUPS: usize = 32;
/// Indexed declarations listed for one name.
const INDEX_CANDIDATES: u16 = 5;

/// The index, at the one generation this reply may use.
struct FencedIndex<'request> {
    database: &'request NativeDatabase,
    generation: &'request GenerationId,
}

impl<'request> FencedIndex<'request> {
    fn of(overlay: &'request Overlay, handler: &'request CodeVetraMcpHandler) -> Option<Self> {
        Some(Self {
            database: handler.runtime.database(),
            generation: &overlay.changes.index.as_ref()?.generation_id,
        })
    }

    fn lookup<'text>(&'text self, name: &'text str, limit: u16) -> Option<ExactTextLookup<'text>> {
        // A reference can carry text that no indexed name holds.
        ExactTextQuery::new(name, limit).ok()?;
        Some(ExactTextLookup::new(
            CurrentGenerationLookup::new(self.database.project_id(), self.generation),
            name,
            limit,
        ))
    }

    async fn by_ids(&self, ids: &[SymbolId]) -> Result<Vec<CurrentSymbolRecord>, ToolError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.database
            .current_symbols_by_ids(CurrentSymbolSetLookup::new(
                self.database.project_id(),
                self.generation,
                ids,
            ))
            .await
            .map_err(index_error)
    }

    /// The declarations the ranked name rule finds, best rank only.
    async fn ranked(
        &self,
        name: &str,
        kind: Option<SymbolKind>,
        scope: Option<Arc<Scope>>,
    ) -> Result<Vec<CurrentSymbolRecord>, ToolError> {
        let Some(lookup) = self.lookup(name, INDEX_CANDIDATES) else {
            return Ok(Vec::new());
        };
        self.database
            .resolve_current_symbols_by_name(lookup, kind, move |path| {
                scope.as_ref().is_some_and(|scope| scope.declares(path))
            })
            .await
            .map_err(index_error)
    }

    async fn named(&self, name: &str) -> Result<Vec<CurrentSymbolRecord>, ToolError> {
        let Some(lookup) = self.lookup(name, INDEX_CANDIDATES + 1) else {
            return Ok(Vec::new());
        };
        self.database
            .exact_current_symbols_by_name(lookup)
            .await
            .map_err(index_error)
    }
}

/// How well a declaration matches a requested name: exact spelling, then declared path.
/// Derived ordering puts the better match last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    exact: bool,
    declared: bool,
}

struct Requested {
    name: String,
    best: Option<Rank>,
}

/// The symbols a call names, and every name that references to them can use.
#[derive(Default)]
pub(super) struct Names {
    kind: Option<SymbolKind>,
    ids: BTreeSet<String>,
    requested: Vec<Requested>,
    simple: BTreeSet<String>,
    ranked: bool,
    scope: Option<Arc<Scope>>,
}

impl Names {
    pub(super) async fn resolve(
        overlay: &Overlay,
        handler: &CodeVetraMcpHandler,
        files: &[Parsed<'_>],
    ) -> Result<Self, ToolError> {
        let no_rule = NameRule::default();
        let (names, rule) = match &overlay.query {
            Query::Symbols { names, rule, .. } => (names.as_slice(), rule),
            Query::References(name) => (std::slice::from_ref(name), &no_rule),
            _ => return Ok(Self::default()),
        };
        let (ids, names): (Vec<_>, Vec<_>) = names
            .iter()
            .partition(|name| SymbolId::parse(name.as_str()).is_ok());
        let mut resolved = Self {
            kind: rule.kind.as_deref().and_then(SymbolKind::from_stable_str),
            simple: names
                .iter()
                .map(|name| simple_name(name).to_owned())
                .collect(),
            requested: names
                .into_iter()
                .map(|name| Requested {
                    name: name.clone(),
                    best: None,
                })
                .collect(),
            ranked: rule.ranked,
            scope: worktree_scope::active(),
            ids: ids.iter().map(|id| (*id).clone()).collect(),
        };
        if let Some(index) = FencedIndex::of(overlay, handler) {
            resolved.add_indexed(&index, overlay).await?;
        }
        resolved.add_overlay(files);
        Ok(resolved)
    }

    /// Turn requested identities into names, because references only carry names, and
    /// learn how well the index itself answers every requested name.
    async fn add_indexed(
        &mut self,
        index: &FencedIndex<'_>,
        overlay: &Overlay,
    ) -> Result<(), ToolError> {
        let ids = self
            .ids
            .iter()
            .filter_map(|id| SymbolId::parse(id).ok())
            .collect::<Vec<_>>();
        for symbol in index.by_ids(&ids).await? {
            self.simple
                .insert(simple_name(symbol.qualified_name()).to_owned());
        }
        if !self.ranked {
            return Ok(());
        }
        for position in 0..self.requested.len().min(MAXIMUM_INDEX_LOOKUPS) {
            let name = self.requested[position].name.clone();
            for symbol in index.ranked(&name, self.kind, self.scope.clone()).await? {
                // The worktree replaced or deleted this declaration's file.
                if overlay.supersedes(symbol.path()) {
                    continue;
                }
                let full = symbol.qualified_name();
                let rank = self.rank(&name, symbol.path(), &[simple_name(full), full]);
                self.requested[position].best = self.requested[position].best.max(rank);
                self.simple.insert(simple_name(full).to_owned());
            }
        }
        Ok(())
    }

    fn add_overlay(&mut self, files: &[Parsed<'_>]) {
        for position in 0..self.requested.len() {
            let name = self.requested[position].name.clone();
            let best = files
                .iter()
                .flat_map(|(file, source)| {
                    source
                        .extracted
                        .symbols
                        .iter()
                        .map(|symbol| (&file.path, symbol))
                })
                .filter(|(_, symbol)| self.accepts_kind(symbol))
                .filter_map(|(path, symbol)| self.symbol_rank(&name, path, symbol))
                .max();
            self.requested[position].best = self.requested[position].best.max(best);
        }
        let declared = files
            .iter()
            .flat_map(|(file, source)| {
                source
                    .extracted
                    .symbols
                    .iter()
                    .map(|symbol| (&file.path, symbol))
            })
            .filter(|(path, symbol)| self.declares(path, symbol))
            .map(|(_, symbol)| symbol.name.clone())
            .collect::<Vec<_>>();
        self.simple.extend(declared);
    }

    fn accepts_kind(&self, symbol: &ExtractedSymbol) -> bool {
        self.kind.is_none_or(|kind| kind == symbol.kind)
    }

    fn symbol_rank(
        &self,
        name: &str,
        path: &NormalizedPath,
        symbol: &ExtractedSymbol,
    ) -> Option<Rank> {
        self.rank(name, path, &[&symbol.name, &symbol.qualified_name])
    }

    fn rank(&self, name: &str, path: &NormalizedPath, spellings: &[&str]) -> Option<Rank> {
        let exact = spellings.contains(&name);
        let matches = exact
            || (self.ranked
                && spellings
                    .iter()
                    .any(|spelling| same_ignoring_case(name, spelling)));
        matches.then(|| Rank {
            exact,
            declared: self.ranked
                && self
                    .scope
                    .as_ref()
                    .is_some_and(|scope| scope.declares(path)),
        })
    }

    /// Whether the call names this worktree declaration, by the rule of its tool.
    pub(super) fn declares(&self, path: &NormalizedPath, symbol: &ExtractedSymbol) -> bool {
        self.accepts_kind(symbol)
            && (self.ids.contains(symbol.id.as_str())
                || self.requested.iter().any(|requested| {
                    let rank = self.symbol_rank(&requested.name, path, symbol);
                    rank.is_some() && rank == requested.best
                }))
    }

    pub(super) fn targets(&self, reference: &ExtractedReference) -> bool {
        self.simple.contains(simple_name(target_name(reference)))
    }
}

fn same_ignoring_case(left: &str, right: &str) -> bool {
    left.chars()
        .flat_map(char::to_lowercase)
        .eq(right.chars().flat_map(char::to_lowercase))
}

pub(super) fn target_name(reference: &ExtractedReference) -> &str {
    reference
        .resolution_name
        .as_deref()
        .unwrap_or(&reference.name)
}

pub(super) fn simple_name(name: &str) -> &str {
    name.rsplit([':', '.', '#', '/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(name)
}

/// Declarations that a reference name can mean, with the origin of each.
#[derive(Default)]
pub(super) struct Targets {
    by_name: BTreeMap<String, Vec<Value>>,
    /// Whether some names were not looked up, or have more declarations than listed.
    pub(super) incomplete: bool,
}

impl Targets {
    pub(super) async fn resolve(
        overlay: &Overlay,
        handler: &CodeVetraMcpHandler,
        files: &[Parsed<'_>],
        references: &[(Parsed<'_>, &ExtractedReference)],
    ) -> Result<Self, ToolError> {
        let wanted = references
            .iter()
            .map(|(_, reference)| simple_name(target_name(reference)))
            .collect::<BTreeSet<_>>();
        let mut targets = Self {
            by_name: BTreeMap::new(),
            incomplete: wanted.len() > MAXIMUM_INDEX_LOOKUPS,
        };
        for (file, source) in files {
            for symbol in &source.extracted.symbols {
                if wanted.contains(symbol.name.as_str()) {
                    targets.push(&symbol.name, "overlay", symbol_row(file, symbol));
                }
            }
        }
        if let Some(index) = FencedIndex::of(overlay, handler) {
            for name in wanted.into_iter().take(MAXIMUM_INDEX_LOOKUPS) {
                targets.add_indexed(&index, overlay, name).await?;
            }
        }
        Ok(targets)
    }

    /// The overlay replaces a changed file's indexed declarations.
    async fn add_indexed(
        &mut self,
        index: &FencedIndex<'_>,
        overlay: &Overlay,
        name: &str,
    ) -> Result<(), ToolError> {
        let records = index.named(name).await?;
        self.incomplete |= records.len() > usize::from(INDEX_CANDIDATES);
        for record in records.iter().take(usize::from(INDEX_CANDIDATES)) {
            if overlay.supersedes(record.path()) {
                continue;
            }
            let mut row = json!({
                "symbolId": record.symbol_id(),
                "qualifiedName": record.qualified_name(),
                "path": record.path(),
                "startLine": record.start_line(),
                "endLine": record.end_line(),
            });
            if overlay
                .differing_paths()
                .any(|path| path == record.path().as_str())
            {
                row["scope"] = json!("changed");
            }
            self.push(name, "index", row);
        }
        Ok(())
    }

    fn push(&mut self, name: &str, origin: &str, mut row: Value) {
        row["origin"] = json!(origin);
        self.by_name.entry(name.to_owned()).or_default().push(row);
    }

    pub(super) fn candidates(&self, name: &str) -> &[Value] {
        self.by_name.get(name).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::{Rank, same_ignoring_case, simple_name};

    #[test]
    fn qualified_names_compare_by_their_last_segment() {
        assert_eq!(simple_name("crate::engine::run"), "run");
        assert_eq!(simple_name("Engine.run"), "run");
        assert_eq!(simple_name("run"), "run");
        assert_eq!(simple_name("::"), "::");
    }

    #[test]
    fn an_exact_spelling_outranks_a_declared_path() {
        let exact = Rank {
            exact: true,
            declared: false,
        };
        let declared = Rank {
            exact: false,
            declared: true,
        };
        assert!(exact > declared);
        assert!(same_ignoring_case("OPEN", "open"));
        assert!(!same_ignoring_case("open", "opened"));
    }
}

//! Collect the overlay evidence one call asks about.
//!
//! The worktree is not resolved as a project. References are matched by name, and
//! every candidate says whether it was declared in the overlay or in the index.

use std::collections::BTreeSet;

use codevetra_agent::{ExtractedReference, ExtractedSymbol, WorktreeFile, WorktreeSource};
use codevetra_mcp::ToolError;
use regex::Regex;
use serde_json::{Value, json};

use super::{
    super::CodeVetraMcpHandler,
    Overlay,
    query::{Direction, Query},
    resolution::{Names, Targets, simple_name, target_name},
};

const MAXIMUM_SYMBOLS: usize = 50;
const MAXIMUM_REFERENCES: usize = 100;
const MAXIMUM_MATCHES: usize = 50;
const MAXIMUM_CODE_BYTES: usize = 8 * 1_024;
const MAXIMUM_TOTAL_CODE_BYTES: usize = 48 * 1_024;
const MAXIMUM_MATCH_BYTES: usize = 240;

/// Bounded overlay evidence for one reply.
#[derive(Default)]
pub(super) struct Evidence {
    symbols: Vec<Value>,
    references: Vec<Value>,
    matches: Vec<Value>,
    truncated: bool,
    code_bytes: usize,
}

/// A parsed file together with the source that backs its syntax.
pub(super) type Parsed<'a> = (&'a WorktreeFile, &'a WorktreeSource);

impl Evidence {
    pub(super) async fn collect(
        overlay: &Overlay,
        handler: &CodeVetraMcpHandler,
    ) -> Result<Self, ToolError> {
        let files = overlay.parsed_files().collect::<Vec<_>>();
        let mut evidence = Self::default();
        if files.is_empty() || overlay.query == Query::Unspecific {
            return Ok(evidence);
        }
        let names = Names::resolve(overlay, handler, &files).await?;
        let pattern = overlay.query.pattern();
        let mut references = Vec::new();
        for file in &files {
            evidence.add_symbols(&overlay.query, *file, &names);
            references.extend(selected_references(&overlay.query, *file, &names));
            if let Some(pattern) = &pattern
                && overlay.query.searches(file.0)
            {
                evidence.add_matches(pattern, *file);
            }
        }
        evidence.truncated |= references.len() > MAXIMUM_REFERENCES;
        references.truncate(MAXIMUM_REFERENCES);
        let targets = Targets::resolve(overlay, handler, &files, &references).await?;
        evidence.truncated |= targets.incomplete;
        evidence.references = references
            .into_iter()
            .map(|((file, source), reference)| reference_row(file, source, reference, &targets))
            .collect();
        Ok(evidence)
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.symbols.is_empty() && self.references.is_empty() && self.matches.is_empty()
    }

    pub(super) fn into_json(self) -> Option<Value> {
        if self.is_empty() && !self.truncated {
            return None;
        }
        Some(json!({
            "symbols": self.symbols,
            "references": self.references,
            "matches": self.matches,
            "truncated": self.truncated,
        }))
    }

    fn add_symbols(&mut self, query: &Query, (file, source): Parsed<'_>, names: &Names) {
        let with_code = matches!(query, Query::Symbols { code: true, .. });
        for symbol in &source.extracted.symbols {
            let requested =
                matches!(query, Query::Symbols { .. }) && names.declares(&file.path, symbol);
            if !requested && !query.selects(file, symbol) {
                continue;
            }
            if self.symbols.len() == MAXIMUM_SYMBOLS {
                self.truncated = true;
                return;
            }
            let mut row = symbol_row(file, symbol);
            row["evidence"] = json!("overlay");
            row["language"] = json!(source.extracted.language);
            row["signature"] = json!(symbol.signature);
            if with_code {
                self.add_code(&mut row, symbol, &source.text);
            }
            self.symbols.push(row);
        }
    }

    fn add_code(&mut self, row: &mut Value, symbol: &ExtractedSymbol, source: &str) {
        let range = usize::try_from(symbol.span.start_byte())
            .ok()
            .zip(usize::try_from(symbol.span.end_byte()).ok());
        let Some(code) = range.and_then(|(start, end)| source.get(start..end)) else {
            return;
        };
        let limit =
            MAXIMUM_CODE_BYTES.min(MAXIMUM_TOTAL_CODE_BYTES.saturating_sub(self.code_bytes));
        let end = code.floor_char_boundary(limit);
        self.code_bytes += end;
        row["code"] = json!(&code[..end]);
        row["codeTruncated"] = json!(end < code.len());
    }

    fn add_matches(&mut self, pattern: &Regex, (file, source): Parsed<'_>) {
        for (number, line) in (1_u32..).zip(source.text.lines()) {
            if !pattern.is_match(line) {
                continue;
            }
            if self.matches.len() == MAXIMUM_MATCHES {
                self.truncated = true;
                return;
            }
            let line = line.trim();
            self.matches.push(json!({
                "path": file.path,
                "line": number,
                "text": &line[..line.floor_char_boundary(MAXIMUM_MATCH_BYTES)],
                "evidence": "overlay",
            }));
        }
    }
}

fn selected_references<'a>(
    query: &Query,
    (file, source): Parsed<'a>,
    names: &Names,
) -> Vec<(Parsed<'a>, &'a ExtractedReference)> {
    let (incoming, outgoing) = match query {
        Query::Symbols { direction, .. } => (
            *direction != Direction::Outgoing,
            *direction != Direction::Incoming,
        ),
        Query::References(_) => (true, false),
        _ => return Vec::new(),
    };
    let owners = source
        .extracted
        .symbols
        .iter()
        .filter(|symbol| outgoing && names.declares(&file.path, symbol))
        .map(|symbol| &symbol.id)
        .collect::<BTreeSet<_>>();
    source
        .extracted
        .references
        .iter()
        .filter(|reference| {
            (incoming && names.targets(reference))
                || reference
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owners.contains(owner))
        })
        .map(|reference| ((file, source), reference))
        .collect()
}

pub(super) fn symbol_row(file: &WorktreeFile, symbol: &ExtractedSymbol) -> Value {
    json!({
        "symbolId": symbol.id,
        "name": symbol.name,
        "qualifiedName": symbol.qualified_name,
        "kind": symbol.kind,
        "path": file.path,
        "startLine": symbol.span.start_line(),
        "endLine": symbol.span.end_line(),
    })
}

fn reference_row(
    file: &WorktreeFile,
    source: &WorktreeSource,
    reference: &ExtractedReference,
    targets: &Targets,
) -> Value {
    let owner = reference.owner.as_ref().and_then(|owner| {
        source
            .extracted
            .symbols
            .iter()
            .find(|symbol| symbol.id == *owner)
    });
    let candidates = targets.candidates(simple_name(target_name(reference)));
    json!({
        "kind": reference.kind,
        "path": file.path,
        "line": reference.span.start_line(),
        "from": owner.map(|symbol| symbol_row(file, symbol)),
        "to": {"name": reference.name, "candidates": candidates},
        "resolution": if candidates.is_empty() { "unresolved" } else { "name" },
        "evidence": "overlay",
    })
}

/// Compact lines for replies that are not rendered as JSON.
pub(super) fn text_lines(evidence: &Value) -> Vec<String> {
    let rows = |key: &str| {
        evidence
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let field = |row: &Value, pointer: &str| {
        row.pointer(pointer).map_or_default(|value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        })
    };
    let mut lines = rows("symbols")
        .map(|row| {
            format!(
                "[overlay] {} {} {}:{}",
                field(row, "/kind"),
                field(row, "/qualifiedName"),
                field(row, "/path"),
                field(row, "/startLine")
            )
        })
        .collect::<Vec<_>>();
    lines.extend(rows("references").map(|row| {
        format!(
            "[overlay] {} {} {} {}:{}",
            field(row, "/from/qualifiedName"),
            field(row, "/kind"),
            field(row, "/to/name"),
            field(row, "/path"),
            field(row, "/line")
        )
    }));
    lines.extend(rows("matches").map(|row| {
        format!(
            "[overlay] {}:{} {}",
            field(row, "/path"),
            field(row, "/line"),
            field(row, "/text")
        )
    }));
    lines
}

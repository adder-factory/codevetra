//! What one call asks about, reduced to the parts the overlay can answer.

use std::collections::BTreeSet;

use codevetra_agent::{ExtractedSymbol, WorktreeFile};
use codevetra_mcp::ToolCall;
use codevetra_search::{ParsedQualifiedQuery, parse_qualified_query};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};

use super::super::{
    AFFECTED_TOOL, ASK_TOOL, CONTEXT_TOOL, EXPLORE_TOOL, FILES_TOOL, FIND_TOOL, GRAPH_TOOL,
    NODE_TOOL, REVIEW_TOOL, TESTS_FOR_TOOL,
};

const MAXIMUM_PATTERN_BYTES: usize = 1_048_576;
const MINIMUM_TERM_BYTES: usize = 3;
const MAXIMUM_TERMS: usize = 16;

/// Which references of a named symbol a call asks about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Incoming,
    Outgoing,
    Both,
}

/// How the called tool resolves a symbol name in the index.
/// Worktree declarations are selected by the same rule.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct NameRule {
    /// The only symbol kind the call accepts.
    pub(super) kind: Option<String>,
    /// Whether a name in another case answers when no exact spelling does, and paths
    /// the caller declared win a tie. Only `node` resolves names like this.
    pub(super) ranked: bool,
}

/// What a call asks about, reduced to the parts the overlay can answer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Query {
    /// The call has no subject the overlay can select evidence for.
    Unspecific,
    /// Exact symbol names or stable identities.
    Symbols {
        names: Vec<String>,
        rule: NameRule,
        direction: Direction,
        code: bool,
    },
    /// Declarations that pass the filters, and have this name if one is given.
    Name {
        exact: Option<String>,
        filters: Filters,
    },
    /// References to this name.
    References(String),
    /// Source lines matching this regular expression.
    Content {
        pattern: String,
        case_sensitive: bool,
        filters: Filters,
    },
    /// Declarations that pass the filters and whose name contains any of these words.
    Words {
        words: Vec<String>,
        filters: Filters,
    },
    /// Declarations in changed files, optionally limited to these paths.
    Files(Vec<String>),
    /// Tests of changed files, optionally limited to these paths.
    Tests {
        paths: Vec<String>,
        /// Glob that the path of a reported test must match.
        filter: Option<String>,
    },
}

/// Hard filters the indexed search applies, in the spelling it compares.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Filters {
    kinds: Vec<String>,
    languages: Vec<String>,
    directory: Option<String>,
    paths: Vec<String>,
    names: Vec<String>,
    signatures: Vec<String>,
}

fn text(arguments: &Map<String, Value>, key: &str) -> Option<String> {
    arguments.get(key)?.as_str().map(str::to_owned)
}

fn texts(arguments: &Map<String, Value>, key: &str) -> Vec<String> {
    arguments
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn flag(arguments: &Map<String, Value>, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool) == Some(true)
}

fn contains_any(value: &str, filters: &[String]) -> bool {
    filters.is_empty() || {
        let value = value.to_lowercase();
        filters.iter().any(|filter| value.contains(filter))
    }
}

impl Filters {
    fn from_arguments(arguments: &Map<String, Value>) -> Self {
        Self {
            kinds: text(arguments, "kind").into_iter().collect(),
            languages: ["languageFilter", "language"]
                .iter()
                .filter_map(|key| text(arguments, key))
                .map(|language| language.to_ascii_lowercase())
                .collect(),
            directory: text(arguments, "pathFilter"),
            ..Self::default()
        }
    }

    fn with_qualifiers(mut self, parsed: &ParsedQualifiedQuery) -> Self {
        let lowercase =
            |values: &[String]| values.iter().map(|value| value.to_lowercase()).collect();
        self.kinds.extend_from_slice(parsed.kinds());
        self.languages.extend_from_slice(parsed.languages());
        self.paths = lowercase(parsed.path_filters());
        self.names = lowercase(parsed.name_filters());
        self.signatures = lowercase(parsed.signature_filters());
        self
    }

    fn admits_file(&self, file: &WorktreeFile) -> bool {
        let path = file.path.as_str();
        let in_directory = self.directory.as_deref().is_none_or(|directory| {
            path.strip_prefix(directory.trim_end_matches('/'))
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        let in_language = self.languages.is_empty()
            || file.source.as_ref().is_some_and(|source| {
                let language = source.extracted.language.as_str();
                self.languages.iter().any(|wanted| wanted == language)
            });
        in_directory && in_language && contains_any(path, &self.paths)
    }

    fn admits(&self, file: &WorktreeFile, symbol: &ExtractedSymbol) -> bool {
        (self.kinds.is_empty() || self.kinds.iter().any(|kind| kind == symbol.kind.as_str()))
            && contains_any(&symbol.name, &self.names)
            && contains_any(
                symbol.signature.as_deref().unwrap_or_default(),
                &self.signatures,
            )
            && self.admits_file(file)
    }
}

impl Query {
    pub(super) fn from_call(call: &ToolCall) -> Self {
        let arguments = &call.arguments;
        match call.name.as_str() {
            NODE_TOOL => Self::symbols(
                arguments,
                &["symbol", "symbolId"],
                Direction::Both,
                NameRule {
                    kind: text(arguments, "kind"),
                    ranked: true,
                },
            ),
            GRAPH_TOOL => Self::symbols(
                arguments,
                &["start", "symbolId", "to", "toSymbolId"],
                match arguments.get("direction").and_then(Value::as_str) {
                    Some("callees") => Direction::Outgoing,
                    Some("both" | "path" | "similar") => Direction::Both,
                    _ => Direction::Incoming,
                },
                NameRule::default(),
            ),
            FIND_TOOL => Self::find(arguments),
            CONTEXT_TOOL | EXPLORE_TOOL | ASK_TOOL => ["task", "query", "question"]
                .iter()
                .find_map(|key| text(arguments, key))
                .map_or(Self::Unspecific, |text| {
                    Self::words(&text, Filters::default())
                }),
            AFFECTED_TOOL | TESTS_FOR_TOOL => {
                let symbols = Self::symbols(
                    arguments,
                    &["symbol", "symbolId"],
                    Direction::Incoming,
                    NameRule::default(),
                );
                if symbols == Self::Unspecific {
                    Self::Tests {
                        paths: texts(arguments, "files"),
                        filter: text(arguments, "filter"),
                    }
                } else {
                    symbols
                }
            }
            REVIEW_TOOL => Self::Files(texts(arguments, "files")),
            FILES_TOOL => {
                text(arguments, "file").map_or(Self::Unspecific, |file| Self::Files(vec![file]))
            }
            _ => Self::Unspecific,
        }
    }

    fn symbols(
        arguments: &Map<String, Value>,
        keys: &[&str],
        direction: Direction,
        rule: NameRule,
    ) -> Self {
        let names = keys
            .iter()
            .filter_map(|key| text(arguments, key))
            .chain(texts(arguments, "symbols"))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Self::Unspecific;
        }
        Self::Symbols {
            names,
            rule,
            direction,
            code: flag(arguments, "code") || arguments.contains_key("detail"),
        }
    }

    fn find(arguments: &Map<String, Value>) -> Self {
        let axis = arguments.get("by").and_then(Value::as_str);
        let Some(query) = ["query", "symbol", "key"]
            .iter()
            .find_map(|key| text(arguments, key))
        else {
            return Self::Unspecific;
        };
        let filters = Filters::from_arguments(arguments);
        match axis {
            Some("name") => match arguments.get("mode").and_then(Value::as_str) {
                None | Some("exact") => Self::name(&query, filters),
                Some(_) => Self::words(&query, filters),
            },
            Some("reference") => Self::References(query),
            Some("path") => Self::Files(vec![query]),
            Some("content") => Self::Content {
                pattern: query,
                case_sensitive: flag(arguments, "caseSensitive"),
                filters,
            },
            Some("env" | "sql" | "build") => Self::Content {
                pattern: regex::escape(&query),
                case_sensitive: true,
                filters,
            },
            _ => Self::words(&query, filters),
        }
    }

    /// The index compares free text with whole names and every `field:` with its field.
    fn name(query: &str, filters: Filters) -> Self {
        let parsed = parse_qualified_query(query);
        // Callers, callees, dependencies and centrality need the whole project's graph.
        let needs_the_graph = !parsed.callers_of().is_empty()
            || !parsed.callees_of().is_empty()
            || !parsed.depends_on().is_empty()
            || parsed.centrality().is_some();
        let exact = Some(parsed.text().to_lowercase()).filter(|text| !text.is_empty());
        if needs_the_graph || (exact.is_none() && !parsed.has_filters()) {
            return Self::Unspecific;
        }
        Self::Name {
            exact,
            filters: filters.with_qualifiers(&parsed),
        }
    }

    fn words(text: &str, filters: Filters) -> Self {
        let words = text
            .split(|character: char| !character.is_alphanumeric() && character != '_')
            .filter(|word| word.len() >= MINIMUM_TERM_BYTES)
            .map(str::to_lowercase)
            .collect::<BTreeSet<_>>();
        Self::Words {
            words: words.into_iter().take(MAXIMUM_TERMS).collect(),
            filters,
        }
    }

    /// The indexed search has already rejected an invalid or oversized expression.
    pub(super) fn pattern(&self) -> Option<Regex> {
        let Self::Content {
            pattern,
            case_sensitive,
            ..
        } = self
        else {
            return None;
        };
        RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .size_limit(MAXIMUM_PATTERN_BYTES)
            .build()
            .ok()
    }

    /// Whether the reply's file list should mention this changed file.
    pub(super) fn lists(&self, path: &str) -> bool {
        match self {
            Self::Files(paths) | Self::Tests { paths, .. } if !paths.is_empty() => {
                paths.iter().any(|selected| selected == path)
            }
            _ => true,
        }
    }

    /// Whether source lines of this file can answer a text search.
    pub(super) fn searches(&self, file: &WorktreeFile) -> bool {
        matches!(self, Self::Content { filters, .. } if filters.admits_file(file))
    }

    /// Whether this declaration answers the call by its own fields.
    /// [`Query::Symbols`] depends on other candidates too, so its names are ranked first.
    pub(super) fn selects(&self, file: &WorktreeFile, symbol: &ExtractedSymbol) -> bool {
        match self {
            Self::Name { exact, filters } => {
                exact.as_ref().is_none_or(|text| {
                    *text == symbol.name.to_lowercase()
                        || *text == symbol.qualified_name.to_lowercase()
                }) && filters.admits(file, symbol)
            }
            Self::Words { words, filters } => {
                let name = symbol.name.to_lowercase();
                words.iter().any(|word| name.contains(word.as_str()))
                    && filters.admits(file, symbol)
            }
            Self::Files(_) => self.lists(file.path.as_str()),
            Self::Unspecific
            | Self::Symbols { .. }
            | Self::References(_)
            | Self::Content { .. }
            | Self::Tests { .. } => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Direction, Filters, NameRule, Query};
    use codevetra_mcp::ToolCall;
    use serde_json::{Value, json};

    fn query(name: &str, arguments: &Value) -> Query {
        Query::from_call(&ToolCall {
            name: name.to_owned(),
            arguments: arguments.as_object().cloned().unwrap_or_default(),
        })
    }

    #[test]
    fn graph_directions_select_the_matching_overlay_references() {
        for (direction, expected) in [
            (None, Direction::Incoming),
            (Some("callers"), Direction::Incoming),
            (Some("callees"), Direction::Outgoing),
            (Some("both"), Direction::Both),
        ] {
            let mut arguments = json!({"start":"entry"});
            if let Some(direction) = direction {
                arguments["direction"] = json!(direction);
            }
            assert_eq!(
                query("codevetra_graph", &arguments),
                Query::Symbols {
                    names: vec!["entry".to_owned()],
                    rule: NameRule::default(),
                    direction: expected,
                    code: false,
                }
            );
        }
    }

    #[test]
    fn a_name_lookup_keeps_every_filter_the_index_applies() {
        let find = |query_text: &str, mode: &str| {
            query(
                "codevetra_find",
                &json!({"by":"name","query":query_text,"mode":mode,
                    "kind":"struct","languageFilter":"rust","pathFilter":"src"}),
            )
        };
        let requested = || Filters {
            kinds: vec!["struct".to_owned()],
            languages: vec!["rust".to_owned()],
            directory: Some("src".to_owned()),
            ..Filters::default()
        };
        assert_eq!(
            find(
                "Open name:Star kind:function path:Engine sig:Result",
                "exact"
            ),
            Query::Name {
                exact: Some("open".to_owned()),
                filters: Filters {
                    kinds: vec!["struct".to_owned(), "function".to_owned()],
                    paths: vec!["engine".to_owned()],
                    names: vec!["star".to_owned()],
                    signatures: vec!["result".to_owned()],
                    ..requested()
                },
            }
        );
        assert_eq!(
            find("open engine", "intent"),
            Query::Words {
                words: vec!["engine".to_owned(), "open".to_owned()],
                filters: requested(),
            }
        );
    }

    #[test]
    fn a_filter_that_needs_the_whole_graph_selects_no_overlay_evidence() {
        for text in [
            "open callers-of:run",
            "depends-on:run",
            "open centrality:>0.1",
        ] {
            assert_eq!(
                query("codevetra_find", &json!({"by":"name","query":text})),
                Query::Unspecific,
                "{text}"
            );
        }
    }

    #[test]
    fn selected_files_are_compared_by_their_whole_path() {
        let selected = query("codevetra_affected", &json!({"files":["src/a.rs"]}));
        assert!(selected.lists("src/a.rs"));
        assert!(!selected.lists("lib/src/a.rs"));
    }
}

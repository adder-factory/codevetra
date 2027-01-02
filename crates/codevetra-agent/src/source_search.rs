use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use codevetra_db::{
    CodeVetraDatabase, CurrentGenerationLookup, CurrentSymbolSetLookup, StorageError,
    rocks::{RocksError, StorageRequest},
};
use codevetra_domain::{FileId, NormalizedPath, ProjectId, SourceLanguage, SymbolKind};
use regex::{Regex, RegexBuilder};
use regex_syntax::{Error as RegexSyntaxError, ParserBuilder as RegexSyntaxParserBuilder};
use serde::Serialize;
use thiserror::Error;

use crate::{ProjectCancellation, ProjectRuntime};

const MAXIMUM_PATTERN_BYTES: usize = 1_024;
const MAXIMUM_RESULTS: u16 = 500;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAXIMUM_FILE_BYTES: u64 = 1_000_000;
const MAXIMUM_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAXIMUM_SNIPPET_CHARACTERS: usize = 200;
const SCAN_CONCURRENCY: usize = 8;
const REGEX_SIZE_LIMIT_BYTES: usize = 4 * 1024 * 1024;

/// Validated bounded live-source regex search over only current indexed files.
#[derive(Clone)]
pub struct SourceSearchOptions {
    pattern: String,
    case_sensitive: bool,
    path_filter: Option<NormalizedPath>,
    language: Option<SourceLanguage>,
    limit: u16,
}

impl SourceSearchOptions {
    /// Creates validated source-search limits.
    ///
    /// # Errors
    ///
    /// Returns [`SourceSearchError::InvalidOptions`] when the pattern is empty,
    /// oversized, or contains NUL, or when `limit` is zero or excessive.
    pub fn new(pattern: impl Into<String>, limit: u16) -> Result<Self, SourceSearchError> {
        let pattern = pattern.into();
        if pattern.is_empty()
            || pattern.len() > MAXIMUM_PATTERN_BYTES
            || pattern.contains('\0')
            || limit == 0
            || limit > MAXIMUM_RESULTS
        {
            return Err(SourceSearchError::InvalidOptions);
        }
        Ok(Self {
            pattern,
            case_sensitive: false,
            path_filter: None,
            language: None,
            limit,
        })
    }

    #[must_use]
    /// Sets the case sensitive and returns the updated value.
    pub const fn with_case_sensitive(mut self, case_sensitive: bool) -> Self {
        self.case_sensitive = case_sensitive;
        self
    }

    #[must_use]
    /// Restrict results to paths containing one literal normalized substring.
    pub fn with_path_filter(mut self, path_filter: Option<NormalizedPath>) -> Self {
        self.path_filter = path_filter;
        self
    }

    #[must_use]
    /// Sets the language and returns the updated value.
    pub const fn with_language(mut self, language: Option<SourceLanguage>) -> Self {
        self.language = language;
        self
    }
}

/// Smallest indexed declaration enclosing one regex hit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSearchSymbol {
    symbol_id: String,
    qualified_name: String,
    symbol_kind: String,
    start_line: u32,
    end_line: u32,
}

/// One bounded line match from an indexed project file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSearchHit {
    #[serde(skip)]
    file_id: FileId,
    path: NormalizedPath,
    language: String,
    line: u32,
    snippet: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    snippet_truncated: bool,
    enclosing_symbol: Option<SourceSearchSymbol>,
}

/// Complete accounting for a parallel live-source search.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSearchReport {
    hits: Vec<SourceSearchHit>,
    total_matches_in_scanned_files: u64,
    indexed_files: u64,
    files_scanned: u64,
    files_skipped_large: u64,
    files_pruned_by_size: u64,
    files_unreadable_or_unsafe: u64,
    bytes_considered: u64,
    file_inventory_truncated: bool,
    byte_budget_truncated: bool,
    result_truncated: bool,
    warnings: Vec<&'static str>,
    regex_engine: &'static str,
    attribution: &'static str,
}

impl SourceSearchHit {
    #[must_use]
    /// Returns the path.
    pub const fn path(&self) -> &NormalizedPath {
        &self.path
    }

    #[must_use]
    /// Returns the language.
    pub fn language(&self) -> &str {
        &self.language
    }

    #[must_use]
    /// Returns the line.
    pub const fn line(&self) -> u32 {
        self.line
    }

    #[must_use]
    /// Returns the snippet.
    pub fn snippet(&self) -> &str {
        &self.snippet
    }

    /// Whether the display excerpt omits part of this matching source line.
    #[must_use]
    pub const fn snippet_truncated(&self) -> bool {
        self.snippet_truncated
    }
}

impl SourceSearchReport {
    #[must_use]
    /// Returns the hits.
    pub fn hits(&self) -> &[SourceSearchHit] {
        &self.hits
    }

    /// Bounds or omissions that affect the interpretation of the returned evidence.
    #[must_use]
    pub fn warnings(&self) -> &[&'static str] {
        &self.warnings
    }
}

/// Safe public failure classes for live source search.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SourceSearchError {
    #[error("source search options are invalid")]
    /// Supplied options violate a documented bound or invariant.
    InvalidOptions,
    #[error("source search regex is invalid at byte {offset}: {reason}")]
    /// The supplied regular expression has one source-safe parser diagnostic.
    InvalidRegex {
        /// Fixed parser category that never includes the supplied pattern.
        reason: String,
        /// Zero-based byte offset of the invalid syntax.
        offset: usize,
    },
    #[error("source search regex exceeds the compiled size bound")]
    /// The expression parsed but exceeded the bounded compiled representation.
    RegexTooLarge,
    #[error("source search storage is unavailable")]
    /// The required durable storage operation could not complete.
    StorageUnavailable,
    #[error("source search project root is unavailable")]
    /// The requested project could not be opened safely.
    ProjectUnavailable,
    /// The request's original deadline elapsed.
    #[error("source search deadline reached; narrow the search with pathFilter (--path-filter)")]
    Deadline,
    /// The generation read exhausted its physical read or admission allowance.
    #[error(
        "source search native read capacity reached ({resource}); narrow the search with pathFilter (--path-filter)"
    )]
    ReadCapacity {
        /// Static identifier of the exhausted native inventory budget.
        resource: &'static str,
    },
    /// A different generation was published while reading inventory or attributions.
    #[error("source search generation changed; retry against the current generation")]
    GenerationChanged,
    #[error("source search was cancelled")]
    /// The caller requested cancellation before the bounded operation completed.
    Cancelled,
    #[error("source search worker failed")]
    /// A supervised worker failed before producing a complete result.
    WorkerFailed,
}

struct ScanContext {
    root: PathBuf,
    regex: Regex,
    minimum_bytes: u64,
    limit: usize,
    control: StorageRequest,
    // Dropping the awaiting future closes the receiver. A worker keeps
    // the project permit until its scoped reads have actually finished.
    owner: tokio::sync::oneshot::Sender<()>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl ProjectRuntime {
    /// Search live lines of indexed files, then attribute the retained hits to
    /// declarations from the same generation.
    ///
    /// # Errors
    /// Returns safe regex diagnostics, admission, deadline or cancellation failures,
    /// or an error when source workers or generation-fenced reads cannot complete.
    pub async fn search_source(
        &self,
        project_id: &ProjectId,
        options: SourceSearchOptions,
        cancellation: ProjectCancellation,
    ) -> Result<SourceSearchReport, SourceSearchError> {
        crate::cancellable_native_read(
            &cancellation,
            self.search_source_inner(project_id, options),
            || SourceSearchError::Cancelled,
        )
        .await
    }

    async fn search_source_inner(
        &self,
        project_id: &ProjectId,
        options: SourceSearchOptions,
    ) -> Result<SourceSearchReport, SourceSearchError> {
        let (regex, minimum_bytes) = compile_source_regex(&options)?;
        let control = CodeVetraDatabase::request_control(SEARCH_TIMEOUT)?;
        let permit = tokio::select! {
            biased;
            stopped = control.stopped() => return Err(scan_stop(stopped)),
            permit = self.source_scan_permits.clone().acquire_owned() => {
                permit.map_err(|_| SourceSearchError::WorkerFailed)?
            }
        };
        let generation = self
            .database
            .current_generation_record(project_id)
            .await?
            .ok_or(SourceSearchError::StorageUnavailable)?;
        let lookup = CurrentGenerationLookup::new(project_id, generation.generation_id());
        let (owner, _receiver) = tokio::sync::oneshot::channel();
        let context = Arc::new(ScanContext {
            root: self.root.clone(),
            regex,
            minimum_bytes,
            limit: usize::from(options.limit),
            control,
            owner,
            _permit: permit,
        });
        let mut cursor = None;
        let mut summary = SourceScan::default();
        let mut indexed_files = 0_u64;
        loop {
            let first_page = cursor.is_none();
            let page = self
                .database
                .current_source_file_page(lookup, cursor)
                .await?;
            let files: Vec<_> = page
                .files
                .into_iter()
                .filter(|file| {
                    options
                        .language
                        .is_none_or(|lang| file.language == lang.as_str())
                        && options
                            .path_filter
                            .as_ref()
                            .is_none_or(|path| file.normalized_path.contains(path.as_str()))
                })
                .collect();
            indexed_files +=
                u64::try_from(files.len()).map_err(|_| SourceSearchError::WorkerFailed)?;
            if !summary.byte_budget_truncated && (first_page || !files.is_empty()) {
                let context = Arc::clone(&context);
                summary = tokio::task::spawn_blocking(move || {
                    summary.scan_page(&context, &files, MAXIMUM_TOTAL_BYTES)?;
                    Ok::<_, SourceSearchError>(summary)
                })
                .await
                .map_err(|_| SourceSearchError::WorkerFailed)??;
            }
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let mut report = summary.into_report(indexed_files);
        attribute_source_hits(&self.database, lookup, &mut report.hits).await?;
        let closing = self.database.current_generation_record(project_id).await?;
        if closing.as_ref() != Some(&generation) {
            return Err(SourceSearchError::GenerationChanged);
        }
        context.check()?;
        Ok(report)
    }
}

fn compile_source_regex(options: &SourceSearchOptions) -> Result<(Regex, u64), SourceSearchError> {
    let mut syntax = RegexSyntaxParserBuilder::new();
    syntax.case_insensitive(!options.case_sensitive);
    let hir = syntax
        .build()
        .parse(&options.pattern)
        .map_err(source_regex_syntax_error)?;
    let minimum_bytes = hir
        .properties()
        .minimum_len()
        .and_then(|length| u64::try_from(length).ok())
        .unwrap_or(u64::MAX);
    RegexBuilder::new(&options.pattern)
        .case_insensitive(!options.case_sensitive)
        .multi_line(false)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map(|regex| (regex, minimum_bytes))
        .map_err(|error| match error {
            regex::Error::CompiledTooBig(_) => SourceSearchError::RegexTooLarge,
            _ => SourceSearchError::InvalidRegex {
                reason: "unsupported regex syntax".to_owned(),
                offset: 0,
            },
        })
}

fn source_regex_syntax_error(error: RegexSyntaxError) -> SourceSearchError {
    match error {
        RegexSyntaxError::Parse(error) => SourceSearchError::InvalidRegex {
            reason: error.kind().to_string(),
            offset: error.span().start.offset,
        },
        RegexSyntaxError::Translate(error) => SourceSearchError::InvalidRegex {
            reason: error.kind().to_string(),
            offset: error.span().start.offset,
        },
        _ => SourceSearchError::InvalidRegex {
            reason: "unsupported regex syntax".to_owned(),
            offset: 0,
        },
    }
}

async fn attribute_source_hits(
    database: &CodeVetraDatabase,
    lookup: CurrentGenerationLookup<'_>,
    hits: &mut [SourceSearchHit],
) -> Result<(), SourceSearchError> {
    if hits.is_empty() {
        return Ok(());
    }
    let sites: Vec<_> = hits
        .iter()
        .map(|hit| (hit.file_id.clone(), hit.line))
        .collect();
    let chosen: Vec<_> = database
        .current_source_line_candidates(lookup, &sites)
        .await?
        .into_iter()
        .map(|rows| {
            rows.into_iter()
                .filter(|row| row.kind != Some(SymbolKind::File))
                .min_by_key(|row| {
                    !matches!(
                        row.kind,
                        Some(
                            SymbolKind::Function
                                | SymbolKind::Method
                                | SymbolKind::Class
                                | SymbolKind::Interface
                                | SymbolKind::Trait
                                | SymbolKind::Component
                        )
                    )
                })
                .map(|row| row.symbol_id)
        })
        .collect();
    let ids: Vec<_> = chosen.iter().flatten().cloned().collect();
    if ids.is_empty() {
        return Ok(());
    }
    let symbols: BTreeMap<_, _> = database
        .current_symbols_by_ids(CurrentSymbolSetLookup::new(
            lookup.project_id(),
            lookup.expected_generation_id(),
            &ids,
        ))
        .await?
        .into_iter()
        .map(|row| (row.symbol_id().clone(), row))
        .collect();
    for (hit, id) in hits.iter_mut().zip(chosen) {
        if let Some(id) = id {
            let symbol = symbols
                .get(&id)
                .ok_or(SourceSearchError::StorageUnavailable)?;
            hit.enclosing_symbol = Some(SourceSearchSymbol {
                symbol_id: id.as_str().to_owned(),
                qualified_name: symbol.qualified_name().to_owned(),
                symbol_kind: symbol.symbol_kind().to_owned(),
                start_line: symbol.start_line(),
                end_line: symbol.end_line(),
            });
        }
    }
    Ok(())
}

mod scan;
use scan::SourceScan;

impl ScanContext {
    fn check(&self) -> Result<(), SourceSearchError> {
        if self.owner.is_closed() {
            return Err(SourceSearchError::Cancelled);
        }
        self.control.check().map_err(scan_stop)
    }
}

fn scan_stop(error: RocksError) -> SourceSearchError {
    match error {
        RocksError::Cancelled => SourceSearchError::Cancelled,
        RocksError::Limit {
            resource: "operation_deadline" | "read_deadline" | "deadline",
        } => SourceSearchError::Deadline,
        RocksError::Limit { resource } => SourceSearchError::ReadCapacity { resource },
        _ => SourceSearchError::StorageUnavailable,
    }
}

fn clipped_snippet(line: &str) -> (String, bool) {
    let mut characters = line.chars();
    let snippet = characters
        .by_ref()
        .take(MAXIMUM_SNIPPET_CHARACTERS)
        .collect::<String>();
    if characters.next().is_some() {
        (format!("{snippet} …"), true)
    } else {
        (snippet, false)
    }
}

impl From<StorageError> for SourceSearchError {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::StatementTimeout { .. } => Self::Deadline,
            StorageError::NativeCapacityExceeded { resource } => Self::ReadCapacity { resource },
            StorageError::CurrentGenerationChanged => Self::GenerationChanged,
            _ => Self::StorageUnavailable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_bytes_exhaust_the_shared_budget_only_when_another_file_cannot_fit()
    -> Result<(), Box<dyn std::error::Error>> {
        use codevetra_db::FileInput;
        use codevetra_domain::{ContentDigest, FileParseStatus};

        let root = tempfile::tempdir()?;
        let (owner, _receiver) = tokio::sync::oneshot::channel();
        let context = ScanContext {
            root: root.path().canonicalize()?,
            regex: Regex::new("z")?,
            minimum_bytes: 1,
            limit: 1,
            control: StorageRequest::new(SEARCH_TIMEOUT)?,
            owner,
            _permit: Arc::new(tokio::sync::Semaphore::new(1)).try_acquire_owned()?,
        };
        let mut files = Vec::new();
        for (id, path, contents) in [(1, "a.ts", "//\n"), (2, "b.ts", "///\n")] {
            std::fs::write(root.path().join(path), contents)?;
            files.push(FileInput {
                normalized_path: path.to_owned(),
                language: "typescript".to_owned(),
                file_id: FileId::from_uuid_v8([id; 16]),
                content_hash: ContentDigest::from_bytes([0; 32]),
                byte_size: 1,
                parse_status: FileParseStatus::Parsed,
            });
        }
        for (budget, bytes, scanned, truncated) in [(6, 3, 1, true), (7, 7, 2, false)] {
            let mut scan = SourceScan::default();
            scan.scan_page(&context, &files, budget)?;
            let report = scan.into_report(2);
            assert_eq!(report.hits, [] as [SourceSearchHit; 0]);
            assert_eq!(report.bytes_considered, bytes);
            assert_eq!(report.files_scanned, scanned);
            assert_eq!(report.byte_budget_truncated, truncated);
            assert_eq!(
                report
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("byte budget")
                        && warning.contains("--path-filter")),
                truncated
            );
        }
        Ok(())
    }

    #[test]
    fn source_search_rejects_unbounded_or_invalid_inputs() {
        assert!(SourceSearchOptions::new("", 10).is_err());
        assert!(SourceSearchOptions::new("x", 0).is_err());
        assert!(SourceSearchOptions::new("x", 501).is_err());
        assert!(SourceSearchOptions::new("x".repeat(1_025), 10).is_err());
    }

    #[test]
    fn invalid_regex_diagnostic_is_precise_and_omits_the_pattern() {
        let options = SourceSearchOptions::new("private_token(foo", 10)
            .unwrap_or_else(|error| panic!("source search options failed: {error}"));
        let error = compile_source_regex(&options)
            .err()
            .unwrap_or_else(|| panic!("invalid regex unexpectedly compiled"));
        assert_eq!(
            error,
            SourceSearchError::InvalidRegex {
                reason: "unclosed group".to_owned(),
                offset: 13,
            }
        );
        assert!(!error.to_string().contains("private_token"));
    }

    #[test]
    fn snippet_clipping_is_unicode_safe() {
        let input = "🙂".repeat(MAXIMUM_SNIPPET_CHARACTERS + 1);
        let (clipped, truncated) = clipped_snippet(&input);
        assert!(truncated);
        assert!(clipped.ends_with(" …"));
        assert_eq!(clipped.chars().count(), MAXIMUM_SNIPPET_CHARACTERS + 2);
    }
}

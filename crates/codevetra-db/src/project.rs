mod checkout;
mod native;

pub use checkout::IndexedCheckout;
pub(crate) use native::GenerationFileTotals;

use codevetra_domain::{ContentDigest, GenerationDigestVersion, GenerationId, ProjectId};
use serde::Serialize;

const MAX_ROOT_IDENTITY_BYTES: usize = 4_096;

/// Admitted file rows without trusted structural facts, by recorded parse outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct FileParseCounts {
    /// Files for which parsing failed.
    pub failed: u64,
    /// Files retained in the inventory but skipped by the parser.
    pub skipped: u64,
}

impl FileParseCounts {
    pub(crate) fn observe(&mut self, status: codevetra_domain::FileParseStatus) {
        use codevetra_domain::FileParseStatus;
        match status {
            FileParseStatus::Failed => self.failed += 1,
            FileParseStatus::Skipped => self.skipped += 1,
            FileParseStatus::Parsed | FileParseStatus::Partial => {}
        }
    }

    pub(crate) fn from_files(files: &[crate::FileInput]) -> Self {
        let mut counts = Self::default();
        for file in files {
            counts.observe(file.parse_status);
        }
        counts
    }
}

/// Exact row counts for the atomically published generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GenerationCounts {
    /// Source files in the generation.
    pub files: i64,
    /// Extracted symbols in the generation.
    pub symbols: i64,
    /// Resolved graph edges in the generation.
    pub edges: i64,
    /// Resolved and unresolved source references in the generation.
    pub references: i64,
    /// Privacy-safe static numerical evidence sites in the generation.
    pub numerical_sites: i64,
    /// File and symbol documents available to native search.
    pub documents: i64,
}

/// Project-wide generation retention counts and a source/BM25 lower bound.
/// Shared fact-table heaps, B-trees, embeddings, and reusable dead space are
/// intentionally reported by the fuller storage-usage surface instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GenerationStorageSummary {
    /// Generations staged but not yet prepared.
    pub staging: u64,
    /// Prepared generations awaiting publication or recovery.
    pub ready: u64,
    /// Visible generations; valid project state is zero or one.
    pub current: u64,
    /// Historical generations replaced by a newer publication.
    pub superseded: u64,
    /// Terminalized incomplete revisions awaiting bounded cleanup.
    pub failed: u64,
    /// Retired generations with committed partial cleanup awaiting completion.
    pub retiring: u64,
    /// Age since reservation of the oldest failed/superseded/retiring generation; zero when none.
    pub oldest_terminal_age_seconds: u64,
    /// Sum of source byte sizes represented by all retained generations.
    pub source_bytes: u64,
    /// Exact physical bytes occupied by generation-scoped search tables and indexes.
    pub search_relation_bytes: u64,
    /// Conservative lower-bound estimate: source bytes plus search-relation bytes.
    pub estimated_retained_bytes: u64,
}

impl GenerationStorageSummary {
    /// Total durable generation rows retained for the project.
    #[must_use]
    pub const fn generations(self) -> u64 {
        self.staging + self.ready + self.current + self.superseded + self.failed + self.retiring
    }
}

/// Durable metadata for one project's visible generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProjectCurrentGeneration {
    /// Parse omissions from the file rows in this snapshot.
    pub parse_counts: FileParseCounts,
    /// Omitted canonical source items, read from the same graph snapshot as counts.
    pub skipped_items: crate::SkippedIndexItems,
    /// Encoded changed-version bytes for this publication.
    pub changed_bytes: u64,
    /// Immutable generation identity.
    pub generation_id: GenerationId,
    /// Monotonic project-local publication sequence.
    pub sequence: i64,
    /// Complete source-manifest digest captured before indexing.
    pub source_revision: String,
    /// Deterministic logical fact digest.
    pub content_digest: ContentDigest,
    /// Version used to interpret the logical digest.
    pub digest_version: GenerationDigestVersion,
    /// Exact persisted relation counts.
    pub counts: GenerationCounts,
    /// Privacy-preserving description of the generation's source admission policy.
    pub source_admission: GenerationSourceAdmission,
}

/// Run-scoped source admission metadata. Serialization and debug output reveal
/// only the count; the exact globs remain available solely to trusted runtime
/// freshness and reconciliation code.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct GenerationSourceAdmission {
    #[serde(skip)]
    run_excludes: Vec<String>,
    run_exclude_patterns: u16,
    maximum_file_bytes: Option<usize>,
}

impl std::fmt::Debug for GenerationSourceAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenerationSourceAdmission")
            .field("run_exclude_patterns", &self.run_exclude_patterns)
            .finish_non_exhaustive()
    }
}

impl GenerationSourceAdmission {
    /// Exact run-scoped excludes for trusted source-policy reconciliation.
    #[must_use]
    pub fn run_excludes(&self) -> &[String] {
        &self.run_excludes
    }

    /// Exact run-scoped source-file byte ceiling for trusted freshness checks.
    #[must_use]
    pub const fn maximum_file_bytes(&self) -> Option<usize> {
        self.maximum_file_bytes
    }

    /// Number of persisted run-scoped exclude patterns.
    #[must_use]
    pub const fn run_exclude_patterns(&self) -> u16 {
        self.run_exclude_patterns
    }
}

/// The first modeled charge that exceeded a generation or working-set limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[error("needed {needed_bytes} bytes of {limit_bytes}")]
pub struct GenerationByteLimit {
    /// Cumulative charge including the rejected item.
    pub needed_bytes: u64,
    /// Active byte ceiling at this stage.
    pub limit_bytes: u64,
}

/// Admission totals for one source language, independent of its fact count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourceContribution {
    /// Canonical language identifier.
    pub language: codevetra_domain::SourceLanguage,
    /// Number of admitted files.
    pub files: u64,
    /// Bytes of source before extraction.
    pub source_bytes: u64,
}

/// Bounded context for an oversized generation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationCapacity {
    /// Measured charge and the stage's actual ceiling.
    #[serde(flatten)]
    pub usage: GenerationByteLimit,
    /// Largest admitted languages by source bytes, with stable ties.
    pub largest_sources: Vec<SourceContribution>,
}

impl GenerationCapacity {
    /// Keep receipts and the watcher's sixteen-event history small.
    pub const MAXIMUM_CONTRIBUTORS: usize = 3;

    fn valid(&self) -> bool {
        self.usage.needed_bytes > self.usage.limit_bytes
            && self.usage.limit_bytes > 0
            && self.largest_sources.len() <= Self::MAXIMUM_CONTRIBUTORS
            && self.largest_sources.iter().all(|source| source.files > 0)
    }
}

/// Last diagnosed index failure, retained across publications and writer cleanup.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FailedGeneration {
    /// UTC timestamp of the failed attempt.
    pub time: String,
    /// Supervised pipeline or lifecycle stage.
    pub stage: String,
    /// Stable public failure code.
    pub code: String,
    /// Project-relative source, when the failure identifies one.
    pub location: Option<IndexFailureLocation>,
    /// Present when the failing generation stage measured a rejected charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<Box<GenerationCapacity>>,
    /// Whether a later publication superseded this failure. Absent when the order is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded: Option<bool>,
}

/// File location of a fatal file-local index error.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IndexFailureLocation {
    /// Normalized path from the project root.
    pub path: codevetra_domain::NormalizedPath,
}

impl FailedGeneration {
    pub(crate) const KEY: &'static [u8] = b"last_failed_generation";
    fn new(
        stage: &'static str,
        code: &'static str,
        path: Option<codevetra_domain::NormalizedPath>,
        capacity: Option<GenerationCapacity>,
    ) -> Self {
        Self {
            time: jiff::Timestamp::now().to_string(),
            stage: stage.to_owned(),
            code: code.to_owned(),
            location: path.map(|path| IndexFailureLocation { path }),
            capacity: capacity.map(Box::new),
            superseded: None,
        }
    }

    fn valid_token(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 80
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    }

    fn valid(&self) -> bool {
        Self::valid_token(&self.stage)
            && Self::valid_token(&self.code)
            && self
                .capacity
                .as_deref()
                .is_none_or(GenerationCapacity::valid)
            && self.time.parse::<jiff::Timestamp>().is_ok()
    }
}

/// Read-only project state used by CLI, MCP, and freshness checks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProjectSnapshot {
    /// Most recent diagnosed index failure and its ordering relative to the current publication.
    pub last_failed_generation: Option<FailedGeneration>,
    /// Stable database identity for the project.
    pub project_id: ProjectId,
    /// The currently visible generation, absent before first publication.
    pub current: Option<ProjectCurrentGeneration>,
    /// Project-wide generation retention and storage pressure evidence.
    pub generation_storage: GenerationStorageSummary,
}

fn validate_root_identity(value: &str) -> Result<(), StorageError> {
    if value.is_empty() || value.len() > MAX_ROOT_IDENTITY_BYTES || value.contains('\0') {
        return Err(StorageError::InvalidInput {
            field: "root_identity",
        });
    }
    Ok(())
}

use crate::StorageError;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_identity_rejects_empty_unbounded_and_nul_values() {
        assert_eq!(
            validate_root_identity(""),
            Err(StorageError::InvalidInput {
                field: "root_identity"
            })
        );
        assert_eq!(
            validate_root_identity(&"x".repeat(MAX_ROOT_IDENTITY_BYTES + 1)),
            Err(StorageError::InvalidInput {
                field: "root_identity"
            })
        );
        assert_eq!(
            validate_root_identity("project\0escape"),
            Err(StorageError::InvalidInput {
                field: "root_identity"
            })
        );
    }
}

//! Native project status uses exact manifest counts and the same retained snapshot set.

use super::{
    FailedGeneration, GenerationCounts, GenerationSourceAdmission, GenerationStorageSummary,
    ProjectCurrentGeneration, ProjectSnapshot, validate_root_identity,
};
use crate::{
    NativeDatabase, StorageError,
    retrieval::native::visit_files,
    rocks::{
        GraphInfo, ReadBudget, RevisionState, RocksError, StateNamespace, StateTransaction,
        StoredRevision,
    },
};
use codevetra_domain::{GenerationId, ProjectId};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Source bytes and parse outcomes of one published generation's file rows.
#[derive(Clone, Copy, Default)]
struct FileTotals {
    source_bytes: u64,
    parse_counts: super::FileParseCounts,
    numerical: crate::numerical::NumericalFileCoverage,
}

/// File totals of the retained published generations.
///
/// A published generation's file rows are immutable, so its totals are
/// computed once. Every summary still enumerates the durable revisions, opens
/// and validates each retained graph, and keeps only the generations it saw,
/// so entries are bounded by the retained revisions and pruned with them.
#[derive(Default)]
pub(crate) struct GenerationFileTotals(Mutex<HashMap<GenerationId, FileTotals>>);

impl GenerationFileTotals {
    pub(crate) fn numerical_coverage(
        &self,
        generation: &GenerationId,
    ) -> Option<crate::numerical::NumericalFileCoverage> {
        self.get(generation).map(|totals| totals.numerical)
    }

    fn get(&self, generation: &GenerationId) -> Option<FileTotals> {
        self.0.lock().ok()?.get(generation).copied()
    }

    fn retain_only(&self, retained: HashMap<GenerationId, FileTotals>) {
        if let Ok(mut totals) = self.0.lock() {
            *totals = retained;
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredIndexFailure {
    #[serde(flatten)]
    failure: FailedGeneration,
    // Zero denotes an empty publication pointer. Older records have only a timestamp.
    #[serde(default)]
    published_sequence: Option<u64>,
}

impl StoredIndexFailure {
    fn for_snapshot(
        mut self,
        current_sequence: u64,
        published_at: Option<&str>,
    ) -> Result<FailedGeneration, RocksError> {
        if !self.failure.valid() {
            return Err(corrupt());
        }
        self.failure.superseded = if let Some(sequence) = self.published_sequence {
            (sequence <= current_sequence).then_some(sequence < current_sequence)
        } else if current_sequence == 0 {
            Some(false)
        } else if let Some(time) = published_at {
            let timestamp = |s: &str| s.parse::<jiff::Timestamp>().map_err(|_| corrupt());
            let published = timestamp(time)?;
            let failed = timestamp(&self.failure.time)?;
            (published != failed).then_some(published > failed)
        } else {
            None
        };
        Ok(self.failure)
    }
}

impl NativeDatabase {
    /// Read an owned project identity and its complete current publication.
    /// # Errors
    /// Rejects malformed identity, corrupt manifests, or exhausted native reads.
    pub async fn project_snapshot_by_root(
        &self,
        root: &str,
    ) -> Result<Option<ProjectSnapshot>, StorageError> {
        validate_root_identity(root)?;
        if root != self.root_identity {
            return Ok(None);
        }
        let project = self.project_id.clone();
        let totals = Arc::clone(&self.generation_file_totals);
        self.state(
            crate::rocks::StateAccess::read_only(None),
            move |transaction, budget| {
                let revision = transaction.current()?;
                let last_failed_generation = transaction
                    .get(StateNamespace::Metadata, FailedGeneration::KEY, budget)?
                    .map(|bytes| {
                        let record: StoredIndexFailure =
                            serde_json::from_slice(&bytes).map_err(|_| corrupt())?;
                        record.for_snapshot(
                            revision.as_ref().map_or(0, |r| r.sequence),
                            revision.as_ref().and_then(|r| r.published_at.as_deref()),
                        )
                    })
                    .transpose()?;
                let (generation_storage, parse_counts) = summary(transaction, budget, &totals)?;
                let current = revision
                    .map(|revision| {
                        let snapshot = transaction.graph_snapshot()?;
                        let graph = snapshot.graph(budget)?;
                        Ok::<_, RocksError>(ProjectCurrentGeneration {
                            parse_counts,
                            skipped_items: graph.info().skipped_items.clone(),
                            changed_bytes: revision.changed_bytes,
                            generation_id: revision.generation_id,
                            sequence: i64::try_from(revision.sequence).map_err(|_| corrupt())?,
                            source_revision: revision.source_revision.to_string(),
                            content_digest: revision.content_digest.ok_or(corrupt())?,
                            digest_version: revision.digest_version.ok_or(corrupt())?,
                            counts: counts(graph.info())?,
                            source_admission: GenerationSourceAdmission {
                                run_exclude_patterns: u16::try_from(revision.run_excludes.len())
                                    .map_err(|_| corrupt())?,
                                run_excludes: revision.run_excludes,
                                maximum_file_bytes: revision.maximum_file_bytes,
                            },
                        })
                    })
                    .transpose()?;
                Ok(Some(ProjectSnapshot {
                    last_failed_generation,
                    project_id: project,
                    current,
                    generation_storage,
                }))
            },
        )
        .await
    }

    /// Retain the last terminal failure independently of graph publication and pruning.
    /// # Errors
    /// Returns bounded native state admission, encoding or durability failures.
    pub async fn record_index_failure(
        &self,
        stage: &'static str,
        code: &'static str,
        path: Option<codevetra_domain::NormalizedPath>,
    ) -> Result<(), StorageError> {
        self.record_index_failure_with_capacity(stage, code, path, None)
            .await
    }

    /// Save the measured bound alongside the ordinary failure receipt.
    /// # Errors
    /// Rejects invalid failure details and returns storage or serialization errors.
    pub async fn record_index_failure_with_capacity(
        &self,
        stage: &'static str,
        code: &'static str,
        path: Option<codevetra_domain::NormalizedPath>,
        capacity: Option<crate::GenerationCapacity>,
    ) -> Result<(), StorageError> {
        if !FailedGeneration::valid_token(stage)
            || !FailedGeneration::valid_token(code)
            || capacity.as_ref().is_some_and(|detail| !detail.valid())
        {
            return Err(StorageError::InvalidInput {
                field: "index_failure",
            });
        }
        self.state(
            crate::rocks::StateAccess::write(None, 16_384, 1),
            move |transaction, _| {
                let record = StoredIndexFailure {
                    failure: FailedGeneration::new(stage, code, path, capacity),
                    published_sequence: Some(transaction.current_sequence()?.unwrap_or(0)),
                };
                let bytes = serde_json::to_vec(&record).map_err(|_| corrupt())?;
                transaction.put(StateNamespace::Metadata, FailedGeneration::KEY, bytes)
            },
        )
        .await
    }

    /// Check this owned project's current pointer without a source scan or mutation.
    /// # Errors
    /// Rejects malformed identity/deadlines and bounded native read failures.
    pub async fn root_has_current_generation(
        &self,
        root: &str,
        timeout: Duration,
    ) -> Result<bool, StorageError> {
        validate_root_identity(root)?;
        if root != self.root_identity {
            return Ok(false);
        }
        self.state_with_timeout(
            crate::rocks::StateAccess::read_only(None),
            timeout,
            |transaction, _| Ok(transaction.current()?.is_some()),
        )
        .await
    }

    /// Count every durable revision and retained published source byte lower bound.
    /// # Errors
    /// Rejects mismatched project, corrupt metadata, arithmetic overflow, or read bounds.
    pub async fn generation_storage_summary(
        &self,
        project: &ProjectId,
    ) -> Result<GenerationStorageSummary, StorageError> {
        self.require_project(project)?;
        let totals = Arc::clone(&self.generation_file_totals);
        self.state(
            crate::rocks::StateAccess::read_only(None),
            move |transaction, budget| {
                summary(transaction, budget, &totals).map(|(summary, _)| summary)
            },
        )
        .await
    }
}

fn revisions(
    transaction: &StateTransaction<'_>,
    budget: &mut ReadBudget,
) -> Result<Vec<StoredRevision>, RocksError> {
    let mut cursor = None;
    let mut output = Vec::new();
    loop {
        let (revisions, next) = transaction.revisions(cursor, 256, budget)?;
        if output.len().saturating_add(revisions.len()) > 8192 {
            return Err(RocksError::Limit {
                resource: "revision_inventory",
            });
        }
        output.extend(revisions);
        cursor = next;
        if cursor.is_none() {
            return Ok(output);
        }
    }
}
/// Summarize every durable revision; also returns the current generation's parse counts.
fn summary(
    transaction: &mut StateTransaction<'_>,
    budget: &mut ReadBudget,
    cache: &GenerationFileTotals,
) -> Result<(GenerationStorageSummary, super::FileParseCounts), RocksError> {
    let mut output = GenerationStorageSummary::default();
    let mut current_parse_counts = super::FileParseCounts::default();
    let mut retained = HashMap::new();
    let now = jiff::Timestamp::now().as_second();
    for revision in revisions(transaction, budget)? {
        count_state(&mut output, revision.state);
        if let Some(age) = terminal_age(&revision, now)? {
            output.oldest_terminal_age_seconds = output.oldest_terminal_age_seconds.max(age);
        }
        if let Some(totals) = retained_totals(transaction, budget, cache, &revision)? {
            if revision.state == RevisionState::Current {
                current_parse_counts = totals.parse_counts;
            }
            output.source_bytes = output
                .source_bytes
                .checked_add(totals.source_bytes)
                .ok_or(corrupt())?;
            retained.insert(revision.generation_id.clone(), totals);
        }
    }
    cache.retain_only(retained);
    output.estimated_retained_bytes = output.source_bytes;
    Ok((output, current_parse_counts))
}

fn count_state(output: &mut GenerationStorageSummary, state: RevisionState) {
    match state {
        RevisionState::Staging => output.staging += 1,
        RevisionState::Ready => output.ready += 1,
        RevisionState::Current => output.current += 1,
        RevisionState::Superseded => output.superseded += 1,
        RevisionState::Failed => output.failed += 1,
    }
}

/// Age in seconds of a terminal (superseded or failed) revision's reservation.
fn terminal_age(revision: &StoredRevision, now: i64) -> Result<Option<u64>, RocksError> {
    if !matches!(
        revision.state,
        RevisionState::Superseded | RevisionState::Failed
    ) {
        return Ok(None);
    }
    let Some(reserved) = &revision.reserved_at else {
        return Ok(None);
    };
    let timestamp = reserved.parse::<jiff::Timestamp>().map_err(|_| corrupt())?;
    let age =
        u64::try_from(now.saturating_sub(timestamp.as_second()).max(0)).map_err(|_| corrupt())?;
    Ok(Some(age))
}

/// File totals of a current or superseded revision whose graph is retained,
/// from the cache when present. A superseded revision whose graph is already
/// gone has none.
fn retained_totals(
    transaction: &StateTransaction<'_>,
    budget: &mut ReadBudget,
    cache: &GenerationFileTotals,
    revision: &StoredRevision,
) -> Result<Option<FileTotals>, RocksError> {
    if !matches!(
        revision.state,
        RevisionState::Current | RevisionState::Superseded
    ) {
        return Ok(None);
    }
    match transaction.retained_graph_snapshot(&revision.generation_id) {
        Ok(snapshot) => {
            let graph = snapshot.graph(budget)?;
            Ok(Some(match cache.get(&revision.generation_id) {
                Some(totals) => totals,
                None => file_totals(&graph, budget)?,
            }))
        }
        Err(RocksError::GenerationUnavailable) if revision.state == RevisionState::Superseded => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn file_totals(
    graph: &crate::rocks::GraphSnapshot<'_, '_>,
    budget: &mut ReadBudget,
) -> Result<FileTotals, RocksError> {
    let mut totals = FileTotals::default();
    visit_files(graph, budget, |file, _| {
        totals.parse_counts.observe(file.parse_status);
        totals.numerical.observe(&file);
        totals.source_bytes = totals
            .source_bytes
            .checked_add(file.byte_size)
            .ok_or(corrupt())?;
        Ok(())
    })?;
    Ok(totals)
}
fn counts(info: &GraphInfo) -> Result<GenerationCounts, RocksError> {
    let count = |n| i64::try_from(n).map_err(|_| corrupt());
    Ok(GenerationCounts {
        files: count(info.files)?,
        symbols: count(info.symbols)?,
        edges: count(info.edges)?,
        references: count(info.references)?,
        numerical_sites: count(info.numerical_sites)?,
        documents: count(info.documents)?,
    })
}
fn corrupt() -> RocksError {
    RocksError::Corrupt {
        field: "native_project_metadata",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_receipts_reject_an_unexceeded_limit_and_oversized_samples()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut record = serde_json::json!({
            "time": "2026-01-02T00:00:00Z", "stage": "parse",
            "code": "parse_generation_capacity_exceeded", "location": null,
            "capacity": {"neededBytes": 128, "limitBytes": 128, "largestSources": []}
        });
        let load = |record: &serde_json::Value| {
            serde_json::from_value::<StoredIndexFailure>(record.clone())
        };
        assert!(load(&record)?.for_snapshot(0, None).is_err());
        record["capacity"]["neededBytes"] = 129.into();
        let sample = serde_json::json!({"language":"rust","files":1,"sourceBytes":64});
        record["capacity"]["largestSources"] = serde_json::json!(vec![sample; 4]);
        assert!(load(&record)?.for_snapshot(0, None).is_err());
        Ok(())
    }

    #[test]
    fn failure_history_orders_legacy_timestamps_and_prefers_the_durable_sequence()
    -> Result<(), Box<dyn std::error::Error>> {
        let legacy = serde_json::json!({
            "time": "2026-01-02T01:00:00+01:00", "stage": "parse",
            "code": "parse_failed", "location": {"path": "src/lib.rs"}
        });
        let read = |json: &serde_json::Value, sequence, published_at| {
            let record: StoredIndexFailure = serde_json::from_value(json.clone())?;
            Ok::<_, Box<dyn std::error::Error>>(
                record.for_snapshot(sequence, published_at)?.superseded,
            )
        };
        assert_eq!(read(&legacy, 0, None)?, Some(false));
        assert_eq!(read(&legacy, 1, Some("2026-01-01T23:59:59Z"))?, Some(false));
        assert_eq!(read(&legacy, 2, Some("2026-01-02T00:00:01Z"))?, Some(true));
        assert_eq!(read(&legacy, 2, Some("2026-01-02T00:00:00Z"))?, None);
        assert_eq!(read(&legacy, 2, None)?, None);
        let mut recorded = legacy;
        recorded["published_sequence"] = serde_json::json!(2);
        assert_eq!(read(&recorded, 0, None)?, None);
        assert_eq!(read(&recorded, 1, Some("2026-02-01T00:00:00Z"))?, None);
        assert_eq!(
            read(&recorded, 2, Some("2026-02-01T00:00:00Z"))?,
            Some(false)
        );
        assert_eq!(
            read(&recorded, 3, Some("2025-12-01T00:00:00Z"))?,
            Some(true)
        );
        Ok(())
    }
}

//! Explicit historical presentation only. Audit, review and enrichment retain
//! their current-only reads and never consume a superseded dataset.
use super::{
    Duration, GenerationId, Manifest, NAME, NAMESPACE, NativeDatabase, ProjectId, ReadBudget,
    RocksError, StateTransaction, StorageError, StructuralFinding, StructuralFindingQuery,
    StructuralFindingRefresh, corrupt, dataset, fingerprint, matches, order, row_bytes,
    validate_limit, validated_run, visit_rows, workspace,
};
use crate::{FindingPage, FindingStaleReason, SupersededFindings, rocks::StateAccess};

impl NativeDatabase {
    /// Read one detector head, labeling changes to either graph or detector inputs.
    /// # Errors
    /// Rejects changed generations, invalid filters and corrupt or over-budget reads.
    pub async fn latest_finding_page(
        &self,
        project: &ProjectId,
        generation: &GenerationId,
        query: Option<&StructuralFindingQuery>,
        historical_names: &[String],
    ) -> Result<Option<FindingPage>, StorageError> {
        self.require_project(project)?;
        if let Some(query) = query {
            validate_limit(query.limit)?;
        }
        if historical_names.len() > 20
            || historical_names
                .iter()
                .any(|name| name.is_empty() || name.len() > 4096)
        {
            return Err(StorageError::InvalidInput { field: "symbols" });
        }
        let generation = generation.clone();
        let query = query.cloned();
        let names = historical_names.to_vec();
        self.state(
            StateAccess::read_only(Some(generation.clone())),
            move |transaction, budget| {
                let Some(manifest) = dataset::Reader::new(transaction, NAMESPACE)
                    .at(NAME)
                    .manifest(budget)?
                else {
                    return Ok(None);
                };
                let run = validated_run(&manifest)?;
                let source = manifest.generation.clone().ok_or_else(corrupt)?;
                let superseded = if source == generation {
                    let current =
                        fingerprint(transaction, budget)?.ok_or(RocksError::GenerationChanged)?;
                    (run.fingerprint != current.digest).then_some(SupersededFindings {
                        reason: FindingStaleReason::InputsChanged,
                        generation_id: source,
                        current_generation_id: generation,
                        changed_files: Vec::new(),
                        changed_files_truncated: false,
                    })
                } else {
                    let history = transaction.publications(budget)?;
                    let baseline = run
                        .publication
                        .filter(|_| run.publication_origin == history.origin);
                    let (changed_files, changed_files_truncated) = history.since(baseline);
                    Some(SupersededFindings {
                        reason: FindingStaleReason::GenerationChanged,
                        generation_id: source,
                        current_generation_id: generation,
                        changed_files,
                        changed_files_truncated,
                    })
                };
                let (rows, matched) = match query {
                    Some(filter) if names.is_empty() || superseded.is_some() => {
                        page(transaction, budget, &manifest, &filter, &names)?
                    }
                    _ => (Vec::new(), 0),
                };
                Ok(Some(FindingPage {
                    stats: run.stats,
                    rows,
                    matched,
                    superseded,
                }))
            },
        )
        .await
    }
}

pub(super) fn page(
    transaction: &StateTransaction<'_>,
    budget: &mut ReadBudget,
    manifest: &Manifest,
    request: &StructuralFindingQuery,
    names: &[String],
) -> Result<(Vec<StructuralFinding>, u64), RocksError> {
    let mut output = crate::retrieval::native::RankedRows::new(usize::from(request.limit), order);
    let mut total = 0_u64;
    visit_rows(transaction, budget, manifest, |row, _| {
        if matches(&row, request)? && name_matches(&row, names) {
            total = total.saturating_add(1);
            output.insert(row);
        }
        if output.iter().map(row_bytes).sum::<usize>() > 32 * 1_048_576 {
            return Err(workspace());
        }
        Ok(())
    })?;
    Ok((output.into_vec(), total))
}

fn name_matches(row: &StructuralFinding, names: &[String]) -> bool {
    names.is_empty()
        || names.iter().any(|name| {
            name == row.qualified_name()
                || name == crate::retrieval::native::simple_name(row.qualified_name())
        })
}

impl NativeDatabase {
    /// Refresh a newly published generation only when either configured
    /// threshold has elapsed. A first run has no prior evidence to reuse.
    /// # Errors
    /// Preserves the same input, generation, admission and storage fences as manual refresh.
    pub async fn refresh_findings_after_publication(
        &self,
        generation: GenerationId,
        policy: codevetra_config::BiomarkerRefreshPolicy,
        timeout: Duration,
    ) -> Result<Option<StructuralFindingRefresh>, StorageError> {
        Self::with_preparation_deadline(timeout, async {
            let due = self
                .state_with_timeout(
                    StateAccess::read_only(Some(generation.clone())),
                    timeout,
                    move |transaction, budget| {
                        let Some(head) = dataset::Reader::new(transaction, NAMESPACE)
                            .at(NAME)
                            .manifest(budget)?
                        else {
                            return Ok(true);
                        };
                        let run = validated_run(&head)?;
                        let history = transaction.publications(budget)?;
                        let baseline = run
                            .publication
                            .filter(|_| run.publication_origin == history.origin);
                        let since = history.count.saturating_sub(baseline.unwrap_or_default());
                        let last = head
                            .created
                            .parse::<jiff::Timestamp>()
                            .map_err(|_| corrupt())?;
                        let elapsed = jiff::Timestamp::now()
                            .as_millisecond()
                            .saturating_sub(last.as_millisecond());
                        let age = Duration::from_millis(u64::try_from(elapsed).unwrap_or_default());
                        Ok(policy.due(since, age))
                    },
                )
                .await?;
            if !due {
                return Ok(None);
            }
            self.refresh_findings(timeout, Some(generation))
                .await
                .map(Some)
        })
        .await
    }
}

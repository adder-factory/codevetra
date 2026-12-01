//! A corpus auditor consumes the exact snapshots that form its source revision.

use super::{ObservationCache, ObservedSources, QuerySourceScope};
use crate::{ContentDigest, ProjectError, ProjectSourcePolicy, SourceIndexPolicy};
use codevetra_extract::{
    DiscoveredSource, SourceLimits, SourceReadError, SourceReadOptions, SourceRoot, SourceSnapshot,
};
use std::path::Path;

pub(crate) struct AuditCorpus<'a> {
    root_path: &'a Path,
    pub(crate) files: Vec<DiscoveredSource>,
    root: SourceRoot,
    limits: SourceLimits,
    policy: SourceIndexPolicy,
}

impl<'a> AuditCorpus<'a> {
    pub(crate) fn open(
        root_path: &'a Path,
        admission: &codevetra_db::GenerationSourceAdmission,
        cache: &ObservationCache,
        scope: Option<&QuerySourceScope>,
        cancelled: impl FnMut() -> bool,
    ) -> Result<Self, ProjectError> {
        let policy = ProjectSourcePolicy::published(root_path, Some(admission))?;
        let observation = policy.observation_policy();
        let previous = ObservedSources::matching(cache.latest(), &observation);
        let mut next = ObservedSources::new(observation);
        let limits = crate::source_limits_with_max(
            policy
                .maximum_file_bytes
                .unwrap_or(crate::DEFAULT_MAX_SOURCE_BYTES),
        )?;
        let root = SourceRoot::open_with_policy(root_path, policy.discovery)
            .map_err(|_| ProjectError::ProjectRootUnavailable)?;
        let (files, _) = next.discover(
            previous.as_deref(),
            &root,
            crate::discovery_limits()?,
            scope,
            cancelled,
        )?;
        cache.replace(next);
        Ok(Self {
            root_path,
            files,
            root,
            limits,
            policy: policy.index,
        })
    }

    pub(crate) fn read<E: From<ProjectError>>(
        self,
        mut cancelled: impl FnMut() -> bool,
        mut consume: impl FnMut(&DiscoveredSource, &SourceSnapshot) -> Result<(), E>,
    ) -> Result<(ContentDigest, u64), E> {
        let mut manifest = crate::reserved_manifest(self.files.len())?;
        let mut oversized = 0_u64;
        for file in &self.files {
            if cancelled() {
                return Err(ProjectError::RequestCancelled.into());
            }
            let hash = if file.byte_size()
                > u64::try_from(self.limits.max_source_bytes()).unwrap_or(u64::MAX)
            {
                oversized += 1;
                crate::oversized_source_digest(file)
            } else {
                let snapshot = match self.root.read_with_cancellation(
                    file.path(),
                    SourceReadOptions::new(self.limits, &mut cancelled),
                ) {
                    Ok(snapshot) => snapshot,
                    Err(SourceReadError::UnsupportedLanguage) => continue,
                    Err(_) => return Err(ProjectError::SourceScanFailed.into()),
                };
                consume(file, &snapshot)?;
                snapshot.content_hash().clone()
            };
            manifest.push((file.path().clone(), hash));
        }
        let digest = crate::query_manifest_revision(
            self.root_path,
            &crate::finish_source_manifest(&manifest)?,
            self.policy,
            &mut cancelled,
        )?;
        Ok((digest, oversized))
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ImportAuditError, ImportAuditOptions, ImportAuditRequest, ProjectCancellation,
        ProjectRuntime, RenamePlanError, RenamePlanOptions, RenamePlanRequest, RocksIndexOptions,
        RocksProjectRuntime,
    };
    use codevetra_db::{CurrentGenerationLookup, ExactTextLookup, rocks::StorageRequest};
    use std::time::Duration;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn corpus_audits_keep_oversized_sentinels_and_reject_post_read_content_or_ignore_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let file = project.path().join("lib.rs");
        let marker = project.path().join(".codevetraignore");
        let original = "pub fn target() {}\n";
        std::fs::write(&file, original)?;
        std::fs::write(&marker, "other.rs\n")?;
        std::fs::write(project.path().join("large.rs"), " ".repeat(1024))?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(project.path(), &control).await?;
        let indexed = native
            .index(
                RocksIndexOptions {
                    maximum_file_bytes: Some(128),
                    ..RocksIndexOptions::default()
                },
                &control,
            )
            .await?;
        let runtime = ProjectRuntime::from_native(native.clone());
        let id = native.database().project_id().clone();
        let target = native
            .database()
            .exact_current_symbols_by_name(ExactTextLookup::new(
                CurrentGenerationLookup::new(&id, &indexed.revision.generation_id),
                "target",
                1,
            ))
            .await?
            .pop()
            .ok_or("missing target")?;
        for rename in [false, true] {
            for change in [None, Some(false), Some(true)] {
                std::fs::write(&file, original)?;
                std::fs::write(&marker, "other.rs\n")?;
                let cancellation = ProjectCancellation::new().with_query_scope();
                let scope = cancellation
                    .query_scope
                    .clone()
                    .ok_or("missing request scope")?;
                if let Some(ignore) = change {
                    let edited = if ignore { marker.clone() } else { file.clone() };
                    scope.before_next_validation(move || {
                        assert!(
                            std::fs::write(
                                edited,
                                if ignore {
                                    "lib.rs\n"
                                } else {
                                    "pub fn newer() {}\n"
                                }
                            )
                            .is_ok()
                        );
                    });
                }
                if rename {
                    let result = runtime
                        .plan_rename(RenamePlanRequest {
                            project_id: id.clone(),
                            definition: target.clone(),
                            options: RenamePlanOptions::new(10, 10)?,
                            cancellation,
                        })
                        .await;
                    if change.is_some() {
                        assert!(
                            matches!(result, Err(RenamePlanError::SourceChanged)),
                            "{result:?}"
                        );
                    } else {
                        assert_eq!(serde_json::to_value(result?)?["skippedLargeFiles"], 1);
                    }
                } else {
                    let result = runtime
                        .audit_imports(ImportAuditRequest::new(
                            id.clone(),
                            ImportAuditOptions::default(),
                            cancellation,
                        ))
                        .await;
                    if change.is_some() {
                        assert!(
                            matches!(result, Err(ImportAuditError::SourceChanged)),
                            "{result:?}"
                        );
                    } else {
                        assert_eq!(
                            serde_json::to_value(result?)?["sourceRevision"],
                            indexed.revision.source_revision.as_str()
                        );
                    }
                }
                assert_eq!(scope.discovery_count(), 1);
            }
        }
        native.shutdown().await?;
        Ok(())
    }
}

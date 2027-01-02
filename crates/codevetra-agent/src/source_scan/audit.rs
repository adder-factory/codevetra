//! A corpus auditor consumes the exact snapshots that form its source revision.

use super::{ObservationCache, ObservedSources, QuerySourceScope};
use crate::{ContentDigest, ProjectError, ProjectSourcePolicy, SourceIndexPolicy};
use codevetra_extract::{
    DiscoveredSource, SourceLimits, SourceReadOptions, SourceRoot, SourceSnapshot,
};
use std::path::Path;

pub(crate) struct AuditManifest {
    pub(crate) revision: ContentDigest,
    pub(crate) oversized: u64,
    pub(crate) coordinates_match: bool,
}

impl AuditManifest {
    pub(crate) async fn verify<E: From<ProjectError>>(
        &self,
        runtime: &crate::ProjectRuntime,
        expected_generation: &codevetra_domain::GenerationId,
        expected_source: &str,
        cancellation: &crate::ProjectCancellation,
        evidence_mismatch: E,
        generation_changed: E,
    ) -> Result<(), E> {
        if cancellation.is_cancelled() {
            return Err(ProjectError::RequestCancelled.into());
        }
        let closing = runtime.scan_source(None, cancellation.clone()).await?;
        if self.revision.as_str() != expected_source || closing.digest != self.revision {
            return Err(ProjectError::QuerySourceChanged.into());
        }
        if !self.coordinates_match {
            // The reference lookup can observe a newer publication than the opening
            // snapshot. Only diagnose bad coordinates while that snapshot is current.
            let snapshot = runtime.published_snapshot(cancellation).await?;
            let current = snapshot
                .as_ref()
                .and_then(|project| project.current.as_ref());
            if current.is_none_or(|current| &current.generation_id != expected_generation) {
                return Err(generation_changed);
            }
            return Err(evidence_mismatch);
        }
        Ok(())
    }
}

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

    pub(crate) fn read<E: PartialEq + From<ProjectError>>(
        self,
        mut cancelled: impl FnMut() -> bool,
        evidence_mismatch: &E,
        mut consume: impl FnMut(&DiscoveredSource, &SourceSnapshot) -> Result<(), E>,
    ) -> Result<AuditManifest, E> {
        let mut coordinates_match = true;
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
                let Some(snapshot) = super::listed_source(
                    file.path(),
                    self.root.read_listed_with_cancellation(
                        file.path(),
                        SourceReadOptions::new(self.limits, &mut cancelled),
                    ),
                    true,
                )?
                else {
                    continue;
                };
                // Keep hashing the bytes that invalidated an indexed span. A later
                // restore must not turn a confirmed source edit into a corrupt span.
                if coordinates_match && let Err(error) = consume(file, &snapshot) {
                    if &error != evidence_mismatch {
                        return Err(error);
                    }
                    coordinates_match = false;
                }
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
        Ok(AuditManifest {
            revision: digest,
            oversized,
            coordinates_match,
        })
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
    async fn audits_distinguish_republication_of_the_same_bytes_from_invalid_coordinates()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "pub fn target() {}\n")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &control).await?;
        native.index(RocksIndexOptions::default(), &control).await?;
        let runtime = ProjectRuntime::from_native(native.clone());
        let project = native.database().project_id();
        for rename in [false, true] {
            let current = native.status(&control).await?.current.ok_or("generation")?;
            let target = native
                .database()
                .exact_current_symbols_by_name(ExactTextLookup::new(
                    CurrentGenerationLookup::new(project, &current.generation_id),
                    "target",
                    1,
                ))
                .await?
                .pop()
                .ok_or("target")?;
            let cancellation = ProjectCancellation::new().with_query_scope();
            let scope = cancellation.query_scope.as_ref().ok_or("request scope")?;
            let writer = native.clone();
            let request = control.clone();
            let handle = tokio::runtime::Handle::current();
            scope.before_next_validation(move || {
                let replacement = handle
                    .block_on(writer.index(
                        RocksIndexOptions {
                            force: true,
                            ..RocksIndexOptions::default()
                        },
                        &request,
                    ))
                    .unwrap_or_else(|e| panic!("republish: {e}"));
                assert_ne!(replacement.revision.generation_id, current.generation_id);
                assert_eq!(
                    replacement.revision.source_revision,
                    current.source_revision
                );
            });
            if rename {
                let error = runtime
                    .plan_rename(RenamePlanRequest {
                        project_id: project.clone(),
                        definition: target,
                        options: RenamePlanOptions::new(10, 10)?,
                        cancellation,
                    })
                    .await
                    .err()
                    .ok_or("rename accepted a replaced generation")?;
                assert_eq!(error, RenamePlanError::GenerationChanged);
            } else {
                let error = runtime
                    .audit_imports(ImportAuditRequest::new(
                        project.clone(),
                        ImportAuditOptions::default(),
                        cancellation,
                    ))
                    .await
                    .err()
                    .ok_or("imports accepted a replaced generation")?;
                assert_eq!(error, ImportAuditError::GenerationChanged);
            }
        }
        native.shutdown().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn replacing_an_enumerated_source_with_a_dangling_symlink_is_membership_drift()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let source = project.path().join("lib.rs");
        std::fs::write(&source, "pub fn target() {}\n")?;
        let root = codevetra_extract::SourceRoot::open(project.path())?;
        let corpus = super::AuditCorpus {
            root_path: project.path(),
            files: root.discover(crate::discovery_limits()?)?,
            root,
            limits: crate::source_limits_with_max(crate::DEFAULT_MAX_SOURCE_BYTES)?,
            policy: crate::project_source_policy(project.path())?.index,
        };
        assert_eq!(corpus.files.len(), 1);
        std::fs::remove_file(&source)?;
        std::os::unix::fs::symlink("missing.rs", source)?;
        let observed = corpus.read(|| false, &ImportAuditError::EvidenceMismatch, |_, _| Ok(()));
        assert_eq!(observed.map(|_| ()), Err(ImportAuditError::SourceChanged));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_coordinates_on_the_indexed_bytes_remain_an_evidence_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "pub fn target() {}\n")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &control).await?;
        let indexed = native.index(RocksIndexOptions::default(), &control).await?;
        let runtime = ProjectRuntime::from_native(native.clone());
        let cancellation = ProjectCancellation::new().with_query_scope();
        let current = runtime
            .published_snapshot(&cancellation)
            .await?
            .and_then(|p| p.current)
            .ok_or("generation")?;
        let cache = native.observations.clone();
        let scope = cancellation.query_scope.clone();
        let path = root.path().to_owned();
        let manifest = tokio::task::spawn_blocking(move || {
            let corpus = super::AuditCorpus::open(
                &path,
                &current.source_admission,
                &cache,
                scope.as_deref(),
                || false,
            )?;
            corpus.read(
                || false,
                &ImportAuditError::EvidenceMismatch,
                |_, snapshot| {
                    snapshot
                        .source()
                        .get(..usize::MAX)
                        .ok_or(ImportAuditError::EvidenceMismatch)?;
                    Ok(())
                },
            )
        })
        .await??;
        assert_eq!(manifest.revision, indexed.revision.source_revision);
        assert_eq!(
            manifest
                .verify(
                    &runtime,
                    &indexed.revision.generation_id,
                    indexed.revision.source_revision.as_str(),
                    &cancellation,
                    ImportAuditError::EvidenceMismatch,
                    ImportAuditError::GenerationChanged,
                )
                .await,
            Err(ImportAuditError::EvidenceMismatch)
        );
        let replacement = native
            .index(
                RocksIndexOptions {
                    force: true,
                    ..RocksIndexOptions::default()
                },
                &control,
            )
            .await?;
        assert_ne!(
            replacement.revision.generation_id,
            indexed.revision.generation_id
        );
        assert_eq!(
            replacement.revision.source_revision,
            indexed.revision.source_revision
        );
        let import = manifest
            .verify(
                &runtime,
                &indexed.revision.generation_id,
                indexed.revision.source_revision.as_str(),
                &cancellation,
                ImportAuditError::EvidenceMismatch,
                ImportAuditError::GenerationChanged,
            )
            .await;
        let rename = manifest
            .verify(
                &runtime,
                &indexed.revision.generation_id,
                indexed.revision.source_revision.as_str(),
                &cancellation,
                RenamePlanError::EvidenceMismatch,
                RenamePlanError::GenerationChanged,
            )
            .await;
        assert_eq!(
            (import, rename),
            (
                Err(ImportAuditError::GenerationChanged),
                Err(RenamePlanError::GenerationChanged)
            )
        );
        native.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_truncated_import_span_restored_before_validation_still_proves_source_drift()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let main = project.path().join("main.ts");
        let original = "import { target } from './dep';\ntarget();\n";
        std::fs::write(&main, original)?;
        std::fs::write(
            project.path().join("dep.ts"),
            "export function target() {}\n",
        )?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(project.path(), &control).await?;
        native.index(RocksIndexOptions::default(), &control).await?;
        let runtime = ProjectRuntime::from_native(native.clone());
        let project_id = native.database().project_id().clone();
        let rows = native
            .database()
            .current_import_evidence(&project_id)
            .await?;
        assert!(
            rows.iter()
                .any(|row| row.path() == "main.ts" && row.end_byte() > 0)
        );
        let cancellation = ProjectCancellation::new().with_query_scope();
        let scope = cancellation.query_scope.clone().ok_or("request scope")?;
        std::fs::write(&main, "")?;
        let restore = main.clone();
        scope.before_next_validation(move || assert!(std::fs::write(restore, original).is_ok()));
        let result = runtime
            .audit_imports(ImportAuditRequest::new(
                project_id,
                ImportAuditOptions::default(),
                cancellation,
            ))
            .await;
        assert_eq!(std::fs::read_to_string(main)?, original);
        assert_eq!(result, Err(ImportAuditError::SourceChanged));
        assert_eq!(scope.discovery_count(), 1);
        native.shutdown().await?;
        Ok(())
    }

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
            for edit in [
                None,
                Some((&file, "pub fn newer() {}\n")),
                Some((&marker, "lib.rs\n")),
            ] {
                std::fs::write(&file, original)?;
                std::fs::write(&marker, "other.rs\n")?;
                let cancellation = ProjectCancellation::new().with_query_scope();
                let scope = cancellation
                    .query_scope
                    .clone()
                    .ok_or("missing request scope")?;
                if let Some((path, replacement)) = edit {
                    let edited = path.clone();
                    scope.before_next_validation(move || {
                        assert!(std::fs::write(edited, replacement).is_ok());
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
                    assert_corpus_rename_result(result, edit.is_some())?;
                } else {
                    let result = runtime
                        .audit_imports(ImportAuditRequest::new(
                            id.clone(),
                            ImportAuditOptions::default(),
                            cancellation,
                        ))
                        .await;
                    assert_corpus_import_result(
                        result,
                        edit.is_some(),
                        indexed.revision.source_revision.as_str(),
                    )?;
                }
                assert_eq!(scope.discovery_count(), 1);
            }
        }
        native.shutdown().await?;
        Ok(())
    }

    fn assert_corpus_rename_result(
        result: Result<crate::RenamePlan, RenamePlanError>,
        changed: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if changed {
            assert!(
                matches!(result, Err(RenamePlanError::SourceChanged)),
                "{result:?}"
            );
        } else {
            assert_eq!(serde_json::to_value(result?)?["skippedLargeFiles"], 1);
        }
        Ok(())
    }

    fn assert_corpus_import_result(
        result: Result<crate::ImportAuditReport, ImportAuditError>,
        changed: bool,
        source_revision: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if changed {
            assert!(
                matches!(result, Err(ImportAuditError::SourceChanged)),
                "{result:?}"
            );
        } else {
            assert_eq!(
                serde_json::to_value(result?)?["sourceRevision"],
                source_revision
            );
        }
        Ok(())
    }
}

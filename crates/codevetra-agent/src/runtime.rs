//! The shared feature runtime borrows one native project owner.

use codevetra_db::rocks::RetentionPolicy;
use std::future::Future;

use super::{
    Arc, CodeVetraDatabase, ContentDigest, Duration, GenerationRetentionStatus, HistoryIndexError,
    HistoryIndexOptions, HistoryIndexStatus, IndexAdmissionReconciliation, IndexFailure,
    IndexLiveSource, IndexOptions, IndexPublication, IndexReport, Instant, IssueHistoryIndexError,
    IssueHistoryIndexOptions, IssueHistoryIndexRequest, IssueHistoryIndexStatus,
    MAX_CONCURRENT_SOURCE_SCANS, NativeBuildProgress, Path, PathBuf, PipelineFailureReason,
    PipelineStage, ProjectCancellation, ProjectError, ProjectId, ProjectSourceIdentity,
    ProjectStatus, RocksIndexOptions, RocksMaintenanceReport, RocksProjectError,
    RocksProjectRuntime, Semaphore, SourceDriftPolicy, SourceScanCounters,
    history_unavailable_reason, issue_history_unavailable_reason, load_project_source_settings,
    monotonic_millis, project_root_identity, source_revision,
};
use codevetra_db::rocks::{RocksError, StorageRequest, StoreCreation};
use codevetra_domain::GenerationDigestVersion;

impl ProjectError {
    /// Measured generation charge, when a stage rejected one.
    #[must_use]
    pub const fn generation_capacity(&self) -> Option<&codevetra_db::GenerationCapacity> {
        match self {
            Self::IndexCapacity(detail) => Some(&detail.capacity),
            _ => None,
        }
    }

    /// Known project-relative input shared by the watcher and failure receipt.
    #[must_use]
    pub fn index_failure_path(&self) -> Option<codevetra_domain::NormalizedPath> {
        use codevetra_domain::NormalizedPath;
        match self {
            Self::IndexCapacity(detail) => detail.path.clone(),
            Self::SourceReadFailed { path, .. } => Some(path.clone()),
            Self::IndexStageFileFailed { failure, .. } => Some(failure.path().clone()),
            Self::IgnoreMarkerTooLarge(marker) => marker.project_path().cloned(),
            Self::ProjectConfiguration(_) => NormalizedPath::parse(".codevetra/config.json").ok(),
            Self::ScipOverlayInvalid => NormalizedPath::parse(".codevetra/scip/overlay.scip").ok(),
            _ => None,
        }
    }

    /// Keep named read budgets actionable and other status failures source-free.
    #[must_use]
    pub fn status_read_error(error: &codevetra_db::StorageError) -> Self {
        let cause = crate::retrieval::storage_failure_cause(error);
        if cause.native_budget().is_none() {
            return Self::StatusReadFailed(cause);
        }
        Self::RetrievalFailed {
            stage: crate::RetrievalFailureStage::Retrieval,
            cause,
        }
    }
}

impl RocksProjectError {
    /// Preserve the pipeline cause, cleanup result and failure receipt of a native attempt.
    #[must_use]
    pub fn into_index_failure(self) -> IndexFailure {
        index_error(self)
    }

    /// A status probe has no index stage. Preserve its storage or source cause.
    #[must_use]
    pub fn status_error(&self) -> ProjectError {
        use crate::RetrievalFailureCause as Cause;
        let cause = match self {
            Self::Storage(RocksError::GenerationChanged) => return query_publication_changed(),
            Self::Storage(RocksError::Cancelled) => return ProjectError::RequestCancelled,
            Self::Storage(
                RocksError::Limit { resource }
                | RocksError::Operation {
                    operation: resource @ "operation_deadline",
                },
            ) => {
                return ProjectError::status_read_error(
                    &codevetra_db::StorageError::from_native_limit(resource),
                );
            }
            Self::Storage(RocksError::Corrupt { .. } | RocksError::Format) => {
                Cause::NativeRecordInvalid
            }
            Self::Storage(_) => Cause::StorageUnavailable,
            other => return classify_native_error(other),
        };
        ProjectError::StatusReadFailed(cause)
    }
}

fn query_publication_changed() -> ProjectError {
    ProjectError::RetrievalFailed {
        stage: crate::RetrievalFailureStage::Retrieval,
        cause: crate::RetrievalFailureCause::GenerationChanged,
    }
}

fn snapshot_freshness(
    current: Option<&codevetra_db::ProjectCurrentGeneration>,
    source: &crate::RocksStatus,
) -> Result<bool, ProjectError> {
    let Some(generation) = current else {
        return Ok(false);
    };
    if !source.observed_admission.admits_publication(
        generation.source_admission.run_excludes(),
        generation.source_admission.maximum_file_bytes(),
    ) {
        return Err(query_publication_changed());
    }
    Ok(
        generation.source_revision == source.live_source_revision.as_str()
            && generation.digest_version == GenerationDigestVersion::CURRENT,
    )
}

/// Whole-operation budget of one index request: the source scan, every native
/// stage, graph preparation, publication and source verification, including
/// bounded source-drift rebuilds. Each storage call inside it keeps its own
/// five-minute bound, and a stage without genuine progress is stopped after
/// [`codevetra_indexer::NATIVE_PROGRESS_TIMEOUT`]. Its expiry is reported as
/// `index_deadline_exceeded` at the stage the attempt reached.
pub const INDEX_OPERATION_TIMEOUT: Duration = Duration::from_hours(2);
/// Longest an index request waits for another project writer to finish.
const INDEX_WRITER_WAIT: Duration = Duration::from_mins(5);
const SOURCE_REBUILD_ATTEMPTS: usize = 3;
const INDEX_ADMISSION_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Project-scoped graph, source and auxiliary services sharing one `RocksDB` owner.
#[derive(Clone)]
pub struct ProjectRuntime {
    pub(super) root: PathBuf,
    pub(super) root_identity: String,
    pub(super) repository_fingerprint: ContentDigest,
    pub(super) database: CodeVetraDatabase,
    pub(super) native: Arc<RocksProjectRuntime>,
    pub(super) source_scan_permits: Arc<Semaphore>,
    pub(super) source_scans: Arc<SourceScanCounters>,
    /// Linked worktree that Git comparisons describe instead of `root`.
    pub(super) changes: Option<crate::linked_worktree::ChangeCheckout>,
}

impl ProjectRuntime {
    /// Open the project's embedded database and its bounded storage workers.
    /// # Errors
    /// Rejects unsafe ownership, an occupied primary, invalid policies or native startup failures.
    pub async fn open(root: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let request = StorageRequest::new(Duration::from_secs(30)).map_err(native_storage_error)?;
        Self::open_with_request(root, &request).await
    }

    /// Open while retaining the caller's cancellation and remaining deadline.
    /// # Errors
    /// Rejects stopped requests, unsafe ownership or bounded native startup failure.
    pub async fn open_with_request(
        root: impl AsRef<Path>,
        request: &StorageRequest,
    ) -> Result<Self, ProjectError> {
        Self::open_with_creation(root, StoreCreation::IfMissing, request).await
    }

    /// Open while deciding whether missing storage may be created.
    /// # Errors
    /// Reports missing storage that must not be created, stopped requests, unsafe
    /// ownership or bounded native startup failure.
    pub async fn open_with_creation(
        root: impl AsRef<Path>,
        creation: StoreCreation,
        request: &StorageRequest,
    ) -> Result<Self, ProjectError> {
        RocksProjectRuntime::open_with_creation(root, creation, request)
            .await
            .map(Self::from_native)
            .map_err(|error| classify_native_error(&error))
    }

    /// Share the already-opened owner with the complete typed feature service.
    #[must_use]
    pub fn from_native(native: Arc<RocksProjectRuntime>) -> Self {
        let root = native.project_root_for_host_operations().to_path_buf();
        let repository_fingerprint = native.identity().clone();
        let root_identity = project_root_identity(&repository_fingerprint);
        Self {
            root,
            root_identity,
            repository_fingerprint,
            database: native.database().clone(),
            native,
            source_scan_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_SOURCE_SCANS)),
            source_scans: Arc::default(),
            changes: None,
        }
    }

    /// Inspect a source checkout without opening a database.
    /// # Errors
    /// Rejects a missing root or incomplete bounded source manifest.
    pub fn inspect_source_identity(
        root: impl AsRef<Path>,
    ) -> Result<ProjectSourceIdentity, ProjectError> {
        let root = std::fs::canonicalize(root).map_err(|_| ProjectError::ProjectRootUnavailable)?;
        if !root.is_dir() {
            return Err(ProjectError::ProjectRootUnavailable);
        }
        let source = source_revision(&root)?;
        Ok(ProjectSourceIdentity {
            repository_fingerprint: crate::relocation::resolved_identity(&root)?,
            source_revision: source.digest,
            v1_source_manifest: source.v1_source_manifest,
            files: source.files,
            source_bytes: source.source_bytes,
        })
    }

    /// Stable project identity is available before the first index.
    /// # Errors
    /// A cancelled or closed owner cannot register new agent state.
    pub fn register_agent_state_project(
        &self,
    ) -> impl Future<Output = Result<ProjectId, ProjectError>> {
        std::future::ready(
            CodeVetraDatabase::request_control(Duration::from_secs(30))
                .map_err(|_| ProjectError::RequestCancelled)
                .map(|_| self.database.project_id().clone()),
        )
    }

    /// Subscribe to the native owner's publications for optional detector work.
    #[must_use]
    pub fn biomarker_publications(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<crate::BiomarkerPublication>> {
        self.native.biomarker_publications()
    }

    /// Compare the complete current publication with live source bytes.
    /// # Errors
    /// Rejects failed native reads, source scans or cancellation.
    pub async fn status(&self) -> Result<ProjectStatus, ProjectError> {
        self.status_with_cancellation(ProjectCancellation::new())
            .await
    }

    /// Compare live source using the publication's exact source admission policy.
    /// # Errors
    /// Rejects failed bounded native reads, source scans or requested cancellation.
    pub async fn status_with_cancellation(
        &self,
        cancellation: ProjectCancellation,
    ) -> Result<ProjectStatus, ProjectError> {
        self.status_observing(cancellation, false)
            .await
            .map(|(status, _)| status)
    }

    /// Compare source freshness and watcher retry inputs in the same scan.
    /// # Errors
    /// Rejects the same storage and source failures as [`Self::status`].
    pub async fn status_for_watcher(
        &self,
    ) -> Result<(ProjectStatus, crate::ProjectWatchInputs), ProjectError> {
        self.status_observing(ProjectCancellation::new(), false)
            .await
    }

    /// Compare live source with the current publication. Settled file hashes
    /// and, when configured, directory listings can be reused under the same policy.
    /// Ignore rules, tracked paths, file sizes and source stamps are checked
    /// on every observation.
    /// # Errors
    /// Rejects failed bounded native reads, source scans or requested cancellation.
    pub async fn freshness_status(
        &self,
        cancellation: ProjectCancellation,
    ) -> Result<ProjectStatus, ProjectError> {
        self.status_observing(cancellation.with_query_scope(), true)
            .await
            .map(|(status, _)| status)
    }

    /// Read the published snapshot and its live freshness for indexed evidence.
    /// A change to the request's source inventory leaves the snapshot readable and stale.
    /// # Errors
    /// Propagates storage, admission, cancellation and other source failures.
    pub async fn query_snapshot(
        &self,
        cancellation: ProjectCancellation,
    ) -> Result<(Option<codevetra_db::ProjectSnapshot>, bool), ProjectError> {
        if let Some(status) = crate::source_scan::stable_query_source(
            self.freshness_status(cancellation.clone()).await,
        )? {
            return Ok((status.snapshot, status.fresh));
        }
        Ok((self.published_snapshot(&cancellation).await?, false))
    }

    /// Read the current publication and validate its stored source admission.
    /// # Errors
    /// Propagates storage, cancellation, and invalid publication metadata.
    pub async fn published_snapshot(
        &self,
        cancellation: &ProjectCancellation,
    ) -> Result<Option<codevetra_db::ProjectSnapshot>, ProjectError> {
        let snapshot = crate::cancellable_project_read(cancellation, async {
            self.database
                .project_snapshot_by_root(&self.root_identity)
                .await
                .map_err(|error| ProjectError::status_read_error(&error))
        })
        .await?;
        if snapshot
            .as_ref()
            .and_then(|project| project.current.as_ref())
            .is_some_and(|current| {
                !codevetra_db::rocks::GraphPublicationInput::valid_stored_admission(
                    current.source_admission.run_excludes(),
                    current.source_admission.maximum_file_bytes(),
                )
            })
        {
            return Err(query_publication_changed());
        }
        Ok(snapshot)
    }

    async fn status_observing(
        &self,
        cancellation: ProjectCancellation,
        reuse: bool,
    ) -> Result<(ProjectStatus, crate::ProjectWatchInputs), ProjectError> {
        let request = CodeVetraDatabase::request_control(Duration::from_secs(30))
            .map_err(|error| ProjectError::status_read_error(&error))?;
        let operation =
            self.native
                .status_in_scope(&request, reuse, cancellation.query_scope.clone());
        tokio::pin!(operation);
        let source = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                request.cancel();
                operation.await
            },
            result = &mut operation => result,
        }
        .map_err(|error| error.status_error())?;
        let snapshot = self
            .database
            .project_snapshot_by_root(&self.root_identity)
            .await
            .map_err(|error| ProjectError::status_read_error(&error))?;
        if cancellation.is_cancelled() {
            return Err(ProjectError::RequestCancelled);
        }
        let current = snapshot
            .as_ref()
            .and_then(|project| project.current.as_ref());
        let fresh = snapshot_freshness(current, &source)?;
        let status = ProjectStatus {
            completeness: crate::IndexCompleteness::from_generation(current),
            snapshot,
            live_source_revision: source.live_source_revision,
            fresh,
        };
        let inputs = crate::ProjectWatchInputs {
            settings: source.observed_admission.into_settings(),
            admitted_paths: source.admitted_paths,
        };
        Ok((status, inputs))
    }

    /// Publish a complete graph or reuse the exact current revision.
    /// # Errors
    /// Rejects invalid policies, exhausted bounds, changed source or publication failure.
    pub async fn index(&self, options: IndexOptions) -> Result<IndexReport, ProjectError> {
        self.index_with_cancellation(options, ProjectCancellation::new())
            .await
    }

    /// Cancel source, worker and storage work through the native owner's retained operation.
    /// # Errors
    /// Preserves the previous complete graph if this request cannot publish.
    pub async fn index_with_cancellation(
        &self,
        options: IndexOptions,
        cancellation: ProjectCancellation,
    ) -> Result<IndexReport, ProjectError> {
        self.index_with_cancellation_detail(options, cancellation)
            .await
            .map_err(IndexFailure::into_error)
    }

    /// Publish while preserving independent cleanup errors.
    /// # Errors
    /// Returns the primary failure and any cleanup failure retained by native publication.
    pub async fn index_with_failure_detail(
        &self,
        options: IndexOptions,
    ) -> Result<IndexReport, IndexFailure> {
        self.index_with_cancellation_detail(options, ProjectCancellation::new())
            .await
    }

    /// Publish one bounded native operation and retain auxiliary outcomes separately.
    /// # Errors
    /// Returns source, admission, worker, cancellation or publication failures.
    pub async fn index_with_cancellation_detail(
        &self,
        options: IndexOptions,
        cancellation: ProjectCancellation,
    ) -> Result<IndexReport, IndexFailure> {
        let started = Instant::now();
        let request = CodeVetraDatabase::operation_control(INDEX_OPERATION_TIMEOUT)
            .map_err(|_| ProjectError::RequestCancelled)?;
        let writer_wait = tokio::time::Instant::now() + INDEX_WRITER_WAIT;
        for attempt in 0..SOURCE_REBUILD_ATTEMPTS {
            let result = self
                .index_once_admitted(&options, &cancellation, &request, writer_wait)
                .await;
            match result {
                Ok(mut report) => {
                    if options.refresh_history {
                        self.attach_history(&mut report, cancellation).await;
                    }
                    if let Some(profile) = report.profile.as_mut() {
                        profile.total_millis = monotonic_millis(started.elapsed());
                    }
                    return Ok(report);
                }
                Err(failure)
                    if options.source_drift == SourceDriftPolicy::Rebuild
                        && attempt + 1 < SOURCE_REBUILD_ATTEMPTS
                        && matches!(failure.error(), ProjectError::SourceChangedDuringIndex) => {}
                Err(failure) => return Err(failure),
            }
        }
        Err(ProjectError::SourceChangedDuringIndex.into())
    }

    /// Run one index attempt, waiting until `writer_wait` while another
    /// project writer holds the index lease.
    async fn index_once_admitted(
        &self,
        options: &IndexOptions,
        cancellation: &ProjectCancellation,
        request: &StorageRequest,
        writer_wait: tokio::time::Instant,
    ) -> Result<IndexReport, IndexFailure> {
        loop {
            match self
                .index_once(options.clone(), cancellation.clone(), request)
                .await
            {
                Err(failure) if matches!(failure.error(), ProjectError::IndexLeaseBusy) => {
                    // A watcher can have published before completing its
                    // maintenance. Wait within the original request rather
                    // than failing an explicit no-op reconciliation.
                    // The operation budget does not extend this wait.
                    if tokio::time::Instant::now() >= writer_wait {
                        return Err(failure);
                    }
                    tokio::select! {
                        biased;
                        () = cancellation.cancelled() => return Err(ProjectError::RequestCancelled.into()),
                        error = request.stopped() => return Err(native_storage_error(error).into()),
                        () = tokio::time::sleep_until(writer_wait.min(tokio::time::Instant::now() + INDEX_ADMISSION_POLL_INTERVAL)) => {},
                    }
                }
                result => return result,
            }
        }
    }

    async fn index_once(
        &self,
        options: IndexOptions,
        cancellation: ProjectCancellation,
        request: &StorageRequest,
    ) -> Result<IndexReport, IndexFailure> {
        let progress = NativeBuildProgress::default();
        cancellation.attach_index_supervisor(progress.clone());
        let input = RocksIndexOptions {
            workers: Some(options.max_workers),
            force: options.force,
            additional_excludes: if options.admission_reconciliation
                == IndexAdmissionReconciliation::PreserveCurrent
                && options.additional_excludes.is_empty()
            {
                None
            } else {
                Some(options.additional_excludes.clone())
            },
            maximum_file_bytes: options.max_source_bytes,
            progress: Some(progress),
        };
        let operation = self.native.index(input, request);
        tokio::pin!(operation);
        let report = tokio::select! {
            biased;
            ()=cancellation.cancelled()=>{request.cancel(); operation.await.map_err(index_error)?},
            result=&mut operation=>result.map_err(index_error)?,
        };
        let output = IndexReport {
            skipped_items: report.counts.skipped_items,
            changed_bytes: if report.unchanged {
                0
            } else {
                report.revision.changed_bytes
            },
            incremental_files: report.incremental_files,
            project_id: self.database.project_id().clone(),
            generation_id: report.revision.generation_id,
            source_revision: report.revision.source_revision,
            parse_cache_contract_digest: report.parse_cache_contract_digest,
            content_digest: report
                .revision
                .content_digest
                .ok_or(ProjectError::IndexPublicationFailed)?,
            workers: report.workers,
            published: !report.unchanged,
            publication: if report.unchanged {
                IndexPublication::Skipped {
                    reason: "unchanged_source",
                    generation_remains_current: true,
                }
            } else {
                IndexPublication::Published
            },
            native: report.native,
            history: HistoryIndexStatus::Unavailable {
                reason: "not_requested",
            },
            issue_history: IssueHistoryIndexStatus::Unavailable {
                reason: "not_requested",
            },
            profile: options.profile.then_some(report.profile),
            retention: GenerationRetentionStatus::Attempted {
                report: RocksMaintenanceReport {
                    graph: report.retention_progress,
                    graph_error: report.retention_error,
                    parse_cache: report.parse_cache_retention,
                    parse_cache_error: report.parse_cache_retention_error,
                    auxiliary: report.auxiliary_retention,
                    auxiliary_error: report.auxiliary_retention_error,
                },
            },
            live_source: if report.fresh {
                IndexLiveSource::Matched
            } else if report.source_verification_error.is_some() {
                IndexLiveSource::Unverified
            } else {
                IndexLiveSource::ChangedAfterPublication
            },
        };
        if output.live_source != IndexLiveSource::Matched
            && options.source_drift == SourceDriftPolicy::Rebuild
        {
            return Err(IndexFailure::source_drift(report.verification_cause));
        }
        Ok(output)
    }

    async fn attach_history(&self, report: &mut IndexReport, cancellation: ProjectCancellation) {
        let started = Instant::now();
        let history = async {
            let settings = load_project_source_settings(&self.root)
                .map_err(|_| HistoryIndexError::InvalidOptions)?;
            let channels = (settings.enable_churn(), settings.enable_co_change());
            if !channels.0 && !channels.1 {
                self.database
                    .clear_file_history(&report.project_id)
                    .await
                    .map_err(|_| HistoryIndexError::StorageUnavailable)?;
                return Err(HistoryIndexError::DisabledByProjectConfig);
            }
            let prepared = self
                .prepare_git_history_reusing(
                    HistoryIndexOptions::default(),
                    channels,
                    cancellation.clone(),
                )
                .await?;
            self.persist_git_history(report.project_id.clone(), prepared)
                .await
        }
        .await;
        report.history = match history {
            Ok(report) => HistoryIndexStatus::Indexed { report },
            Err(error) => HistoryIndexStatus::Unavailable {
                reason: history_unavailable_reason(error),
            },
        };
        if let Some(profile) = report.profile.as_mut() {
            profile.history_millis = monotonic_millis(started.elapsed());
        }
        let started = Instant::now();
        let issue_history = async {
            let settings = load_project_source_settings(&self.root)
                .map_err(|_| IssueHistoryIndexError::InvalidOptions)?;
            if !settings.enable_issue_history() {
                self.database
                    .clear_issue_history(&report.project_id, &report.generation_id)
                    .await
                    .map_err(|_| IssueHistoryIndexError::StorageUnavailable)?;
                return Err(IssueHistoryIndexError::DisabledByProjectConfig);
            }
            self.refresh_issue_history(IssueHistoryIndexRequest {
                project_id: report.project_id.clone(),
                generation_id: report.generation_id.clone(),
                options: IssueHistoryIndexOptions::default(),
                cancellation,
            })
            .await
        }
        .await;
        report.issue_history = match issue_history {
            Ok(report) => IssueHistoryIndexStatus::Indexed { report },
            Err(error) => IssueHistoryIndexStatus::Unavailable {
                reason: issue_history_unavailable_reason(error),
            },
        };
        if let Some(profile) = report.profile.as_mut() {
            profile.issue_history_millis = monotonic_millis(started.elapsed());
        }
    }

    /// Advance independent graph, parse-cache and auxiliary retention budgets.
    /// # Errors
    /// Returns failed admission or shutdown while preserving committed partial cleanup.
    pub async fn maintain_retention(&self) -> Result<GenerationRetentionStatus, ProjectError> {
        let request = StorageRequest::new(Duration::from_secs(30)).map_err(native_storage_error)?;
        self.native
            .maintain_retention(&request)
            .await
            .map(|report| GenerationRetentionStatus::Attempted { report })
            .map_err(|error| classify_native_error(&error))
    }

    /// Drain native operations and close storage workers before releasing the project.
    /// # Errors
    /// Retains incomplete ownership for a later shutdown retry.
    pub async fn shutdown(&self) -> Result<(), ProjectError> {
        self.native
            .shutdown()
            .await
            .map_err(|error| classify_native_error(&error))
    }

    /// Drain the owned runtime before a command exits.
    /// # Errors
    /// Returns a native shutdown or outstanding-operation failure.
    pub async fn close(self) -> Result<(), ProjectError> {
        self.shutdown().await
    }
}

pub(super) fn classify_native_error(error: &RocksProjectError) -> ProjectError {
    match error {
        RocksProjectError::Source(error) => error.clone(),
        RocksProjectError::Unrecorded(primary) => classify_native_error(primary),
        RocksProjectError::IndexStage {
            stage,
            bound,
            error,
        } => crate::rocks::classify_attributed_failure(*stage, *bound, error),
        RocksProjectError::SourceChanged => ProjectError::SourceChangedDuringIndex,
        RocksProjectError::Storage(error) => native_storage_error(*error),
        RocksProjectError::Native(codevetra_indexer::NativeRocksGraphError::Storage(error)) => {
            native_storage_error(*error)
        }
        RocksProjectError::Native(codevetra_indexer::NativeRocksGraphError::Native(
            codevetra_indexer::NativePipelineError::IgnoreMarkerTooLarge(marker),
        )) => ProjectError::IgnoreMarkerTooLarge(marker.clone()),
        RocksProjectError::Native(codevetra_indexer::NativeRocksGraphError::Native(
            codevetra_indexer::NativePipelineError::Capacity(detail),
        )) => ProjectError::IndexCapacity(detail.clone()),
        RocksProjectError::Native(codevetra_indexer::NativeRocksGraphError::Native(error)) => {
            if matches!(
                error,
                codevetra_indexer::NativePipelineError::Stage(
                    codevetra_indexer::StageRunError::Cancelled { .. }
                )
            ) {
                return ProjectError::RequestCancelled;
            }
            if let Some(failure) = error.file_failure().cloned() {
                return ProjectError::IndexStageFileFailed {
                    stage: error.stage(),
                    failure,
                };
            }
            ProjectError::IndexStageFailedWithReason {
                stage: error.stage(),
                reason: error
                    .reason()
                    .unwrap_or(PipelineFailureReason::FileProcessingFailed),
            }
        }
        RocksProjectError::Publication(error) => native_storage_error(error.primary),
        _ => ProjectError::IndexFailed,
    }
}
fn index_error(error: RocksProjectError) -> IndexFailure {
    if let RocksProjectError::Unrecorded(primary) = error {
        return index_error(*primary).with_failed_record();
    }
    let cleanup_failed = publication_cleanup_failed(&error);
    let failure = IndexFailure::from(classify_native_error(&error));
    if cleanup_failed {
        failure.with_failed_cleanup()
    } else {
        failure
    }
}
fn publication_cleanup_failed(error: &RocksProjectError) -> bool {
    match error {
        RocksProjectError::Publication(error) => error.cleanup_failure.is_some(),
        RocksProjectError::IndexStage { error, .. } => publication_cleanup_failed(error),
        _ => false,
    }
}

/// Context-free classification of one native storage error.
///
/// A storage error carries no pipeline position, so the stage named here is
/// only a fallback. Index attempts attribute their failures to the stage they
/// actually reached before classifying (see `rocks::failure_stage`).
fn native_storage_error(error: RocksError) -> ProjectError {
    match error {
        RocksError::Cancelled | RocksError::Closed => ProjectError::RequestCancelled,
        RocksError::WriterBusy => ProjectError::IndexLeaseBusy,
        RocksError::StorageMissing => ProjectError::ProjectNotInitialized,
        RocksError::GenerationChanged => ProjectError::SourceChangedDuringIndex,
        RocksError::NewerContract { contract } => ProjectError::SchemaVersionAhead {
            binary_version: env!("CARGO_PKG_VERSION"),
            database_schema_version: i64::from(contract),
            supported_schema_version: i64::from(GenerationDigestVersion::CURRENT.database_value()),
        },
        RocksError::Limit {
            resource: "operation_deadline" | "read_deadline" | "deadline",
        } => ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Reduce,
            reason: PipelineFailureReason::DeadlineExceeded,
        },
        RocksError::Limit {
            resource: "read_rows" | "read_bytes",
        } => ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Reduce,
            reason: PipelineFailureReason::NativeReadCapacityExceeded,
        },
        RocksError::Limit { .. } => ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Reduce,
            reason: PipelineFailureReason::GenerationCapacityExceeded,
        },
        RocksError::Operation {
            operation: "operation_deadline",
        } => ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Publish,
            reason: PipelineFailureReason::DeadlineExceeded,
        },
        _ => ProjectError::IndexFailed,
    }
}

impl ProjectRuntime {
    /// Run one bounded native retention batch, keeping the current generation and readers safe.
    /// # Errors
    /// Rejects invalid limits, concurrent writers, cancellation or storage failure.
    pub async fn prune_generations(
        &self,
        policy: RetentionPolicy,
        cancellation: ProjectCancellation,
    ) -> Result<codevetra_db::rocks::PruneReport, ProjectError> {
        let request = StorageRequest::new(Duration::from_secs(30)).map_err(native_storage_error)?;
        let operation = self.native.prune_generations(policy, &request);
        tokio::pin!(operation);
        tokio::select! {
            biased;
            ()=cancellation.cancelled()=>{request.cancel();operation.await.map_err(|error| classify_native_error(&error))},
            result=&mut operation=>result.map_err(|error| classify_native_error(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_status_preserves_read_limits_without_reclassifying_index_failures() {
        let resource = "read_bytes";
        let error = RocksProjectError::Storage(RocksError::Limit { resource });
        assert_eq!(
            error.status_error().native_budget(),
            Some(codevetra_db::NativeBudgetError::Capacity { resource })
        );
        assert_eq!(
            classify_native_error(&error),
            ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Reduce,
                reason: PipelineFailureReason::NativeReadCapacityExceeded,
            }
        );
        assert_eq!(
            RocksProjectError::Storage(RocksError::GenerationChanged).status_error(),
            query_publication_changed()
        );
    }

    #[test]
    fn status_reads_preserve_named_budgets_and_deadlines_on_both_paths() {
        use crate::RetrievalFailureCause as Cause;
        use codevetra_db::StorageError;
        for (resource, cause) in [
            (
                "read_rows",
                Cause::NativeCapacityExceeded {
                    resource: "read_rows",
                },
            ),
            ("read_deadline", Cause::StorageTimeout),
        ] {
            let expected = ProjectError::RetrievalFailed {
                stage: crate::RetrievalFailureStage::Retrieval,
                cause,
            };
            assert_eq!(
                ProjectError::status_read_error(&StorageError::from_native_limit(resource)),
                expected
            );
            assert_eq!(
                RocksProjectError::Storage(RocksError::Limit { resource }).status_error(),
                expected
            );
        }
        let deadline = RocksError::Operation {
            operation: "operation_deadline",
        };
        assert_eq!(
            RocksProjectError::Storage(deadline).status_error(),
            ProjectError::RetrievalFailed {
                stage: crate::RetrievalFailureStage::Retrieval,
                cause: Cause::StorageTimeout,
            }
        );
    }

    #[test]
    fn status_reads_keep_corruption_unavailability_and_cancellation_distinct() {
        use crate::RetrievalFailureCause as Cause;
        use codevetra_db::StorageError;
        for (snapshot, native, cause) in [
            (
                StorageError::NativeRecordInvalid,
                RocksError::Format,
                Cause::NativeRecordInvalid,
            ),
            (
                StorageError::DatabaseOperation {
                    operation: "snapshot",
                },
                RocksError::Closed,
                Cause::StorageUnavailable,
            ),
        ] {
            let expected = ProjectError::StatusReadFailed(cause);
            assert_eq!(ProjectError::status_read_error(&snapshot), expected);
            assert_eq!(RocksProjectError::Storage(native).status_error(), expected);
        }
        assert_eq!(
            RocksProjectError::Storage(RocksError::Cancelled).status_error(),
            ProjectError::RequestCancelled
        );
    }

    /// Attributing a publication failure to its stage must not hide the
    /// independent cleanup failure that the next attempt has to retry.
    #[test]
    fn attributed_publication_failures_keep_their_cleanup_failure() {
        let primary = RocksProjectError::Publication(codevetra_db::rocks::GraphPublicationError {
            primary: RocksError::Limit {
                resource: "read_deadline",
            },
            cleanup_failure: Some(RocksError::Closed),
        });
        let failure = index_error(RocksProjectError::IndexStage {
            stage: PipelineStage::Publish,
            bound: crate::IndexStopBound::StageStorage,
            error: Box::new(primary),
        });
        assert!(failure.cleanup_failed());
        assert_eq!(
            failure.error(),
            &ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Publish,
                reason: PipelineFailureReason::DeadlineExceeded,
            }
        );
    }

    #[test]
    fn native_read_bounds_and_deadlines_keep_their_classification() {
        for resource in ["read_rows", "read_bytes"] {
            assert_eq!(
                native_storage_error(RocksError::Limit { resource }),
                ProjectError::IndexStageFailedWithReason {
                    stage: PipelineStage::Reduce,
                    reason: PipelineFailureReason::NativeReadCapacityExceeded,
                }
            );
        }
        for resource in ["read_deadline", "deadline", "operation_deadline"] {
            assert_eq!(
                native_storage_error(RocksError::Limit { resource }),
                ProjectError::IndexStageFailedWithReason {
                    stage: PipelineStage::Reduce,
                    reason: PipelineFailureReason::DeadlineExceeded,
                }
            );
        }
    }
    #[test]
    fn expired_native_request_keeps_deadline_classification()
    -> Result<(), Box<dyn std::error::Error>> {
        let request = StorageRequest::new(Duration::from_nanos(1))?;
        std::thread::sleep(Duration::from_millis(1));
        let expected = ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Reduce,
            reason: PipelineFailureReason::DeadlineExceeded,
        };
        assert_eq!(
            native_storage_error(request.check().err().ok_or("request unexpectedly active")?),
            expected
        );
        let error = codevetra_indexer::NativeRocksGraphError::Storage(
            request.check().err().ok_or("request unexpectedly active")?,
        );
        assert_eq!(
            classify_native_error(&RocksProjectError::Native(error)),
            expected
        );
        assert_eq!(
            classify_native_error(&RocksProjectError::Native(
                codevetra_indexer::NativeRocksGraphError::Storage(RocksError::Cancelled)
            )),
            ProjectError::RequestCancelled
        );
        Ok(())
    }
}

#[cfg(test)]
mod query_race_tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_digest_classifies_an_identical_republication_and_rejects_a_different_admission()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        std::fs::write(project.path().join("lib.rs"), "pub fn target() {}\n")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(project.path(), &control).await?;
        let runtime = ProjectRuntime::from_native(native.clone());
        std::fs::write(
            project.path().join(".codevetra/config.json"),
            r#"{"maxFileSize":128}"#,
        )?;
        let initial = native.index(RocksIndexOptions::default(), &control).await?;
        let opening = native.status_observing_owned(&control, true).await?;
        let forced = native
            .index(
                RocksIndexOptions {
                    force: true,
                    maximum_file_bytes: Some(1024),
                    ..RocksIndexOptions::default()
                },
                &control,
            )
            .await?;
        assert_ne!(
            initial.revision.generation_id,
            forced.revision.generation_id
        );
        let identical = runtime
            .database
            .project_snapshot_by_root(runtime.root_identity())
            .await?
            .ok_or("missing snapshot")?;
        assert!(snapshot_freshness(identical.current.as_ref(), &opening)?);
        native
            .index(
                RocksIndexOptions {
                    force: true,
                    additional_excludes: Some(vec!["held.rs".into()]),
                    ..RocksIndexOptions::default()
                },
                &control,
            )
            .await?;
        let changed = runtime
            .database
            .project_snapshot_by_root(runtime.root_identity())
            .await?
            .ok_or("missing snapshot")?;
        assert_eq!(
            snapshot_freshness(changed.current.as_ref(), &opening),
            Err(query_publication_changed())
        );
        native.shutdown().await?;
        Ok(())
    }
}

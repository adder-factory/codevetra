//! Native project service using the existing supervised extractor and `RocksDB` owner.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use codevetra_db::rocks::{
    AsyncProjectStore, GraphBase, GraphInfo, GraphPolicy, GraphPreparation, GraphPublicationError,
    GraphPublicationInput, GraphRetention, GraphRevision, GraphWriteReport, PruneReport,
    ReadBudget, RocksError, StorageRequest, StorageRuntime, StoreCreation, StorePolicy,
    StoredRevision, WorkerPolicy,
};
use codevetra_domain::{ContentDigest, GenerationDigestVersion, GenerationId, NormalizedPath};
use codevetra_extract::SourceRoot;
use codevetra_indexer::{
    NativeBuildProgress, NativeGenerationBuild, NativeParseCache, NativePipelineReport,
    NativeRocksGraphError, PipelineStage, build_native_rocks_graph_observed,
};
use serde::Serialize;
use tokio::sync::{Mutex, Semaphore};

use crate::{
    DEFAULT_MAX_GENERATION_BYTES, DEFAULT_MAX_SOURCE_BYTES, IndexProfile, NativeIndexMetrics,
    PipelineBounds, ProjectError, ProjectSourcePolicy, SourceRevision, SourceRevisionRequest,
    finish_source_manifest, monotonic_millis, pipeline_config, project_source_policy_with_excludes,
    run_source_worker, select_worker_count, source_revision_observing,
    source_scan::{ObservationCache, ObservedSources},
};

const CURRENT_GRAPH_READ_ROWS: usize = 8;
const CURRENT_GRAPH_READ_BYTES: usize = 1_048_576;
const CURRENT_GRAPH_READ_TIMEOUT: Duration = Duration::from_secs(30);

mod admission;
#[cfg(test)]
mod cache_tests;
mod checkout;
use admission::SourceAdmission;
mod failure_stage;
pub use failure_stage::IndexStopBound;
pub(crate) use failure_stage::classify as classify_attributed_failure;
mod incremental;
mod index;
mod index_slots;
pub use index_slots::host_index_slots;
pub use operations::with_index_host;
mod maintenance;
use maintenance::Maintenance;
mod operations;
mod query;
pub use query::{RocksQuery, RocksQueryResult};

/// Host admission shared with native index jobs. Keep it until the detector
/// operation has drained, including after cancellation.
#[must_use]
pub struct HostIndexSlot {
    _lock: std::fs::File,
}

/// Wait for the same per-user capacity as an index job.
/// # Errors
/// Returns an error on shutdown, cancellation, deadline or lock failure.
pub async fn acquire_host_index_slot(
    request: &StorageRequest,
    shutdown: &tokio::sync::watch::Receiver<bool>,
) -> Result<HostIndexSlot, RocksError> {
    let mut progress = NativeBuildProgress::default();
    if let Some(observer) = operations::observer() {
        progress.set_observer(observer);
    }
    let lock = index_slots::acquire(request, &progress, Some(shutdown)).await?;
    Ok(HostIndexSlot { _lock: lock })
}

/// Public failures preserve native errors without source, credentials, or paths.
#[derive(Debug, thiserror::Error)]
pub enum RocksProjectError {
    /// The primary error survived a separate failure to write its diagnostic record.
    #[error("{0}. The last failed generation could not be recorded.")]
    Unrecorded(Box<Self>),
    /// Shared source discovery or policy failure.
    #[error(transparent)]
    Source(#[from] ProjectError),
    /// Native storage admission or persistence failure.
    #[error(transparent)]
    Storage(#[from] RocksError),
    /// Native source-to-canonical build failure.
    #[error(transparent)]
    Native(#[from] NativeRocksGraphError),
    /// An index attempt stopped on a native bound while it was in `stage`.
    /// Classification names that stage, and the whole-request deadline when
    /// that was the bound, instead of a stage the attempt never reached.
    #[error("{error}")]
    IndexStage {
        /// The attempt's build-observer stage, or discovery before the native
        /// pipeline started.
        stage: PipelineStage,
        /// Which bound stopped the attempt.
        bound: IndexStopBound,
        /// The unchanged native failure.
        error: Box<Self>,
    },
    /// Publication and independent cleanup diagnostics.
    #[error(transparent)]
    Publication(#[from] GraphPublicationError),
    /// Source evidence cannot be represented as current.
    #[error("project source changed; run codevetra index and retry")]
    SourceChanged,
    /// This backend has no complete published graph.
    #[error("project has no RocksDB graph; run codevetra index")]
    NotIndexed,
    /// Invalid or unsupported query contract.
    #[error("RocksDB query arguments are invalid or unsupported")]
    InvalidQuery,
}

impl RocksProjectError {
    /// The stable, credential-safe project failure this native error reports,
    /// as recorded for a failed index attempt.
    #[must_use]
    pub fn project_error(&self) -> ProjectError {
        crate::runtime::classify_native_error(self)
    }
}

/// Explicit native index policy. Source exclusions remain in shared project config.
#[derive(Clone, Debug, Default)]
pub struct RocksIndexOptions {
    /// Maximum native workers, bounded to 1 through 16.
    pub workers: Option<u16>,
    /// Replace a complete generation even when its exact source is unchanged.
    pub force: bool,
    /// Replace run-scoped exclusions; `None` inherits the published policy.
    pub additional_excludes: Option<Vec<String>>,
    /// Source-file ceiling, also bounded by project configuration.
    pub maximum_file_bytes: Option<usize>,
    /// One-shot progress shared with an attached job host.
    pub progress: Option<NativeBuildProgress>,
}

impl RocksIndexOptions {
    fn source_admission(
        &self,
        inherited: Option<&StoredRevision>,
    ) -> Result<SourceAdmission, RocksProjectError> {
        if self
            .workers
            .is_some_and(|workers| !(1..=16).contains(&workers))
        {
            return Err(RocksProjectError::InvalidQuery);
        }
        let excludes = self
            .additional_excludes
            .clone()
            .unwrap_or_else(|| inherited.map_or_default(|revision| revision.run_excludes.clone()));
        let ceiling = if self.additional_excludes.is_some() {
            self.maximum_file_bytes
        } else {
            self.maximum_file_bytes
                .or_else(|| inherited.and_then(|revision| revision.maximum_file_bytes))
        };
        Ok(SourceAdmission { excludes, ceiling })
    }
}

/// Reduce the manifest on the source worker before status awaits further storage reads.
struct StatusSource {
    digest: ContentDigest,
    admitted_paths: [u8; 32],
}

fn status_source(source: SourceRevision) -> StatusSource {
    let mut paths = blake3::Hasher::new_derive_key("codevetra.watch.admitted-paths.v1");
    for (path, _) in &source.admitted_manifest {
        // Normalized paths exclude NUL, so each path is framed independently of its contents.
        paths.update(path.as_str().as_bytes()).update(&[0]);
    }
    StatusSource {
        digest: source.digest,
        admitted_paths: *paths.finalize().as_bytes(),
    }
}

/// Exact current revision and its complete live-source comparison.
#[derive(Clone, Debug, Serialize)]
pub struct RocksStatus {
    #[serde(skip)]
    pub(crate) observed_admission: crate::source_scan::ObservationPolicy,
    #[serde(skip)]
    pub(crate) admitted_paths: [u8; 32],
    /// Active native runtime.
    pub storage: &'static str,
    /// Native engine version.
    pub engine_version: &'static str,
    /// Complete current revision, if initialized.
    pub current: Option<StoredRevision>,
    /// Canonical graph counts, without hidden source/config values.
    pub counts: Option<GraphInfo>,
    /// Current complete source and source-policy identity.
    pub live_source_revision: ContentDigest,
    /// Current source and extraction contract both match the current revision.
    pub fresh: bool,
    /// Coverage read with this generation's graph counts.
    #[serde(flatten)]
    pub completeness: crate::IndexCompleteness,
}

impl RocksStatus {
    /// Take the retry inputs from this scan without rereading the project.
    #[must_use]
    pub fn into_watch_inputs(self) -> crate::ProjectWatchInputs {
        crate::ProjectWatchInputs {
            settings: self.observed_admission.into_settings(),
            admitted_paths: self.admitted_paths,
        }
    }
}

/// Native index outcome, preserving maintenance and post-publication freshness.
#[derive(Clone, Debug, Serialize)]
pub struct RocksIndexReport {
    /// Complete extraction metrics; absent when no build was necessary.
    pub native: Option<NativeIndexMetrics>,
    /// Selected extraction parallelism; zero when no extraction ran.
    pub workers: u16,
    /// Exact parsing-policy identity used by reusable file extraction.
    pub parse_cache_contract_digest: ContentDigest,
    /// Actual monotonic preparation, stage and total wall times.
    pub profile: IndexProfile,
    /// Exact extraction reuse from this build; absent for an unchanged generation.
    pub parse_cache: Option<codevetra_indexer::NativeParseCacheReport>,
    /// Independent extraction-cache cleanup outcome.
    pub parse_cache_retention: Option<codevetra_db::NativeParseCacheRetentionReport>,
    /// Redacted extraction-cache maintenance error, independent of graph publication.
    pub parse_cache_retention_error: Option<String>,
    /// Committed obsolete auxiliary-snapshot cleanup progress.
    pub auxiliary_retention: Option<codevetra_db::NativeAuxiliaryPruneReport>,
    /// Redacted auxiliary maintenance error, independent of graph publication.
    pub auxiliary_retention_error: Option<String>,
    /// Whether the existing exact generation was reused.
    pub unchanged: bool,
    /// File-local replacements that reused proven unchanged resolution inputs.
    /// Zero means either a complete build or an unchanged reconciliation.
    pub incremental_files: u16,
    /// Complete committed revision.
    pub revision: StoredRevision,
    /// Canonical row counts.
    pub counts: GraphInfo,
    /// Record-level comparison and durable write totals.
    pub writes: GraphWriteReport,
    /// Source was revalidated after publication.
    pub fresh: bool,
    /// The bounded retention traversal reached its end, independently of publication.
    pub retention_completed: Option<bool>,
    /// Committed progress from the bounded maintenance batch.
    pub retention_progress: Option<PruneReport>,
    /// Optional redacted maintenance diagnostic.
    pub retention_error: Option<String>,
    /// Source verification may fail after a successful durable publication.
    pub source_verification_error: Option<String>,
    #[serde(skip)]
    pub(crate) verification_cause: Option<ProjectError>,
}

impl RocksIndexReport {
    /// Distinguish drift observed by a complete read from an unreadable checkout.
    #[must_use]
    pub fn verification_failure(&self) -> Option<crate::IndexFailure> {
        (!self.fresh).then(|| crate::IndexFailure::source_drift(self.verification_cause.clone()))
    }
}

/// Independent native maintenance outcomes; a partial success remains explicit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RocksMaintenanceReport {
    /// Committed graph-retention progress.
    pub graph: Option<PruneReport>,
    /// Safe diagnostic when graph retention did not complete.
    pub graph_error: Option<String>,
    /// Committed parse-cache retention outcome.
    pub parse_cache: Option<codevetra_db::NativeParseCacheRetentionReport>,
    /// Safe diagnostic when parse-cache retention failed.
    pub parse_cache_error: Option<String>,
    /// Committed auxiliary cleanup progress.
    pub auxiliary: Option<codevetra_db::NativeAuxiliaryPruneReport>,
    /// Safe diagnostic when auxiliary cleanup failed.
    pub auxiliary_error: Option<String>,
}

impl RocksMaintenanceReport {
    /// Whether maintenance should back off after an actual failure.
    #[must_use]
    pub const fn maintenance_failed(&self) -> bool {
        self.graph_error.is_some()
            || self.parse_cache_error.is_some()
            || self.auxiliary_error.is_some()
            || match self.auxiliary.as_ref() {
                Some(report) => report.maintenance_failed(),
                None => false,
            }
    }
}

struct PreparedGraph {
    input: GraphPublicationInput,
    native: Option<NativePipelineReport>,
    workers: u16,
    incremental_files: u16,
}

struct GraphBuild<'a> {
    source: SourceRevision,
    policy: ProjectSourcePolicy,
    options: &'a RocksIndexOptions,
    base: GraphBase,
    request: &'a StorageRequest,
    progress: &'a NativeBuildProgress,
    admission: &'a SourceAdmission,
    publication_policy: GraphPolicy,
}

fn graph_publication_policy() -> GraphPolicy {
    GraphPolicy {
        maximum_input_bytes: 352 * 1_048_576,
        ..GraphPolicy::default()
    }
}

#[cfg(test)]
struct SourceScanPause {
    entered: tokio::sync::Notify,
    gate: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    finished: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl SourceScanPause {
    fn wait(&self) -> Result<(), ProjectError> {
        self.entered.notify_one();
        let released = self
            .gate
            .0
            .lock()
            .map_err(|_| ProjectError::SourceScanFailed)?;
        let (released, _) = self
            .gate
            .1
            // Hold longer than the longest request a pause test lets expire.
            .wait_timeout_while(released, Duration::from_mins(1), |released| !*released)
            .map_err(|_| ProjectError::SourceScanFailed)?;
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
        if *released {
            Ok(())
        } else {
            Err(ProjectError::SourceScanFailed)
        }
    }
}

/// One published graph and the opt-in detector policy read for this build.
#[derive(Clone)]
pub struct BiomarkerPublication {
    /// Generation to which the refresh must remain bound.
    pub generation: GenerationId,
    /// Absent when automatic computation is disabled.
    pub policy: Option<codevetra_config::BiomarkerRefreshPolicy>,
}

/// Project lifetime owns one bounded storage runtime; adapters explicitly drain it.
pub struct RocksProjectRuntime {
    root: PathBuf,
    identity: ContentDigest,
    storage: StorageRuntime,
    store: AsyncProjectStore,
    database: codevetra_db::NativeDatabase,
    scans: Arc<Semaphore>,
    publications: tokio::sync::watch::Sender<Option<BiomarkerPublication>>,
    #[cfg(test)]
    source_pause: std::sync::Mutex<Option<Arc<SourceScanPause>>>,
    indexing: Mutex<Option<incremental::WarmGraph>>,
    operations: std::sync::Mutex<operations::OperationRegistry>,
    /// Latest settled source observations of a query freshness scan.
    pub(super) observations: Arc<ObservationCache>,
}

impl RocksProjectRuntime {
    pub(super) const fn identity(&self) -> &ContentDigest {
        &self.identity
    }

    /// Subscribe to subsequent publications, coalescing bursts to the latest graph.
    #[must_use]
    pub fn biomarker_publications(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<BiomarkerPublication>> {
        self.publications.subscribe()
    }

    /// Typed services sharing this project's existing native storage owner.
    #[must_use]
    pub const fn database(&self) -> &codevetra_db::NativeDatabase {
        &self.database
    }
    /// Canonical root for the owning host's source watcher and local transport.
    /// This path must not be included in public evidence or diagnostics.
    #[must_use]
    pub fn project_root_for_host_operations(&self) -> &Path {
        &self.root
    }

    /// Open the project's native database under its exclusive primary lock.
    ///
    /// # Errors
    /// Rejects unsafe ownership, native primary lock contention, or invalid policy.
    pub async fn open(
        root: impl AsRef<Path>,
        request: &StorageRequest,
    ) -> Result<Arc<Self>, RocksProjectError> {
        Self::open_with_creation(root, StoreCreation::IfMissing, request).await
    }

    /// Open this project's native database, creating it only when `creation` allows that.
    ///
    /// # Errors
    /// Reports missing storage that must not be created, and every error of [`Self::open`].
    pub async fn open_with_creation(
        root: impl AsRef<Path>,
        creation: StoreCreation,
        request: &StorageRequest,
    ) -> Result<Arc<Self>, RocksProjectError> {
        request.check()?;
        let root = root.as_ref().to_path_buf();
        let (root, identity) = run_source_worker(move || {
            let root =
                std::fs::canonicalize(root).map_err(|_| ProjectError::ProjectRootUnavailable)?;
            if !root.is_dir() {
                return Err(ProjectError::ProjectRootUnavailable);
            }
            let identity = crate::relocation::resolved_identity(&root)?;
            Ok((root, identity))
        })
        .await?;
        Self::open_with_identity(root, identity, creation, request).await
    }

    pub(crate) async fn open_with_identity(
        root: PathBuf,
        identity: ContentDigest,
        creation: StoreCreation,
        request: &StorageRequest,
    ) -> Result<Arc<Self>, RocksProjectError> {
        // The CLI owns at most one complete build. Its measured canonical input
        // plus 32 MiB workspace and bounded native buffers fit the kernel's
        // existing 512 MiB hard reservation ceiling.
        let storage = StorageRuntime::new(WorkerPolicy {
            pending_bytes: 512 * 1_048_576,
            ..WorkerPolicy::default()
        })?;
        let store = AsyncProjectStore::open(
            &storage,
            codevetra_db::rocks::ProjectOpening::new(
                root.clone(),
                identity.clone(),
                StorePolicy::default(),
            )
            .with_creation(creation),
            request,
        )
        .await?;
        let database = codevetra_db::NativeDatabase::new(store.clone(), &identity);
        Ok(Arc::new(Self {
            root,
            identity,
            storage,
            store,
            database,
            scans: Arc::new(Semaphore::new(1)),
            publications: tokio::sync::watch::Sender::new(None),
            #[cfg(test)]
            source_pause: std::sync::Mutex::new(None),
            indexing: Mutex::new(None),
            operations: std::sync::Mutex::new(operations::OperationRegistry::default()),
            observations: Arc::default(),
        }))
    }

    /// Drain owned storage workers, preserving actual native commit results.
    ///
    /// # Errors
    /// Returns a bounded shutdown failure; the owner must be retained and retried.
    pub async fn shutdown(&self) -> Result<(), RocksProjectError> {
        let drained = self
            .drain_operations(&StorageRequest::new(Duration::from_secs(60))?)
            .await?;
        let storage = self
            .storage
            .shutdown(&StorageRequest::new(Duration::from_secs(60))?)
            .await;
        match drained {
            operations::OperationDrain::Clean => storage.map_err(Into::into),
            // A completed task failure must not prevent closing storage. An
            // incomplete drain above still returns before closing the pool.
            operations::OperationDrain::Failed => Err(operations::operation_error()),
        }
    }

    #[cfg(test)]
    async fn scan(
        &self,
        request: &StorageRequest,
        retain_overlay: bool,
    ) -> Result<(SourceRevision, ProjectSourcePolicy), RocksProjectError> {
        let current = self.current(request).await?;
        let admission = SourceAdmission::inherited(current.map(|(revision, _)| revision));
        self.scan_with_admission(request, retain_overlay, admission)
            .await
    }

    async fn scan_with_admission(
        &self,
        request: &StorageRequest,
        retain_overlay: bool,
        admission: SourceAdmission,
    ) -> Result<(SourceRevision, ProjectSourcePolicy), RocksProjectError> {
        self.scan_observing(
            request,
            retain_overlay,
            admission,
            false,
            None,
            std::convert::identity,
        )
        .await
    }

    async fn scan_observing<T: Send + 'static>(
        &self,
        request: &StorageRequest,
        retain_overlay: bool,
        admission: SourceAdmission,
        reuse: bool,
        scope: Option<Arc<crate::source_scan::QuerySourceScope>>,
        finish: fn(SourceRevision) -> T,
    ) -> Result<(T, ProjectSourcePolicy), RocksProjectError> {
        request.check()?;
        let permit = tokio::select! {
            permit = self.scans.clone().acquire_owned() => permit.map_err(|_| RocksError::Closed)?,
            error = request.stopped() => return Err(error.into()),
        };
        let root = self.root.clone();
        let control = request.clone();
        #[cfg(test)]
        let pause = self
            .source_pause
            .lock()
            .map_err(|_| ProjectError::SourceScanFailed)?
            .clone();
        let cache = reuse.then(|| self.observations.clone());
        let diagnostics = operations::observer();
        run_source_worker(move || {
            let _permit = permit;
            #[cfg(test)]
            if let Some(pause) = pause {
                pause.wait()?;
            }
            let policy = admission.policy(&root)?;
            let observation_policy = cache.as_ref().map(|cache| {
                let observation_policy = policy.observation_policy();
                (
                    ObservedSources::matching(cache.latest(), &observation_policy),
                    observation_policy,
                )
            });
            let (source, observed) =
                crate::source_scan::observed_scan(diagnostics.as_deref(), || {
                    if control.check().is_err() {
                        return Err(ProjectError::RequestCancelled);
                    }
                    // A restarted attempt discards every observation of the incomplete one.
                    let observations = observation_policy.as_ref().map(|(previous, policy)| {
                        (previous.as_deref(), ObservedSources::new(policy.clone()))
                    });
                    source_revision_observing(
                        SourceRevisionRequest {
                            scope: scope.as_deref(),
                            root: &root,
                            capture_paths: &BTreeSet::new(),
                            retain_scip_overlay: retain_overlay,
                            max_source_bytes: policy
                                .maximum_file_bytes
                                .unwrap_or(DEFAULT_MAX_SOURCE_BYTES),
                            discovery_policy: policy.discovery.clone(),
                            index_policy: policy.index,
                        },
                        observations,
                        || control.check().is_err(),
                    )
                })?;
            if let (Some(cache), Some(observed)) = (cache, observed) {
                cache.replace(observed);
            }
            Ok((finish(source), policy))
        })
        .await
        .map_err(Into::into)
    }

    async fn current(
        &self,
        request: &StorageRequest,
    ) -> Result<Option<(StoredRevision, GraphInfo)>, RocksProjectError> {
        let result = self
            .store
            .with_request(request)
            .read(
                None,
                ReadBudget::new(
                    CURRENT_GRAPH_READ_ROWS,
                    CURRENT_GRAPH_READ_BYTES,
                    CURRENT_GRAPH_READ_TIMEOUT,
                )?,
                |snapshot, budget| {
                    Ok((
                        snapshot.revision().clone(),
                        snapshot.graph(budget)?.info().clone(),
                    ))
                },
            )
            .await;
        match result {
            Ok(value) => Ok(Some(value)),
            Err(RocksError::GenerationUnavailable) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Compare a complete live source manifest with the current native graph.
    ///
    /// # Errors
    /// Returns source, ownership, policy, or native read errors.
    async fn status_inner(
        &self,
        request: &StorageRequest,
    ) -> Result<RocksStatus, RocksProjectError> {
        self.status_observing(request, false, None).await
    }

    /// Compare live source with the current graph; with `reuse`, unchanged
    /// file stamps reuse their earlier content hashes.
    async fn status_observing(
        &self,
        request: &StorageRequest,
        reuse: bool,
        scope: Option<Arc<crate::source_scan::QuerySourceScope>>,
    ) -> Result<RocksStatus, RocksProjectError> {
        let admission =
            SourceAdmission::inherited(self.current(request).await?.map(|(revision, _)| revision));
        let (source, policy) = self
            .scan_observing(request, false, admission, reuse, scope, status_source)
            .await?;
        let observed_admission = crate::source_scan::ObservationPolicy::new(
            policy.origin.0,
            policy.origin.1,
            policy
                .maximum_file_bytes
                .unwrap_or(DEFAULT_MAX_SOURCE_BYTES),
        );
        let current = self.current(request).await?;
        if current.as_ref().is_some_and(|(revision, _)| {
            !observed_admission
                .admits_publication(&revision.run_excludes, revision.maximum_file_bytes)
        }) {
            return Err(RocksError::GenerationChanged.into());
        }
        let fresh = current.as_ref().is_some_and(|(revision, _)| {
            revision.source_revision == source.digest
                && revision.digest_version == Some(GenerationDigestVersion::CURRENT)
        });
        let completeness = if let Some((revision, info)) = &current {
            let parses = match info.parse_counts {
                Some(counts) => counts,
                None => {
                    self.store
                        .with_request(request)
                        .read(
                            Some(revision.generation_id.clone()),
                            query::graph_read_budget()?,
                            |snapshot, budget| snapshot.graph(budget)?.file_parse_counts(budget),
                        )
                        .await?
                }
            };
            crate::IndexCompleteness::published(&info.skipped_items, parses)
        } else {
            crate::IndexCompleteness::default()
        };
        Ok(RocksStatus {
            observed_admission,
            admitted_paths: source.admitted_paths,
            completeness,
            storage: "rocksdb",
            engine_version: codevetra_db::rocks::ENGINE_VERSION,
            current: current.as_ref().map(|(revision, _)| revision.clone()),
            counts: current.map(|(_, counts)| counts),
            live_source_revision: source.digest,
            fresh,
        })
    }

    /// Build native facts, fence their exact source, publish, and recheck freshness.
    ///
    /// # Errors
    /// Leaves the prior complete graph visible on build, source, or staging failure.
    async fn index_inner(
        &self,
        mut options: RocksIndexOptions,
        request: &StorageRequest,
        shutdown: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<RocksIndexReport, RocksProjectError> {
        let mut warm = self
            .indexing
            .try_lock()
            .map_err(|_| RocksError::WriterBusy)?;
        // The attempt always reports through one observer, so a failure can
        // name the stage it actually interrupted.
        let progress = options
            .progress
            .get_or_insert_with(NativeBuildProgress::default)
            .clone();
        let slot = index_slots::acquire(request, &progress, shutdown)
            .await
            .map_err(|error| failure_stage::attribute(error.into(), None, request))?;
        progress
            .observe(codevetra_indexer::NativeIndexPhase::Preparation)
            .await;
        let result =
            Box::pin(index::IndexRun::new(self, request).execute(options, &mut warm)).await;
        drop(slot);
        progress
            .observe(codevetra_indexer::NativeIndexPhase::Finished)
            .await;
        if let Err(primary) = result {
            let primary =
                failure_stage::attribute(primary, progress.status().await.stage(), request);
            let error = crate::runtime::classify_native_error(&primary);
            if !matches!(
                error,
                ProjectError::RequestCancelled | ProjectError::IndexLeaseBusy
            ) && let Some(code) = crate::index_stage_failure_code(&error)
            {
                let stage = match &error {
                    ProjectError::IndexCapacity(detail) => detail.stage.as_str(),
                    ProjectError::IndexStageFileFailed { stage, .. }
                    | ProjectError::IndexStageFailed { stage }
                    | ProjectError::IndexStageFailedWithReason { stage, .. } => stage.as_str(),
                    ProjectError::IgnoreMarkerTooLarge(_)
                    | ProjectError::SourceScanFailed
                    | ProjectError::SourceDiscoveryFailed(_) => "discover",
                    ProjectError::SourceReadFailed { .. } => "read",
                    ProjectError::SourceChangedDuringIndex => "verify_source",
                    ProjectError::IndexPublicationFailed => "publish",
                    _ => "index",
                };
                if self
                    .database
                    .record_index_failure_with_capacity(
                        stage,
                        code,
                        error.index_failure_path(),
                        error.generation_capacity().cloned(),
                    )
                    .await
                    .is_err()
                {
                    return Err(RocksProjectError::Unrecorded(Box::new(primary)));
                }
            }
            return Err(primary);
        }
        result
    }

    async fn verify_publication(
        &self,
        generation: &GenerationId,
        request: &StorageRequest,
    ) -> (bool, Option<ProjectError>) {
        match self.status_inner(request).await {
            Ok(status) => (
                status.fresh
                    && status
                        .current
                        .as_ref()
                        .is_some_and(|revision| &revision.generation_id == generation),
                None,
            ),
            Err(error) => (false, Some(error.status_error())),
        }
    }

    async fn prepare_graph(
        &self,
        warm: &mut Option<incremental::WarmGraph>,
        build: GraphBuild<'_>,
    ) -> Result<PreparedGraph, RocksProjectError> {
        if let Some((input, files)) = self.try_local_graph(warm, &build).await? {
            self.verify_graph_source(&input, &build.source, build.request)
                .await?;
            return Ok(PreparedGraph {
                input,
                native: None,
                workers: 1,
                incremental_files: files,
            });
        }
        // Release the old canonical payload before full extraction so the
        // existing whole-generation working-set ceiling still applies.
        *warm = None;
        let (input, native, workers) = self.build_graph(build).await?;
        Ok(PreparedGraph {
            input,
            native: Some(native),
            workers,
            incremental_files: 0,
        })
    }

    async fn build_graph(
        &self,
        input: GraphBuild<'_>,
    ) -> Result<(GraphPublicationInput, NativePipelineReport, u16), RocksProjectError> {
        let GraphBuild {
            mut source,
            policy,
            options,
            base,
            request,
            progress,
            admission,
            publication_policy,
        } = input;
        let workers = select_worker_count(
            source.files,
            source.source_bytes,
            options.workers.unwrap_or(16),
        );
        let pipeline = pipeline_config(
            PipelineBounds {
                workers,
                max_source_bytes: policy
                    .maximum_file_bytes
                    .unwrap_or(DEFAULT_MAX_SOURCE_BYTES),
                max_generation_bytes: policy
                    .maximum_generation_bytes
                    .unwrap_or(DEFAULT_MAX_GENERATION_BYTES),
            },
            policy.index,
        )?;
        let root = self.root.clone();
        let source_root = run_source_worker(move || {
            SourceRoot::open_with_policy(&root, policy.discovery)
                .map_err(|_| ProjectError::ProjectRootUnavailable)
        })
        .await?;
        let cache = NativeParseCache::from_native(self.database.clone()).with_reads(!options.force);
        let mut build = NativeGenerationBuild::new(source_root, pipeline).with_parse_cache(cache);
        if let Some(observed) = source.native_manifest.take() {
            build = build.with_observed_source(observed);
        }
        if let Some(overlay) = source.scip_overlay.take() {
            build = build.with_scip_overlay(overlay);
        }
        let generation_id = new_generation_id();
        let identity = GraphRevision {
            generation_id,
            source_revision: source.digest.clone(),
            base,
        };
        let (input, report) = build_native_rocks_graph_observed(
            build,
            GraphPreparation::new(identity, publication_policy, request),
            progress,
        )
        .await?;
        let input = admission.attach(input)?;
        self.verify_graph_source(&input, &source, request).await?;
        Ok((input, report, workers))
    }

    async fn verify_graph_source(
        &self,
        input: &GraphPublicationInput,
        source: &SourceRevision,
        request: &StorageRequest,
    ) -> Result<(), RocksProjectError> {
        // Check the bytes actually parsed, not only pre/post filesystem scans.
        // Sorting the bounded borrowed file set also prevents an ABA edit from
        // publishing facts under an unrelated source revision.
        if input.skipped_items().unindexable_files() > 0
            && input.skipped_items().observed_source_manifest()
                != Some(&source.admitted_source_digest)
        {
            return Err(RocksProjectError::SourceChanged);
        }
        let manifest = tokio::task::block_in_place(|| {
            let mut entries = input
                .files()
                .iter()
                .map(|file| {
                    Ok((
                        NormalizedPath::parse(&file.normalized_path)
                            .map_err(|_| ProjectError::SourceScanFailed)?,
                        file.content_hash.clone(),
                    ))
                })
                .collect::<Result<Vec<_>, ProjectError>>()?;
            // A path rejected before parsing contributes no graph rows. Its exact
            // admission-time hash still participates in the full source fence.
            let skipped = input.skipped_items().unindexable_files();
            if skipped > 0 {
                let before = entries.len();
                entries.extend(
                    source
                        .admitted_manifest
                        .iter()
                        .filter(|(path, _)| {
                            codevetra_db::CanonicalField::NormalizedPath.rejects(path.as_str())
                        })
                        .cloned(),
                );
                if u64::try_from(entries.len() - before).ok() != Some(skipped) {
                    return Err(ProjectError::SourceChangedDuringIndex);
                }
            }
            entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
            finish_source_manifest(&entries)
        })?;
        if manifest != source.admitted_source_digest {
            return Err(RocksProjectError::SourceChanged);
        }
        if self
            .scan_with_admission(request, false, SourceAdmission::attached(input))
            .await?
            .0
            .digest
            != source.digest
        {
            return Err(RocksProjectError::SourceChanged);
        }
        Ok(())
    }
}

fn retention_outcome(retention: &GraphRetention) -> (Option<PruneReport>, Option<String>) {
    match retention {
        GraphRetention::Completed(report) => (Some(*report), None),
        GraphRetention::Deferred(error) => (None, Some(error.to_string())),
    }
}

fn new_generation_id() -> GenerationId {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut hash = blake3::Hasher::new();
    hash.update(b"cartograph:rocks-cli-generation:v1");
    hash.update(&std::process::id().to_be_bytes());
    hash.update(
        &NEXT
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_be_bytes(),
    );
    hash.update(
        &std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .to_be_bytes(),
    );
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    GenerationId::from_uuid_v8(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codevetra_db::rocks::{Collection, RecordChange, RecordKey};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn published_parse_outcomes_explain_index_completeness()
    -> Result<(), Box<dyn std::error::Error>> {
        use codevetra_db::{FileInput, GenerationFacts, GenerationValidationLimits};
        use codevetra_domain::{FileId, FileParseStatus};

        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), b"")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &control).await?;
        let runtime = crate::ProjectRuntime::from_native(native.clone());
        let initial = runtime.status().await?;
        assert!(!initial.completeness.complete);
        let mut base = GraphBase::Empty;
        for (parse_status, complete, failed, skipped) in [
            (FileParseStatus::Failed, false, 1, 0),
            (FileParseStatus::Skipped, false, 0, 1),
            (FileParseStatus::Partial, true, 0, 0),
            (FileParseStatus::Parsed, true, 0, 0),
        ] {
            let facts = GenerationFacts {
                files: vec![FileInput {
                    file_id: FileId::from_uuid_v8([1; 16]),
                    normalized_path: "lib.rs".into(),
                    language: "rust".into(),
                    content_hash: ContentDigest::from_bytes(*blake3::hash(b"").as_bytes()),
                    byte_size: 0,
                    parse_status,
                }],
                ..GenerationFacts::default()
            };
            let (facts, _) = codevetra_db::validate_generation_facts(
                facts,
                GenerationValidationLimits::new(1_048_576, 4 * 1_048_576)?,
                || false,
            )?;
            let generation_id = new_generation_id();
            let revision = GraphRevision {
                generation_id: generation_id.clone(),
                source_revision: initial.live_source_revision.clone(),
                base,
            };
            let input = GraphPreparation::new(revision, GraphPolicy::default(), &control)
                .resident(facts)?;
            native
                .store
                .with_request(&control)
                .publish_graph(input)
                .await?;
            base = GraphBase::Current(generation_id);

            let status = runtime.status().await?;
            assert!(status.fresh);
            assert_eq!(
                native.status(&control).await?.completeness,
                status.completeness
            );
            let project = serde_json::to_value(status)?;
            assert_eq!(project["complete"], complete, "{parse_status:?}");
            assert_eq!(project["failed_parse_count"], failed);
            assert_eq!(project["skipped_parse_count"], skipped);
            assert_eq!(project["unindexable_file_count"], 0);
            assert_eq!(project["skipped_item_count"], 0);
        }
        native.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_publication_probe_preserves_the_failed_read_under_the_drift_policy()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("engine.rs");
        std::fs::write(&file, "pub fn entry() {}")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &request).await?;
        let indexed = native.index(RocksIndexOptions::default(), &request).await?;
        assert_eq!(indexed.verification_failure(), None);
        std::fs::write(file, [0xff])?;
        let (fresh, cause) = native
            .verify_publication(&indexed.revision.generation_id, &request)
            .await;
        native.shutdown().await?;
        assert!(!fresh);
        let failure = crate::IndexFailure::source_drift(cause);
        assert_eq!(failure.error(), &ProjectError::SourceChangedDuringIndex);
        assert_eq!(
            failure.verification_error(),
            Some(&ProjectError::SourceReadFailed {
                path: NormalizedPath::parse("engine.rs")?,
                cause: crate::SourceReadError::InvalidSnapshot,
            })
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_preserves_failure_with_a_sequence_ahead_of_the_pointer()
    -> Result<(), Box<dyn std::error::Error>> {
        use codevetra_db::rocks::{StateAccess, StateNamespace};

        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "pub fn current() {}\n")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &request).await?;
        let indexed = native.index(RocksIndexOptions::default(), &request).await?;
        let record = serde_json::to_vec(&serde_json::json!({
            "time":"2026-01-02T00:00:00Z", "stage":"parse", "code":"parse_failed",
            "location":{"path":"lib.rs"}, "published_sequence":indexed.revision.sequence + 1
        }))?;
        native
            .store
            .with_request(&request)
            .state(
                StateAccess::write(None, 4096, 1),
                ReadBudget::new(8, 4096, Duration::from_secs(5))?,
                move |transaction, _| {
                    transaction.put(StateNamespace::Metadata, b"last_failed_generation", record)
                },
            )
            .await?;
        let status = crate::ProjectRuntime::from_native(native.clone())
            .status()
            .await?;
        assert!(status.fresh);
        let snapshot = status.snapshot.ok_or("missing snapshot")?;
        assert_eq!(
            snapshot.current.ok_or("missing generation")?.generation_id,
            indexed.revision.generation_id
        );
        let failure = snapshot.last_failed_generation.ok_or("missing failure")?;
        assert_eq!(failure.code, "parse_failed");
        assert_eq!(failure.superseded, None);
        assert!(serde_json::to_value(failure)?.get("superseded").is_none());
        native.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_writer_and_failed_revision_cleanup_preserve_index_failure_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "pub fn example() {}\n")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let runtime = RocksProjectRuntime::open(root.path(), &control).await?;
        let identity = codevetra_domain::project_root_identity(runtime.identity());
        let snapshot = || runtime.database.project_snapshot_by_root(&identity);
        let writer = runtime
            .store
            .with_request(&control)
            .begin_revision(
                new_generation_id(),
                ContentDigest::from_bytes([1; 32]),
                Duration::from_secs(30),
            )
            .await?;
        let busy = runtime
            .index(RocksIndexOptions::default(), &control)
            .await
            .err()
            .ok_or("index bypassed the held writer lease")?;
        assert_eq!(
            crate::runtime::classify_native_error(&busy),
            ProjectError::IndexLeaseBusy
        );
        assert!(
            snapshot()
                .await?
                .ok_or("missing project")?
                .last_failed_generation
                .is_none()
        );

        let path = codevetra_domain::NormalizedPath::parse("lib.rs")?;
        runtime
            .database
            .record_index_failure(
                "parse",
                "parse_extraction_output_limit_exceeded",
                Some(path.clone()),
            )
            .await?;
        let recorded = snapshot()
            .await?
            .and_then(|s| s.last_failed_generation)
            .ok_or("missing failure before first publication")?;
        assert_eq!(
            recorded.location.as_ref().map(|location| &location.path),
            Some(&path)
        );
        assert_eq!(recorded.superseded, Some(false));
        runtime.store.with_request(&control).fail(&writer).await?;
        assert_eq!(
            snapshot().await?.and_then(|s| s.last_failed_generation),
            Some(recorded)
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unchanged_indexes_resume_partial_retention_without_publishing()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "pub fn original() {}\n")?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let runtime = RocksProjectRuntime::open(root.path(), &control).await?;
        let indexed = runtime
            .index(RocksIndexOptions::default(), &control)
            .await?;
        assert!(indexed.fresh);
        // Simulate an interrupted staging attempt larger than the automatic
        // 10,000-version batch, while preserving the complete current graph.
        let writer = runtime
            .store
            .with_request(&control)
            .begin_revision(
                new_generation_id(),
                indexed.revision.source_revision.clone(),
                Duration::from_secs(30),
            )
            .await?;
        for batch in 0_u32..12 {
            let changes = (batch * 1_000..(batch + 1) * 1_000)
                .map(|index| {
                    Ok(RecordChange::put(
                        Collection::Graph,
                        RecordKey::new(index.to_be_bytes().to_vec())?,
                        vec![1],
                    ))
                })
                .collect::<Result<Vec<_>, RocksError>>()?;
            runtime
                .store
                .with_request(&control)
                .stage(&writer, changes)
                .await?;
        }
        runtime.store.with_request(&control).fail(&writer).await?;
        let first = runtime
            .index(RocksIndexOptions::default(), &control)
            .await?;
        assert!(first.unchanged && first.fresh);
        assert_eq!(first.revision, indexed.revision);
        assert_eq!(first.retention_completed, Some(false));
        let progress = first
            .retention_progress
            .ok_or("missing retention progress")?;
        assert_eq!(progress.versions_removed, 10_000);
        assert!(!progress.complete);
        let second = runtime
            .index(RocksIndexOptions::default(), &control)
            .await?;
        assert!(second.unchanged && second.fresh);
        assert_eq!(second.revision, indexed.revision);
        assert_eq!(second.retention_completed, Some(true));
        assert_eq!(
            second
                .retention_progress
                .ok_or("missing retention progress")?
                .versions_removed,
            2_000
        );
        runtime.shutdown().await?;
        Ok(())
    }
}

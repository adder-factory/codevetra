use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use codevetra_agent::{IndexFailure, ProjectError, ProjectWatchFilter};
#[cfg(test)]
use codevetra_agent::{IndexOptions, ProjectRuntime};
#[cfg(test)]
use codevetra_agent::{PipelineFailureReason, PipelineStage};
use codevetra_domain::ContentDigest;
use notify::{Config, Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use thiserror::Error;
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

use crate::error_codes::{
    GENERATION_CAPACITY_LIMIT, GENERATION_CAPACITY_NEXT_ACTION, GENERATION_CAPACITY_SCOPE,
    INDEX_CLEANUP_FAILED_CODE, is_generation_capacity_failure, project_index_failure_code,
};

mod biomarkers;
mod embedding;
mod failure;
mod runtime;
use embedding::AutoSyncEmbeddingStatus;
use runtime::SyncProject;
#[cfg(test)]
mod capacity_tests;
#[cfg(test)]
mod embedding_tests;
#[cfg(test)]
mod rocks_tests;

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(150);
const MAXIMUM_EVENT_COALESCING_LATENCY: Duration = Duration::from_secs(2);
const MINIMUM_DEBOUNCE_MILLIS: u64 = 50;
const MAXIMUM_DEBOUNCE_MILLIS: u64 = 60_000;
const RECONCILIATION_INTERVAL: Duration = Duration::from_secs(30);
const STARTUP_RECONCILIATION_DELAY: Duration = Duration::from_secs(2);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const WATCH_CHANNEL_CAPACITY: usize = 1;
const CONFIG_RELATIVE_PATH: &str = ".codevetra/config.json";
const SCIP_OVERLAY_RELATIVE_PATH: &str = ".codevetra/scip/overlay.scip";
const WATCH_DEBOUNCE_ENV: &str = "CODEVETRA_WATCH_DEBOUNCE_MS";
const INITIAL_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const TRANSIENT_RETRY_INTERVAL: Duration = Duration::from_secs(2);
const MAXIMUM_RETRY_INTERVAL: Duration = Duration::from_mins(15);
const MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION: u8 = 5;
const MAXIMUM_REPEATED_AUTOMATIC_FAILURES: u8 = 5;
const SUSPENDED_RETRY_INTERVALS: [Duration; 3] = [
    Duration::from_hours(1),
    Duration::from_hours(6),
    Duration::from_hours(24),
];

/// Live filesystem watcher plus periodic missed-event reconciliation for one project runtime.
pub(crate) struct ProjectAutoSync {
    watcher: AutoSyncWatcher,
    // Exactly one strong project reference belongs to this watcher, including while idle.
    _project: Arc<WatchTarget>,
    cancellation: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
    state: Arc<AutoSyncState>,
}

/// A socket can observe a watcher without keeping the task or its project alive.
#[derive(Clone, Default)]
pub(crate) struct WatcherProbe(std::sync::Weak<AutoSyncState>);

#[derive(Clone, Copy, Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WatcherActivity {
    Inactive,
    Session,
    Headless(crate::watch_policy::IdleExit),
}

impl WatcherProbe {
    pub(crate) fn activity(&self) -> WatcherActivity {
        let Some(state) = self
            .0
            .upgrade()
            .filter(|state| state.active.load(Ordering::Acquire))
        else {
            return WatcherActivity::Inactive;
        };
        state
            .watch_policy
            .as_ref()
            .map_or(WatcherActivity::Session, |policy| {
                WatcherActivity::Headless(policy.idle_exit())
            })
    }
}

impl ProjectAutoSync {
    pub(crate) fn probe(&self) -> WatcherProbe {
        WatcherProbe(Arc::downgrade(&self.state))
    }
    #[cfg(test)]
    pub(crate) fn start<Project: SyncProject + 'static>(
        runtime: Arc<Project>,
        startup_reconciliation_enabled: bool,
    ) -> Result<Self, AutoSyncError> {
        Self::start_with_policy(
            runtime,
            startup_reconciliation_enabled,
            crate::owner_memory::Budget::default(),
            None,
        )
    }

    pub(crate) fn start_with_policy<Project: SyncProject + 'static>(
        runtime: Arc<Project>,
        startup_reconciliation_enabled: bool,
        memory: crate::owner_memory::Budget,
        watch_policy: Option<crate::watch_policy::WatchPolicy>,
    ) -> Result<Self, AutoSyncError> {
        let root = runtime.sync_root().to_path_buf();
        let (events, receiver) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
        let (cancellation, cancellation_receiver) = watch::channel(false);
        let state = Arc::new(AutoSyncState {
            shutdown: Some(cancellation_receiver.clone()),
            memory,
            watch_policy,
            ..AutoSyncState::default()
        });
        let filter = Arc::new(RwLock::new(
            ProjectWatchFilter::load(&root).map_err(|_| AutoSyncError::InvalidProjectPolicy)?,
        ));
        state.active.store(true, Ordering::Release);
        let watcher = start_watcher(&WatcherContext {
            root,
            events,
            state: state.clone(),
            filter,
        })?;
        let task_state = state.clone();
        let debounce = debounce_from_env();
        let project = Arc::new(WatchTarget { runtime });
        let task = tokio::spawn(run_auto_sync(
            project.clone(),
            AutoSyncTask {
                events: receiver,
                cancellation: cancellation_receiver,
                event_debounce: EventDebounce {
                    quiet_window: debounce,
                    maximum_latency: maximum_debounce_latency(debounce),
                },
                state: task_state,
                startup_reconciliation_enabled,
            },
        ));
        Ok(Self {
            watcher,
            _project: project,
            cancellation,
            task: Mutex::new(Some(task)),
            state,
        })
    }

    pub(crate) fn suspension(&self) -> Option<Suspension> {
        let status = self.state.failure_status();
        if !status.retry_suppressed || !self.state.active.load(Ordering::Acquire) {
            return None;
        }
        Some(Suspension {
            reason: status.last_error_code?,
            since: status.suspended_since?,
            next_retry_at: status.next_retry_at,
        })
    }

    pub(crate) fn status(&self) -> AutoSyncStatus {
        let (failure, recent_failures) = self.state.failure.read().map_or_else(
            |_| (AutoSyncFailureStatus::default(), Vec::new()),
            |failure| {
                (
                    failure.status,
                    failure.recent.iter().cloned().collect::<Vec<_>>(),
                )
            },
        );
        let latest = recent_failures.last();
        let capacity_failure_active = failure.capacity_failure_attempts > 0;
        AutoSyncStatus {
            active: self.state.active.load(Ordering::Acquire),
            idle_exit_seconds: self
                .state
                .watch_policy
                .as_ref()
                .map(crate::watch_policy::WatchPolicy::idle_seconds),
            backend: self.watcher.backend(),
            events: self.state.events.load(Ordering::Acquire),
            reconciliations: self.state.reconciliations.load(Ordering::Acquire),
            sync_attempts: self.state.sync_attempts.load(Ordering::Acquire),
            heavy_read_limit: Some(self.state.memory.limit()),
            host_index_slots: Some(codevetra_agent::host_index_slots()),
            rocksdb_memory_mib: codevetra_db::rocks::StorePolicy::default().cache_mib(),
            publications: self.state.publications.load(Ordering::Acquire),
            noops: self.state.noops.load(Ordering::Acquire),
            errors: self.state.errors.load(Ordering::Acquire),
            transient_read_failures: self.state.transient_read_failures.load(Ordering::Acquire),
            recovered_source_changes: self.state.recovered_source_changes.load(Ordering::Acquire),
            retention_attempts: self.state.retention_attempts.load(Ordering::Acquire),
            retention_failures: self.state.retention_failures.load(Ordering::Acquire),
            next_retention_at: nonzero(self.state.next_retention_at.load(Ordering::Acquire)),
            last_sync_duration_millis: (self
                .state
                .last_success_unix_millis
                .load(Ordering::Acquire)
                != 0)
                .then(|| self.state.last_sync_duration_millis.load(Ordering::Acquire)),
            last_incremental_files: self.state.last_incremental_files.load(Ordering::Acquire),
            last_index_profile: self
                .state
                .last_index_profile
                .read()
                .ok()
                .and_then(|profile| profile.clone()),
            last_success_unix_millis: nonzero(
                self.state.last_success_unix_millis.load(Ordering::Acquire),
            ),
            last_error_code: latest.map(|event| event.code),
            last_cleanup_failure_code: latest.and_then(|event| event.cleanup_code),
            last_failure_at: latest.map(|event| event.at),
            failure_active: failure.last_error_code.is_some(),
            recent_failures,
            next_retry_at: failure.next_retry_at,
            failed_revision_attempts: failure.attempts,
            retry_suppressed: failure.retry_suppressed.into(),
            repeated_failure_attempts: failure.repeated_failure_attempts,
            repeated_failure_retry_suppressed: failure.repeated_failure_retry_suppressed.into(),
            capacity_failure_attempts: failure.capacity_failure_attempts,
            capacity_retry_suppressed: failure.capacity_retry_suppressed.into(),
            capacity_limit: capacity_failure_active.then_some(GENERATION_CAPACITY_LIMIT),
            capacity_scope: capacity_failure_active.then_some(GENERATION_CAPACITY_SCOPE),
            capacity_next_action: capacity_failure_active
                .then_some(GENERATION_CAPACITY_NEXT_ACTION),
            embedding: self.state.embedding.status(),
            biomarkers: self.state.biomarkers.status(),
        }
    }

    pub(crate) fn embeddings_settled(&self) -> impl Future<Output = ()> + use<> {
        self.state.embedding.settled()
    }

    pub(crate) async fn shutdown(&self) {
        self.state.active.store(false, Ordering::Release);
        let _ = self.cancellation.send(true);
        let mut task = self.task.lock().await;
        if let Some(handle) = task.as_mut() {
            // A detector owns its host slot through cancellation and drain.
            let _ = handle.await;
        }
        *task = None;
    }
}

impl Drop for ProjectAutoSync {
    fn drop(&mut self) {
        self.state.active.store(false, Ordering::Release);
        let _ = self.cancellation.send(true);
        if let Some(task) = self.task.get_mut() {
            task.abort();
        }
    }
}

#[derive(Default)]
enum RetryClock {
    #[default]
    Wall,
    #[cfg(test)]
    Paused { start: Instant, unix_ms: u64 },
}

#[derive(Default)]
struct AutoSyncState {
    retry_clock: RetryClock,
    shutdown: Option<watch::Receiver<bool>>,
    memory: crate::owner_memory::Budget,
    watch_policy: Option<crate::watch_policy::WatchPolicy>,
    active: AtomicBool,
    events: AtomicU64,
    reconciliations: AtomicU64,
    sync_attempts: AtomicU64,
    publications: AtomicU64,
    noops: AtomicU64,
    errors: AtomicU64,
    transient_read_failures: AtomicU64,
    recovered_source_changes: AtomicU64,
    retention_attempts: AtomicU64,
    retention_failures: AtomicU64,
    next_retention_at: AtomicU64,
    last_success_unix_millis: AtomicU64,
    last_sync_duration_millis: AtomicU64,
    last_incremental_files: AtomicU64,
    last_index_profile: RwLock<Option<codevetra_agent::IndexProfile>>,
    failure: RwLock<AutoSyncFailureState>,
    ignore_marker_changed: AtomicBool,
    embedding: embedding::EmbeddingFollower,
    biomarkers: biomarkers::Refreshes,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AutoSyncFailureStatus {
    last_error_code: Option<&'static str>,
    last_cleanup_failure_code: Option<&'static str>,
    last_failure_at: Option<u64>,
    next_retry_at: Option<u64>,
    suspended_since: Option<u64>,
    attempts: u8,
    retry_suppressed: bool,
    repeated_failure_error_code: Option<&'static str>,
    repeated_failure_attempts: u8,
    repeated_failure_retry_suppressed: bool,
    capacity_failure_attempts: u8,
    capacity_retry_suppressed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AutoSyncFailureState {
    failed_revision: Option<FailedRevision>,
    observed_inputs: Option<codevetra_agent::ProjectWatchInputs>,
    persistent_revision_attempts: u8,
    status: AutoSyncFailureStatus,
    first_interrupted_read: Option<u64>,
    unresolved_reads: u64,
    unresolved_changes: u64,
    recent: std::collections::VecDeque<AutoSyncFailureEvent>,
}

/// A bounded, source-free record survives successful recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoSyncFailureEvent {
    stage: &'static str,
    path: Option<codevetra_domain::NormalizedPath>,
    error_class: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<codevetra_db::GenerationCapacity>,
    retry_succeeded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<u64>,
    #[serde(skip)]
    recovery: failure::Recovery,
    code: &'static str,
    cleanup_code: Option<&'static str>,
    at: u64,
}

impl AutoSyncFailureState {
    fn reset_retry(&mut self) {
        self.failed_revision = None;
        self.persistent_revision_attempts = 0;
        self.status = AutoSyncFailureStatus::default();
    }

    fn revision_changed(&self, revision: &ContentDigest) -> bool {
        matches!(&self.failed_revision, Some(FailedRevision::Known(old)) if old != revision)
    }

    fn next_revision_attempts(&self, revision: &FailedRevision, error: &ProjectError) -> (u8, u8) {
        let (attempts, persistent_attempts) = if self.failed_revision.as_ref() == Some(revision) {
            (self.status.attempts, self.persistent_revision_attempts)
        } else {
            (0, 0)
        };
        let persistent_attempts = if recoverable_index_interruption(error) {
            persistent_attempts
        } else {
            persistent_attempts.saturating_add(1)
        };
        (attempts.saturating_add(1), persistent_attempts)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FailedRevision {
    Known(ContentDigest),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventSyncRoute {
    DirectIndex,
    CheckFreshness,
    WaitForRetry,
}

impl AutoSyncState {
    fn retry_now(&self) -> u64 {
        match self.retry_clock {
            RetryClock::Wall => unix_millis(),
            #[cfg(test)]
            RetryClock::Paused { start, unix_ms } => retry_at(unix_ms, start.elapsed()),
        }
    }

    fn retention_attempt_allowed(&self, now: u64) -> bool {
        now >= self.next_retention_at.load(Ordering::Acquire)
    }

    fn record_retention_outcome(&self, failed: bool, now: u64) {
        self.retention_attempts.fetch_add(1, Ordering::AcqRel);
        let failures = if failed {
            self.retention_failures
                .update(Ordering::AcqRel, Ordering::Acquire, |previous| {
                    previous.saturating_add(1)
                })
                .saturating_add(1)
        } else {
            self.retention_failures.store(0, Ordering::Release);
            0
        };
        let delay = if failures == 0 {
            RECONCILIATION_INTERVAL
        } else {
            retry_interval(u8::try_from(failures).unwrap_or(u8::MAX))
        };
        self.next_retention_at.store(
            now.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)),
            Ordering::Release,
        );
    }

    fn failure_status(&self) -> AutoSyncFailureStatus {
        self.failure.read().map_or_else(
            |_| AutoSyncFailureStatus::default(),
            |failure| failure.status,
        )
    }

    #[cfg(test)]
    fn recent_failures(&self) -> Vec<AutoSyncFailureEvent> {
        self.failure.read().map_or_else(
            |_| Vec::new(),
            |failure| failure.recent.iter().cloned().collect(),
        )
    }

    fn automatic_attempt_allowed(&self, revision: &ContentDigest, now: u64) -> bool {
        self.failure.read().map_or(true, |failure| {
            retry_allowed(failure.status, now)
                || (!failure.status.cross_revision_guard() && failure.revision_changed(revision))
        })
    }

    fn observe_inputs(&self, inputs: codevetra_agent::ProjectWatchInputs) {
        if let Ok(mut failure) = self.failure.write() {
            if failure.observed_inputs.as_ref().is_some_and(|previous| {
                previous.settings != inputs.settings
                    || (failure.status.retry_suppressed
                        && previous.admitted_paths != inputs.admitted_paths)
            }) {
                failure.reset_retry();
            }
            failure.observed_inputs = Some(inputs);
        }
    }

    fn begin_attempt(&self) {
        if let Ok(mut failure) = self.failure.write() {
            // Consume just the deadline. A slow attempt remains suspended until recovery.
            failure.status.next_retry_at = None;
        }
    }

    fn event_sync_route(&self, now: u64) -> EventSyncRoute {
        self.failure
            .read()
            .map_or(EventSyncRoute::CheckFreshness, |failure| {
                match failure.failed_revision.as_ref() {
                    None => EventSyncRoute::DirectIndex,
                    Some(FailedRevision::Known(_)) => EventSyncRoute::CheckFreshness,
                    Some(FailedRevision::Unknown)
                        if failure.status.retry_suppressed
                            || retry_allowed(failure.status, now) =>
                    {
                        EventSyncRoute::CheckFreshness
                    }
                    Some(FailedRevision::Unknown) => EventSyncRoute::WaitForRetry,
                }
            })
    }

    fn reconciliation_probe_allowed(&self, now: u64) -> bool {
        self.event_sync_route(now) != EventSyncRoute::WaitForRetry
    }

    fn record_index_success(&self) {
        self.record_recovery(None);
    }

    fn record_recovery(&self, rechecked: Option<AutoSyncFailureEvent>) {
        if let Ok(mut failure) = self.failure.write() {
            if let Some(event) = rechecked {
                self.errors.fetch_add(1, Ordering::AcqRel);
                failure.remember(event);
            }
            self.recovered(&mut failure, self.retry_now());
            failure.reset_retry();
            failure.observed_inputs = None;
        }
    }

    #[cfg(test)]
    fn record_index_failure(&self, revision: ContentDigest, failure: &IndexFailure, now: u64) {
        self.record_failure(
            FailedRevision::Known(revision),
            failure.error(),
            AutoSyncFailureEvent::index(failure, &crate::watch_policy::Observation::default(), now),
        );
    }

    #[cfg(test)]
    fn record_unknown_failure(&self, failure: &IndexFailure, now: u64) {
        self.record_failure(
            FailedRevision::Unknown,
            failure.error(),
            AutoSyncFailureEvent::index(failure, &crate::watch_policy::Observation::default(), now),
        );
    }

    /// The primary error decides the retry policy independently of cleanup.
    fn record_failure(
        &self,
        revision: FailedRevision,
        error: &ProjectError,
        event: AutoSyncFailureEvent,
    ) {
        let now = event.at;
        let cleanup_code = event.cleanup_code;
        self.errors.fetch_add(1, Ordering::AcqRel);
        let Ok(mut failure) = self.failure.write() else {
            return;
        };
        if matches!(revision, FailedRevision::Unknown)
            && event.code == failure::STATUS_FAILED
            && failure.status.retry_suppressed
        {
            // An unavailable probe cannot prove the admitted revision changed.
            // Keep the original schedule, but never spin on a past deadline.
            if failure.status.next_retry_at.is_some_and(|at| at <= now) {
                failure.status.next_retry_at = Some(retry_at(now, INITIAL_RETRY_INTERVAL));
            }
            failure.remember(event);
            return;
        }
        let (attempts, persistent_revision_attempts) =
            failure.next_revision_attempts(&revision, error);
        let status = &mut failure.status;
        status.attempts = attempts;
        status.last_error_code = Some(event.code);
        status.last_cleanup_failure_code = cleanup_code;
        status.last_failure_at = Some(now);
        status.schedule(
            error,
            event.code,
            now,
            &revision,
            persistent_revision_attempts,
        );
        failure.remember(event);
        failure.failed_revision = Some(revision);
        failure.persistent_revision_attempts = persistent_revision_attempts;
    }
}

impl AutoSyncFailureStatus {
    const fn cross_revision_guard(&self) -> bool {
        self.capacity_retry_suppressed || self.repeated_failure_retry_suppressed
    }

    fn schedule(
        &mut self,
        error: &ProjectError,
        code: &'static str,
        now: u64,
        revision: &FailedRevision,
        persistent_attempts: u8,
    ) {
        let capacity = is_generation_capacity_failure(error);
        let transient = recoverable_index_interruption(error);
        if !transient && code != failure::STATUS_FAILED {
            self.record_repeated(code, capacity);
        }
        if capacity {
            self.capacity_failure_attempts = self.capacity_failure_attempts.saturating_add(1);
        }
        self.capacity_retry_suppressed =
            self.capacity_failure_attempts >= MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION;
        self.retry_suppressed = self.cross_revision_guard()
            || (!capacity
                && matches!(revision, FailedRevision::Known(_))
                && persistent_attempts >= MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION);
        self.suspended_since = self
            .retry_suppressed
            .then_some(self.suspended_since.unwrap_or(now));
        self.next_retry_at = self
            .next_interval(error, transient, persistent_attempts)
            .map(|interval| retry_at(now, interval));
    }

    fn record_repeated(&mut self, code: &'static str, capacity: bool) {
        self.repeated_failure_attempts = if self.repeated_failure_error_code == Some(code) {
            self.repeated_failure_attempts.saturating_add(1)
        } else {
            1
        };
        self.repeated_failure_error_code = Some(code);
        // Only the capacity schedule owns a repeated generation bound.
        self.repeated_failure_retry_suppressed =
            !capacity && self.repeated_failure_attempts >= MAXIMUM_REPEATED_AUTOMATIC_FAILURES;
    }

    fn next_interval(
        &self,
        error: &ProjectError,
        transient: bool,
        persistent_attempts: u8,
    ) -> Option<Duration> {
        if self.retry_suppressed {
            let step = if self.capacity_retry_suppressed {
                self.capacity_failure_attempts
                    .saturating_sub(MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION)
            } else if self.repeated_failure_retry_suppressed {
                self.repeated_failure_attempts
                    .saturating_sub(MAXIMUM_REPEATED_AUTOMATIC_FAILURES)
            } else {
                // Different persistent errors exhausted just this revision.
                return None;
            };
            let [first, second, daily] = SUSPENDED_RETRY_INTERVALS;
            return Some(match step {
                0 => first,
                1 => second,
                _ => daily,
            });
        }
        if matches!(error, ProjectError::IndexRetentionBacklog) {
            return Some(retry_interval(self.attempts));
        }
        if transient {
            let exponent = u32::from(self.attempts.saturating_sub(1)).min(4);
            return Some(
                TRANSIENT_RETRY_INTERVAL
                    .saturating_mul(2_u32.saturating_pow(exponent))
                    .min(INITIAL_RETRY_INTERVAL),
            );
        }
        Some(retry_interval(persistent_attempts))
    }
}

fn recoverable_index_interruption(error: &ProjectError) -> bool {
    match error {
        ProjectError::IndexLeaseBusy
        | ProjectError::IndexRetentionBacklog
        | ProjectError::SourceChangedDuringIndex => true,
        // A missing listed path or an exceeded exact manifest size proves
        // drift. Invalid bytes alone can persist and keep normal backoff.
        ProjectError::SourceReadFailed { cause, .. } => failure::changed_file(*cause),
        ProjectError::IndexStageFileFailed { failure, .. } => {
            failure.reason() == codevetra_agent::PipelineFailureReason::SourceChangedDuringParse
                || failure.read_error().is_some_and(failure::changed_file)
        }
        ProjectError::IndexStageFailedWithReason { reason, .. } => {
            *reason == codevetra_agent::PipelineFailureReason::SourceChangedDuringParse
        }
        _ => false,
    }
}

fn retry_allowed(status: AutoSyncFailureStatus, now: u64) -> bool {
    status
        .next_retry_at
        .map_or(!status.retry_suppressed, |deadline| now >= deadline)
}

fn retry_at(now: u64, interval: Duration) -> u64 {
    now.saturating_add(interval.as_millis().try_into().unwrap_or(u64::MAX))
}

/// Compact freshness warning for the project that actually answered a tool call.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Suspension {
    reason: &'static str,
    since: u64,
    next_retry_at: Option<u64>,
}

impl std::fmt::Display for Suspension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "auto-sync suspended since {} (Unix ms), reason {}",
            self.since, self.reason
        )?;
        if let Some(at) = self.next_retry_at {
            write!(f, ", next retry at {at} (Unix ms)")
        } else {
            f.write_str(". Run codevetra index for an explicit retry.")
        }
    }
}

/// Watcher health with validated project-relative file diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoSyncStatus {
    pub active: bool,
    /// Effective idle window of a headless watcher. MCP session owners follow host lifetime.
    pub idle_exit_seconds: Option<u64>,
    pub backend: &'static str,
    pub events: u64,
    pub reconciliations: u64,
    pub sync_attempts: u64,
    /// Shared owner admission while this watcher is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heavy_read_limit: Option<u8>,
    /// Index slots shared by processes using the same host state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_index_slots: Option<u8>,
    /// Effective soft block-cache target across this process's open projects.
    #[serde(rename = "rocksdbMemoryMiB")]
    pub rocksdb_memory_mib: usize,
    pub publications: u64,
    pub noops: u64,
    pub errors: u64,
    /// Edit-interrupted reads recovered in a scan or within the retry window.
    pub transient_read_failures: u64,
    /// Verified source drift that resolved on the next watcher attempt.
    pub recovered_source_changes: u64,
    /// Bounded retention attempts, including successful index reconciliation.
    pub retention_attempts: u64,
    /// Consecutive maintenance failures; independent from source/index retries.
    pub retention_failures: u64,
    /// Next periodic maintenance admission, including bounded failure backoff.
    pub next_retention_at: Option<u64>,
    pub last_success_unix_millis: Option<u64>,
    /// Last successful index duration, including awaited maintenance and source checks.
    /// Excludes watcher debounce and subsequent query/transport time.
    pub last_sync_duration_millis: Option<u64>,
    /// Files admitted to local replacement by the last successful index; zero for full/no-op.
    pub last_incremental_files: u64,
    /// Last successful index/no-op phase timings; distinct from debounce and query latency.
    pub last_index_profile: Option<codevetra_agent::IndexProfile>,
    /// Stable credential-safe code for the latest failed automatic index.
    pub last_error_code: Option<&'static str>,
    /// `index_cleanup_failed` when bounded cleanup of that attempt's own
    /// staging generation also failed; `lastErrorCode` keeps the primary.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_cleanup_failure_code: Option<&'static str>,
    /// Unix-millisecond timestamp of the latest failed automatic index.
    pub last_failure_at: Option<u64>,
    /// Whether the latest attempt is still failing; successful recovery clears retries.
    pub failure_active: bool,
    /// Last sixteen failures, oldest first, retained after successful recovery.
    pub recent_failures: Vec<AutoSyncFailureEvent>,
    /// Unix-millisecond deadline for the next automatic retry of this revision.
    pub next_retry_at: Option<u64>,
    /// Automatic failures recorded for the current known or unavailable-revision bucket.
    pub failed_revision_attempts: u8,
    /// Fast retries paused for this revision, repeated errors or generation capacity.
    pub retry_suppressed: AutoSyncSuppression,
    /// Consecutive automatic index failures with the same stable error code across revisions.
    pub repeated_failure_attempts: u8,
    /// True after one stable failure code trips the cross-revision automatic-index circuit.
    pub repeated_failure_retry_suppressed: AutoSyncSuppression,
    /// Generation-capacity failures since recovery or re-arming.
    pub capacity_failure_attempts: u8,
    /// Fast capacity retries paused across content edits until recovery or re-arming.
    pub capacity_retry_suppressed: AutoSyncSuppression,
    /// Exact project setting that bounded the unresolved capacity failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_limit: Option<&'static str>,
    /// Process boundary whose headroom governs the unresolved capacity failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_scope: Option<&'static str>,
    /// Bounded operator recovery action for an unresolved capacity failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_next_action: Option<&'static str>,
    /// Opt-in semantic coverage catch-up after each sync, apart from index retries.
    #[serde(flatten)]
    pub embedding: AutoSyncEmbeddingStatus,
    #[serde(flatten)]
    pub biomarkers: biomarkers::RefreshStatus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
/// Typed suppression state that preserves the status wire contract as a JSON boolean.
pub(crate) struct AutoSyncSuppression(bool);

impl From<bool> for AutoSyncSuppression {
    fn from(value: bool) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub(crate) enum AutoSyncError {
    #[error("CodeVetra native auto-sync watcher is unavailable")]
    WatcherUnavailable,
    #[error("CodeVetra project source policy is invalid")]
    InvalidProjectPolicy,
}

enum AutoSyncWatcher {
    Native(RecommendedWatcher),
    Poll(PollWatcher),
}

#[derive(Clone)]
struct WatcherContext {
    root: PathBuf,
    events: mpsc::Sender<Option<crate::watch_policy::WatchWork>>,
    state: Arc<AutoSyncState>,
    filter: Arc<RwLock<ProjectWatchFilter>>,
}

impl AutoSyncWatcher {
    fn backend(&self) -> &'static str {
        match self {
            Self::Native(watcher) => {
                let _retained_watcher_bytes = std::mem::size_of_val(watcher);
                "native_events"
            }
            Self::Poll(watcher) => {
                let _retained_watcher_bytes = std::mem::size_of_val(watcher);
                "poll_fallback"
            }
        }
    }
}

fn start_watcher(context: &WatcherContext) -> Result<AutoSyncWatcher, AutoSyncError> {
    let native_config = Config::default().with_follow_symlinks(false);
    if let Ok(mut watcher) =
        RecommendedWatcher::new(watcher_handler((*context).clone()), native_config)
        && watcher
            .watch(&context.root, RecursiveMode::Recursive)
            .is_ok()
    {
        return Ok(AutoSyncWatcher::Native(watcher));
    }
    let poll_config = Config::default()
        .with_follow_symlinks(false)
        .with_poll_interval(FALLBACK_POLL_INTERVAL);
    let mut watcher = PollWatcher::new(watcher_handler((*context).clone()), poll_config)
        .map_err(|_| AutoSyncError::WatcherUnavailable)?;
    watcher
        .watch(&context.root, RecursiveMode::Recursive)
        .map_err(|_| AutoSyncError::WatcherUnavailable)?;
    Ok(AutoSyncWatcher::Poll(watcher))
}

fn watcher_handler(context: WatcherContext) -> impl FnMut(notify::Result<Event>) + Send + 'static {
    let WatcherContext {
        root,
        events,
        state,
        filter,
    } = context;
    move |result| match result {
        Ok(event) if event_relevant(&root, &event, &filter) => {
            let config = event_changes_config(&root, &event);
            if (event.need_rescan() || config) && !reload_filter(&root, &filter) {
                state.errors.fetch_add(1, Ordering::AcqRel);
            }
            if event
                .paths
                .iter()
                .any(|path| path.strip_prefix(&root).is_ok_and(ignore_marker))
            {
                // Markers can change without affecting membership. For config files
                // compare parsed settings in the scan so unchanged saves do nothing.
                state.ignore_marker_changed.store(true, Ordering::Release);
            }
            state.events.fetch_add(1, Ordering::AcqRel);
            queue_source_work(&events, &state);
        }
        Ok(_) => {}
        Err(_) => {
            state.errors.fetch_add(1, Ordering::AcqRel);
            queue_source_work(&events, &state);
        }
    }
}

fn reload_filter(root: &Path, filter: &RwLock<ProjectWatchFilter>) -> bool {
    let Ok(reloaded) = ProjectWatchFilter::load(root) else {
        return false;
    };
    let Ok(mut current) = filter.write() else {
        return false;
    };
    *current = reloaded;
    true
}

fn queue_source_work(
    events: &mpsc::Sender<Option<crate::watch_policy::WatchWork>>,
    state: &AutoSyncState,
) {
    // The consumer may be inside reconciliation. Admission covers the queued
    // interval, debounce, and the subsequent sync even when events coalesce.
    let work = state
        .watch_policy
        .as_ref()
        .map(crate::watch_policy::WatchPolicy::working);
    let _coalesced = events.try_send(work);
}

struct WatchTarget {
    runtime: Arc<dyn SyncProject>,
}

struct AutoSyncTask {
    events: mpsc::Receiver<Option<crate::watch_policy::WatchWork>>,
    cancellation: watch::Receiver<bool>,
    event_debounce: EventDebounce,
    state: Arc<AutoSyncState>,
    startup_reconciliation_enabled: bool,
}

#[derive(Clone, Copy)]
struct EventDebounce {
    quiet_window: Duration,
    maximum_latency: Duration,
}

fn run_auto_sync(project: Arc<WatchTarget>, input: AutoSyncTask) -> impl Future<Output = ()> {
    // Subscribe before spawning so an immediate publication cannot be lost.
    let updates = project.runtime.biomarker_updates();
    async move {
        let state = input.state.clone();
        let biomarkers = biomarkers::follow(updates, &state, input.cancellation.clone());
        let maintenance = input.state.clone().run_retention(
            &project.runtime,
            input.cancellation.clone(),
            input.startup_reconciliation_enabled,
        );
        let embedding =
            embedding::follow_synchronization(&project.runtime, &state, input.cancellation.clone());
        if state.watch_policy.is_some() {
            // A parked watcher finishes every admitted operation before releasing storage.
            tokio::join!(
                run_watch_sync(&project.runtime, input),
                maintenance,
                embedding,
                biomarkers
            );
        } else {
            // Native source operations have a separate project owner. Join
            // the detector follower as it owns its own admission guard.
            let service = async {
                tokio::select! {
                    () = run_watch_sync(&project.runtime, input) => {},
                    () = maintenance => {},
                    () = embedding => {},
                }
            };
            tokio::join!(service, biomarkers);
        }
        state.active.store(false, Ordering::Release);
    }
}

impl AutoSyncState {
    async fn run_retention(
        self: Arc<Self>,
        runtime: &Arc<dyn SyncProject>,
        mut cancellation: watch::Receiver<bool>,
        startup_reconciliation_enabled: bool,
    ) {
        let mut delay = if startup_reconciliation_enabled {
            STARTUP_RECONCILIATION_DELAY
        } else {
            RECONCILIATION_INTERVAL
        };
        loop {
            tokio::select! {
                biased;
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow() { break; }
                }
                () = tokio::time::sleep(delay) => {},
            }
            if self.retention_attempt_allowed(unix_millis()) {
                self.record_retention_outcome(
                    runtime.clone().sync_retention().await,
                    unix_millis(),
                );
            }
            // Recheck at most every 30 seconds so a successful index can shorten
            // maintenance backoff, while honoring the exact next-admission time.
            delay = Duration::from_millis(
                self.next_retention_at
                    .load(Ordering::Acquire)
                    .saturating_sub(unix_millis()),
            )
            .min(RECONCILIATION_INTERVAL);
        }
    }
}

async fn run_watch_sync(runtime: &Arc<dyn SyncProject>, input: AutoSyncTask) {
    let AutoSyncTask {
        mut events,
        mut cancellation,
        event_debounce,
        state,
        startup_reconciliation_enabled,
    } = input;
    let mut reconciliation = tokio::time::interval(RECONCILIATION_INTERVAL);
    reconciliation.set_missed_tick_behavior(MissedTickBehavior::Delay);
    reconciliation.tick().await;
    let startup_reconciliation = tokio::time::sleep(STARTUP_RECONCILIATION_DELAY);
    tokio::pin!(startup_reconciliation);
    let mut startup_reconciliation_pending = startup_reconciliation_enabled;
    let mut startup_work = state
        .watch_policy
        .as_ref()
        .filter(|_| startup_reconciliation_enabled)
        .map(crate::watch_policy::WatchPolicy::working);
    loop {
        let retry_at = state.failure_status().next_retry_at;
        let retry_delay = retry_at.map_or(RECONCILIATION_INTERVAL, |deadline| {
            Duration::from_millis(deadline.saturating_sub(state.retry_now()))
        });
        tokio::select! {
            biased;
            changed = cancellation.changed() => {
                if changed.is_err() || *cancellation.borrow() {
                    break;
                }
            }
            event = events.recv() => {
                let Some(_pending_edit) = event else { break };
                if debounce_events(
                    &mut events,
                    &mut cancellation,
                    event_debounce,
                ).await {
                    break;
                }
                synchronize_after_event(runtime, &state).await;
            }
            () = &mut startup_reconciliation, if startup_reconciliation_pending => {
                startup_reconciliation_pending = false;
                reconcile(runtime, &state).await;
                // Also catch up semantic coverage left incomplete before this watcher.
                state.embedding.request();
                drop(startup_work.take());
            }
            () = tokio::time::sleep(retry_delay), if retry_at.is_some() => {
                reconcile(runtime, &state).await;
            }
            _ = reconciliation.tick() => {
                reconcile(runtime, &state).await;
            }
        }
    }
    state.active.store(false, Ordering::Release);
}

async fn reconcile<Project: SyncProject + ?Sized>(runtime: &Arc<Project>, state: &AutoSyncState) {
    state.reconciliations.fetch_add(1, Ordering::AcqRel);
    if state.reconciliation_probe_allowed(state.retry_now()) {
        synchronize_if_stale(runtime, state).await;
    }
}

async fn probe<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
) -> Result<runtime::SyncObservation, ProjectError> {
    let (result, observed) = crate::watch_policy::measure_sync(
        None,
        crate::watch_policy::IndexJob::Status,
        runtime.clone().sync_status(),
    )
    .await;
    state
        .transient_read_failures
        .fetch_add(observed.recovered_reads, Ordering::AcqRel);
    result
}

async fn synchronize_if_stale<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
) {
    match probe(runtime, state).await {
        Ok(status) if status.fresh => state.record_index_success(),
        Ok(status) => {
            state.observe_inputs(status.inputs);
            if state.automatic_attempt_allowed(&status.live_source_revision, state.retry_now()) {
                synchronize(runtime, state, Some(status.live_source_revision)).await;
            }
        }
        Err(error) => state.status_failure(&error, true).await,
    }
}

async fn synchronize_after_event<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
) {
    if state.ignore_marker_changed.swap(false, Ordering::AcqRel)
        && let Ok(mut failure) = state.failure.write()
    {
        failure.reset_retry();
    }
    match state.event_sync_route(state.retry_now()) {
        EventSyncRoute::DirectIndex => synchronize(runtime, state, None).await,
        EventSyncRoute::CheckFreshness => synchronize_if_stale(runtime, state).await,
        EventSyncRoute::WaitForRetry => {}
    }
}

async fn debounce_events<T>(
    events: &mut mpsc::Receiver<T>,
    cancellation: &mut watch::Receiver<bool>,
    window: EventDebounce,
) -> bool {
    let deadline = tokio::time::sleep(window.quiet_window);
    let maximum_deadline = tokio::time::sleep(window.maximum_latency);
    tokio::pin!(deadline);
    tokio::pin!(maximum_deadline);
    loop {
        tokio::select! {
            biased;
            changed = cancellation.changed() => {
                if changed.is_err() || *cancellation.borrow() {
                    return true;
                }
            }
            () = &mut maximum_deadline => return false,
            () = &mut deadline => return false,
            event = events.recv() => {
                if event.is_none() {
                    return true;
                }
                deadline.as_mut().reset(Instant::now() + window.quiet_window);
            }
        }
    }
}

async fn synchronize<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
    revision: Option<ContentDigest>,
) {
    state.begin_attempt();
    state.sync_attempts.fetch_add(1, Ordering::AcqRel);
    state.embedding.synchronizing(true);
    let started = Instant::now();
    let (result, observed) = crate::watch_policy::measure_sync(
        state.watch_policy.as_ref(),
        crate::watch_policy::IndexJob::Automatic(state.shutdown.clone()),
        runtime.clone().sync_index(),
    )
    .await;
    state
        .transient_read_failures
        .fetch_add(observed.recovered_reads, Ordering::AcqRel);
    match result {
        Ok(report) => record_sync_success(state, report, started),
        Err(failure)
            if matches!(failure.error(), ProjectError::RequestCancelled)
                && state.shutdown.as_ref().is_some_and(|stop| *stop.borrow()) => {}
        Err(failure) => record_sync_failure(runtime, state, revision, &failure, &observed).await,
    }
    state.embedding.synchronizing(false);
}

fn record_sync_success(state: &AutoSyncState, report: runtime::SyncIndexReport, started: Instant) {
    if let Ok(mut profile) = state.last_index_profile.write() {
        *profile = report.profile;
    }
    state.last_sync_duration_millis.store(
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        Ordering::Release,
    );
    state
        .last_incremental_files
        .store(u64::from(report.incremental_files), Ordering::Release);
    state.record_retention_outcome(report.maintenance_failed, unix_millis());
    if report.published {
        state.publications.fetch_add(1, Ordering::AcqRel);
    } else {
        state.noops.fetch_add(1, Ordering::AcqRel);
    }
    state
        .last_success_unix_millis
        .store(unix_millis(), Ordering::Release);
    state.record_index_success();
    // Another writer may have published this revision; the catch-up checks either way.
    state.embedding.request();
}

/// Without a known event revision, a project found fresh after the failure
/// counts as synchronized; otherwise the failure is kept against its revision.
async fn record_sync_failure<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
    revision: Option<ContentDigest>,
    failure: &IndexFailure,
    observed: &crate::watch_policy::Observation,
) {
    let mut event = AutoSyncFailureEvent::index(failure, observed, state.retry_now());
    let mut probe_error = None;
    let revision = match revision {
        Some(revision) => FailedRevision::Known(revision),
        None => match probe(runtime, state).await {
            Ok(status) if status.fresh => {
                event.retry_succeeded = true;
                FailedRevision::Unknown
            }
            Ok(status) => {
                state.observe_inputs(status.inputs);
                FailedRevision::Known(status.live_source_revision)
            }
            Err(error) => {
                probe_error = Some(error);
                FailedRevision::Unknown
            }
        },
    };
    if event.retry_succeeded {
        state.record_recovery(Some(event.clone()));
    } else {
        state.record_failure(revision, failure.error(), event.clone());
    }
    crate::watch_policy::warn(state.watch_policy.as_ref(), "index_failure", &event).await;
    if let Some(error) = probe_error {
        state.status_failure(&error, false).await;
    }
}

fn maximum_debounce_latency(debounce: Duration) -> Duration {
    debounce.max(MAXIMUM_EVENT_COALESCING_LATENCY)
}

fn retry_interval(attempts: u8) -> Duration {
    let exponent = u32::from(attempts.saturating_sub(1)).min(31);
    let multiplier = 1_u32.checked_shl(exponent).unwrap_or(u32::MAX);
    INITIAL_RETRY_INTERVAL
        .saturating_mul(multiplier)
        .min(MAXIMUM_RETRY_INTERVAL)
}

const fn project_error_code(error: &ProjectError) -> &'static str {
    match error {
        ProjectError::StatusFailed | ProjectError::StatusReadFailed(_) => failure::STATUS_FAILED,
        other => match project_index_failure_code(other) {
            Some(code) => code,
            None => "index_failed",
        },
    }
}

fn event_relevant(root: &Path, event: &Event, filter: &RwLock<ProjectWatchFilter>) -> bool {
    // After an overflow the backend may have lost every path, including the config.
    if event.need_rescan() {
        return true;
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    event
        .paths
        .iter()
        .filter_map(|path| path.strip_prefix(root).ok())
        .any(|path| relevant_relative_path(path, filter))
}

fn relevant_relative_path(path: &Path, filter: &RwLock<ProjectWatchFilter>) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if normalized.is_empty() {
        return true;
    }
    if normalized == CONFIG_RELATIVE_PATH || normalized == SCIP_OVERLAY_RELATIVE_PATH {
        return true;
    }
    if normalized.starts_with(".codevetra/") {
        return false;
    }
    ignore_marker(path)
        || filter
            .read()
            .map_or(true, |current| current.relevant_relative_path(path))
}

fn ignore_marker(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(".codevetraignore" | ".cartographignore")
    )
}

fn event_changes_config(root: &Path, event: &Event) -> bool {
    event.paths.iter().any(|path| {
        path.strip_prefix(root)
            .is_ok_and(|relative| relative == Path::new(CONFIG_RELATIVE_PATH))
    })
}

fn debounce_from_env() -> Duration {
    codevetra_config::product_var(WATCH_DEBOUNCE_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| (MINIMUM_DEBOUNCE_MILLIS..=MAXIMUM_DEBOUNCE_MILLIS).contains(value))
        .map_or(DEFAULT_DEBOUNCE, Duration::from_millis)
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(1)
}

const fn nonzero(value: u64) -> Option<u64> {
    if value == 0 { None } else { Some(value) }
}

#[cfg(test)]
mod tests {

    use notify::event::AccessKind;

    #[test]
    fn retention_backoff_survives_fresh_source_and_recovers_without_suppression() {
        let state = AutoSyncState::default();
        let mut now = 1_000;
        assert!(state.retention_attempt_allowed(now));
        for failure in 1..=12 {
            state.record_retention_outcome(true, now);
            state.record_index_success();
            assert_eq!(state.retention_failures.load(Ordering::Acquire), failure);
            let next = state.next_retention_at.load(Ordering::Acquire);
            let expected_delay = match failure {
                1 => 30_000,
                2 => 60_000,
                3 => 120_000,
                4 => 240_000,
                5 => 480_000,
                _ => 900_000,
            };
            assert_eq!(next - now, expected_delay);
            assert!(next - now <= 900_000);
            assert!(!state.retention_attempt_allowed(next - 1));
            assert!(state.retention_attempt_allowed(next));
            now = next;
        }
        state.record_retention_outcome(false, now);
        assert_eq!(state.retention_failures.load(Ordering::Acquire), 0);
        assert_eq!(
            state.next_retention_at.load(Ordering::Acquire),
            now + 30_000
        );
        assert_eq!(state.retention_attempts.load(Ordering::Acquire), 13);
    }

    use super::*;

    #[test]
    fn pathless_rescans_reload_watch_policy_and_coalesce_into_one_request()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::watch_policy::{IdleExit, WatchPolicy};

        let project = tempfile::tempdir()?;
        let root = project.path();
        let source = Path::new("src/lib.rs");
        let filter = Arc::new(RwLock::new(ProjectWatchFilter::load(root)?));
        let (events, mut requests) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
        let mut dispatch = watcher_handler(WatcherContext {
            root: root.to_path_buf(),
            events,
            state: Arc::new(AutoSyncState {
                watch_policy: Some(WatchPolicy::new(IdleExit::default(), None)),
                ..AutoSyncState::default()
            }),
            filter: Arc::clone(&filter),
        });
        assert!(relevant_relative_path(source, &filter));
        std::fs::create_dir(root.join(".codevetra"))?;
        std::fs::write(root.join(CONFIG_RELATIVE_PATH), r#"{"exclude":["src/**"]}"#)?;

        dispatch(Ok(Event::new(EventKind::Other)));
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(relevant_relative_path(source, &filter));
        for _ in 0..2 {
            dispatch(Ok(
                Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
            ));
        }
        assert!(
            matches!(requests.try_recv(), Ok(Some(_))),
            "a headless rescan must queue a watch activity guard"
        );
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(!relevant_relative_path(source, &filter));
        Ok(())
    }

    #[test]
    fn event_filter_ignores_reads_internal_churn_and_default_excludes() {
        let fixture = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("watch filter tempdir failed: {error}"));
        let root = fixture.path().to_path_buf();
        let filter = RwLock::new(
            ProjectWatchFilter::load(&root)
                .unwrap_or_else(|error| panic!("watch filter load failed: {error}")),
        );
        let event = |kind, relative: &str| Event {
            kind,
            paths: vec![root.join(relative)],
            attrs: notify::event::EventAttributes::new(),
        };
        let read = event(EventKind::Access(AccessKind::Any), "src/lib.rs");
        assert!(!event_relevant(&root, &read, &filter));
        assert!(event_relevant(
            &root,
            &read.set_flag(notify::event::Flag::Rescan),
            &filter,
        ));
        assert!(!event_relevant(
            &root,
            &event(EventKind::Any, ".codevetra/private-state"),
            &filter,
        ));
        assert!(!event_relevant(
            &root,
            &event(EventKind::Any, "target/debug/codevetra"),
            &filter,
        ));
        assert!(!event_relevant(
            &root,
            &event(EventKind::Any, "node_modules/package/index.js"),
            &filter,
        ));
        assert!(event_relevant(
            &root,
            &event(EventKind::Any, CONFIG_RELATIVE_PATH),
            &filter,
        ));
        assert!(event_changes_config(
            &root,
            &event(EventKind::Any, CONFIG_RELATIVE_PATH)
        ));
        assert!(event_relevant(
            &root,
            &event(EventKind::Any, "src/lib.rs"),
            &filter,
        ));
        assert!(event_relevant(
            &root,
            &event(EventKind::Any, "src"),
            &filter,
        ));
    }

    #[test]
    fn invalid_debounce_values_fall_back_without_panicking() {
        assert_eq!(nonzero(0), None);
        assert_eq!(nonzero(1), Some(1));
        assert!(
            (MINIMUM_DEBOUNCE_MILLIS..=MAXIMUM_DEBOUNCE_MILLIS)
                .contains(&u64::try_from(DEFAULT_DEBOUNCE.as_millis()).unwrap_or_default())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_events_cannot_extend_debounce_past_the_hard_deadline() {
        let quiet_window = Duration::from_millis(100);
        let maximum_latency = Duration::from_millis(250);
        let (sender, mut events) = mpsc::channel(1);
        let (_cancellation_sender, mut cancellation) = watch::channel(false);
        let producer = tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if sender.send(()).await.is_err() {
                    return;
                }
            }
        });
        let started = Instant::now();

        let cancelled = debounce_events(
            &mut events,
            &mut cancellation,
            EventDebounce {
                quiet_window,
                maximum_latency,
            },
        )
        .await;

        assert!(!cancelled);
        assert_eq!(Instant::now().duration_since(started), maximum_latency);
        assert!(!producer.is_finished());
        producer.abort();
    }

    #[test]
    fn lease_contention_and_parse_churn_retry_after_more_than_five_interruptions() {
        for error in [
            ProjectError::IndexLeaseBusy,
            ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Parse,
                reason: PipelineFailureReason::SourceChangedDuringParse,
            },
        ] {
            let state = AutoSyncState::default();
            let revision = ContentDigest::from_bytes([1; 32]);
            let mut now = 1_000;
            for _ in 0..12 {
                state.record_index_failure(revision.clone(), &error.clone().into(), now);
                let status = state.failure_status();
                assert!(!status.retry_suppressed);
                assert_eq!(status.repeated_failure_attempts, 0);
                assert!(!state.automatic_attempt_allowed(&revision, now));
                let next = status
                    .next_retry_at
                    .unwrap_or_else(|| panic!("recoverable interruption schedules retry"));
                assert!((2_000..=30_000).contains(&(next - now)));
                now = next;
                assert!(state.automatic_attempt_allowed(&revision, now));
            }
        }
    }

    #[test]
    fn retention_backlog_retries_back_off_without_exhausting_the_index_circuit() {
        let state = AutoSyncState::default();
        let revision = ContentDigest::from_bytes([1; 32]);
        let mut now = 1_000;
        for expected in [30_000, 60_000, 120_000, 240_000, 480_000, 900_000, 900_000] {
            state.record_index_failure(
                revision.clone(),
                &ProjectError::IndexRetentionBacklog.into(),
                now,
            );
            let failure = state.failure_status();
            assert!(!failure.retry_suppressed);
            assert_eq!(failure.repeated_failure_attempts, 0);
            let next = failure
                .next_retry_at
                .unwrap_or_else(|| panic!("retention must retry"));
            assert_eq!(next - now, expected);
            now = next;
            assert!(state.automatic_attempt_allowed(&revision, now));
        }
    }

    #[test]
    fn recoverable_interruptions_preserve_the_persistent_retry_allowance() {
        let state = AutoSyncState::default();
        let revision = ContentDigest::from_bytes([1; 32]);
        let mut now = 1_000;
        for _ in 0..12 {
            state.record_index_failure(revision.clone(), &ProjectError::IndexLeaseBusy.into(), now);
            now = state
                .failure_status()
                .next_retry_at
                .unwrap_or_else(|| panic!("retry"));
        }
        for attempt in 1..=MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION {
            // Different persistent codes exercise the per-revision breaker independently.
            let failure_stage = if attempt % 2 == 0 {
                PipelineStage::Copy
            } else {
                PipelineStage::Reduce
            };
            state.record_index_failure(
                revision.clone(),
                &ProjectError::IndexStageFailed {
                    stage: failure_stage,
                }
                .into(),
                now,
            );
            let status = state.failure_status();
            assert_eq!(status.repeated_failure_attempts, 1);
            assert_eq!(
                status.retry_suppressed,
                attempt == MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION
            );
            if attempt < MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION {
                if attempt == 1 {
                    assert_eq!(status.next_retry_at, Some(now + 30_000));
                }
                now = status
                    .next_retry_at
                    .unwrap_or_else(|| panic!("persistent retry"));
                state.record_index_failure(
                    revision.clone(),
                    &ProjectError::SourceChangedDuringIndex.into(),
                    now,
                );
                now = state
                    .failure_status()
                    .next_retry_at
                    .unwrap_or_else(|| panic!("transient retry"));
            }
        }
        state.record_index_failure(revision.clone(), &ProjectError::IndexLeaseBusy.into(), now);
        assert!(state.failure_status().retry_suppressed);
        assert!(!state.automatic_attempt_allowed(&revision, u64::MAX));
        assert!(state.automatic_attempt_allowed(&ContentDigest::from_bytes([2; 32]), now));
    }

    #[test]
    fn source_churn_does_not_permanently_disable_automatic_sync() {
        let state = AutoSyncState::default();
        let mut now = 1_000_u64;
        for attempt in 1..=12 {
            let revision = ContentDigest::from_bytes([attempt; 32]);
            assert!(state.automatic_attempt_allowed(&revision, now));
            state.record_index_failure(
                revision.clone(),
                &ProjectError::SourceChangedDuringIndex.into(),
                now,
            );
            let status = state.failure_status();
            assert!(
                !status.retry_suppressed,
                "ordinary source edits must remain recoverable"
            );
            assert_eq!(status.repeated_failure_attempts, 0);
            now = status
                .next_retry_at
                .unwrap_or_else(|| panic!("source churn must schedule recovery"));
            assert!(state.automatic_attempt_allowed(&revision, now));
        }
    }

    #[test]
    fn unchanged_failed_revision_uses_bounded_backoff_and_new_source_resets_it() {
        let state = AutoSyncState::default();
        let first_revision = ContentDigest::from_bytes([1_u8; 32]);
        let next_revision = ContentDigest::from_bytes([2_u8; 32]);
        let mut now = 1_000_u64;

        assert!(state.automatic_attempt_allowed(&first_revision, now));
        state.record_index_failure(
            first_revision.clone(),
            &ProjectError::IndexStageFailed {
                stage: PipelineStage::Reduce,
            }
            .into(),
            now,
        );
        let first = state.failure_status();
        assert_eq!(first.last_error_code, Some("reduce_failed"));
        assert_eq!(first.last_failure_at, Some(now));
        assert_eq!(first.attempts, 1);
        assert!(!first.retry_suppressed);
        assert!(!state.automatic_attempt_allowed(&first_revision, now));
        assert_eq!(state.event_sync_route(now), EventSyncRoute::CheckFreshness);
        now = first
            .next_retry_at
            .unwrap_or_else(|| panic!("first retry deadline was missing"));
        assert!(state.automatic_attempt_allowed(&first_revision, now));

        for expected_attempts in 2..=MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION {
            state.record_index_failure(
                first_revision.clone(),
                &ProjectError::IndexStageFailed {
                    stage: PipelineStage::Copy,
                }
                .into(),
                now,
            );
            let status = state.failure_status();
            assert_eq!(status.attempts, expected_attempts);
            assert_eq!(status.last_error_code, Some("copy_failed"));
            if expected_attempts < MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION {
                now = status
                    .next_retry_at
                    .unwrap_or_else(|| panic!("retry deadline was missing"));
            }
        }
        let exhausted = state.failure_status();
        assert!(exhausted.retry_suppressed);
        assert_eq!(exhausted.next_retry_at, None);
        assert!(!state.automatic_attempt_allowed(&first_revision, u64::MAX));
        assert_eq!(state.event_sync_route(now), EventSyncRoute::CheckFreshness);
        assert!(state.automatic_attempt_allowed(&next_revision, now));

        state.record_index_success();
        assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
        assert!(state.automatic_attempt_allowed(&first_revision, now));
    }

    #[test]
    fn capacity_failures_trip_a_cross_revision_circuit_breaker() {
        let state = AutoSyncState::default();
        let now = 1_000_u64;
        let capacity_error = ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Resolve,
            reason: PipelineFailureReason::GenerationCapacityExceeded,
        };

        for attempt in 1..=MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION {
            let revision = ContentDigest::from_bytes([attempt; 32]);
            assert!(state.automatic_attempt_allowed(&revision, now));
            state.record_index_failure(revision, &capacity_error.clone().into(), now);
            let status = state.failure_status();
            assert_eq!(status.attempts, 1);
            assert_eq!(status.capacity_failure_attempts, attempt);
            assert_eq!(
                status.capacity_retry_suppressed,
                attempt == MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION
            );
        }

        let unseen_revision = ContentDigest::from_bytes([u8::MAX; 32]);
        let exhausted = state.failure_status();
        assert!(exhausted.retry_suppressed);
        assert!(exhausted.capacity_retry_suppressed);
        let last_revision =
            ContentDigest::from_bytes([MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION; 32]);
        assert_eq!(exhausted.next_retry_at, Some(now + 3_600_000));
        assert!(!state.automatic_attempt_allowed(&last_revision, now));
        assert!(!state.automatic_attempt_allowed(&unseen_revision, now));

        state.record_unknown_failure(&ProjectError::StatusFailed.into(), now);
        let status_gap = state.failure_status();
        assert_eq!(
            status_gap.capacity_failure_attempts,
            MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION
        );
        assert!(status_gap.capacity_retry_suppressed);
        assert_eq!(status_gap.next_retry_at, exhausted.next_retry_at);
        assert!(!state.automatic_attempt_allowed(&last_revision, now));
        assert!(!state.automatic_attempt_allowed(&unseen_revision, now));

        state.record_index_success();
        assert!(state.automatic_attempt_allowed(&unseen_revision, now));
        assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
    }

    #[test]
    fn repeated_index_failure_code_trips_a_cross_revision_circuit_breaker() {
        let state = AutoSyncState::default();
        let now = 1_000_u64;
        let error = ProjectError::IndexStageFailed {
            stage: PipelineStage::Copy,
        };

        for attempt in 1..=MAXIMUM_REPEATED_AUTOMATIC_FAILURES {
            let revision = ContentDigest::from_bytes([attempt; 32]);
            assert!(state.automatic_attempt_allowed(&revision, now));
            state.record_index_failure(revision, &error.clone().into(), now);
            let status = state.failure_status();
            assert_eq!(status.attempts, 1);
            assert_eq!(status.repeated_failure_attempts, attempt);
            assert_eq!(
                status.repeated_failure_retry_suppressed,
                attempt == MAXIMUM_REPEATED_AUTOMATIC_FAILURES
            );
        }

        let unseen_revision = ContentDigest::from_bytes([u8::MAX; 32]);
        let exhausted = state.failure_status();
        assert!(exhausted.retry_suppressed);
        assert!(exhausted.repeated_failure_retry_suppressed);
        assert_eq!(exhausted.next_retry_at, Some(now + 3_600_000));
        assert!(!state.automatic_attempt_allowed(&unseen_revision, now));
        assert!(state.automatic_attempt_allowed(&unseen_revision, now + 3_600_000));

        state.record_index_success();
        assert!(state.automatic_attempt_allowed(&unseen_revision, now));
        assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
    }

    #[test]
    fn status_probe_failures_do_not_break_the_repeated_index_failure_sequence() {
        let state = AutoSyncState::default();
        let now = 1_000_u64;
        let error = ProjectError::IndexStageFailed {
            stage: PipelineStage::Copy,
        };

        for attempt in 1..=MAXIMUM_REPEATED_AUTOMATIC_FAILURES {
            if attempt > 1 {
                state.record_unknown_failure(&ProjectError::StatusFailed.into(), now);
                assert_eq!(
                    state.failure_status().last_error_code,
                    Some("status_failed")
                );
            }
            state.record_index_failure(
                ContentDigest::from_bytes([attempt; 32]),
                &error.clone().into(),
                now,
            );
            assert_eq!(state.failure_status().repeated_failure_attempts, attempt);
        }
        assert!(state.failure_status().repeated_failure_retry_suppressed);
    }

    #[test]
    fn distinct_index_failure_codes_do_not_trip_the_cross_revision_circuit() {
        let state = AutoSyncState::default();
        let now = 1_000_u64;

        for attempt in 1..=MAXIMUM_REPEATED_AUTOMATIC_FAILURES.saturating_add(1) {
            let failure_stage = if attempt % 2 == 0 {
                PipelineStage::Copy
            } else {
                PipelineStage::Parse
            };
            let revision = ContentDigest::from_bytes([attempt; 32]);
            assert!(state.automatic_attempt_allowed(&revision, now));
            state.record_index_failure(
                revision,
                &ProjectError::IndexStageFailed {
                    stage: failure_stage,
                }
                .into(),
                now,
            );
            let status = state.failure_status();
            assert_eq!(status.repeated_failure_attempts, 1);
            assert!(!status.repeated_failure_retry_suppressed);
        }
    }

    #[test]
    fn unavailable_revision_failures_throttle_events_without_blocking_recovery_forever() {
        let state = AutoSyncState::default();
        let mut now = 1_000_u64;

        state.record_unknown_failure(&ProjectError::StatusFailed.into(), now);
        let first = state.failure_status();
        assert_eq!(first.last_error_code, Some("status_failed"));
        assert_eq!(first.attempts, 1);
        assert!(!first.retry_suppressed);
        assert_eq!(state.event_sync_route(now), EventSyncRoute::WaitForRetry);
        assert!(!state.reconciliation_probe_allowed(now));

        now = first
            .next_retry_at
            .unwrap_or_else(|| panic!("unknown-revision retry deadline was missing"));
        assert_eq!(state.event_sync_route(now), EventSyncRoute::CheckFreshness);
        assert!(state.reconciliation_probe_allowed(now));

        for expected_attempts in 2..=MAXIMUM_AUTOMATIC_ATTEMPTS_PER_REVISION.saturating_add(1) {
            state.record_unknown_failure(&ProjectError::StatusFailed.into(), now);
            let status = state.failure_status();
            assert_eq!(status.attempts, expected_attempts);
            assert!(!status.retry_suppressed);
            now = status
                .next_retry_at
                .unwrap_or_else(|| panic!("bounded recovery probe deadline was missing"));
        }
        assert_eq!(state.event_sync_route(now), EventSyncRoute::CheckFreshness);

        state.record_index_success();
        assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
        assert_eq!(state.event_sync_route(now), EventSyncRoute::DirectIndex);
    }

    #[test]
    fn project_error_codes_are_stage_specific_and_credential_safe() {
        let stage_codes = [
            (PipelineStage::Discover, "discover_failed"),
            (PipelineStage::Read, "read_failed"),
            (PipelineStage::Parse, "parse_failed"),
            (PipelineStage::Resolve, "resolve_failed"),
            (PipelineStage::Overlay, "overlay_failed"),
            (PipelineStage::Reduce, "reduce_failed"),
            (PipelineStage::Copy, "copy_failed"),
            (PipelineStage::RelationalMerge, "relational_merge_failed"),
            (PipelineStage::Bm25, "bm25_failed"),
            (PipelineStage::Vector, "vector_failed"),
            (PipelineStage::Publish, "publication_failed"),
        ];
        for (stage, expected) in stage_codes {
            assert_eq!(
                project_error_code(&ProjectError::IndexStageFailed { stage }),
                expected
            );
        }
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Reduce,
                reason: PipelineFailureReason::ReferenceNameTooLong,
            }),
            "reduce_reference_name_too_long"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Resolve,
                reason: PipelineFailureReason::GenerationCapacityExceeded,
            }),
            "resolve_generation_capacity_exceeded"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Resolve,
                reason: PipelineFailureReason::DeadlineExceeded,
            }),
            "resolve_deadline_exceeded"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Resolve,
                reason: PipelineFailureReason::ProgressStalled,
            }),
            "resolve_progress_stalled"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Parse,
                reason: PipelineFailureReason::GenerationCapacityExceeded,
            }),
            "parse_generation_capacity_exceeded"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Parse,
                reason: PipelineFailureReason::ExtractionNestingLimitExceeded,
            }),
            "parse_extraction_nesting_limit_exceeded"
        );
        assert_eq!(
            project_error_code(&ProjectError::IndexStageFailedWithReason {
                stage: PipelineStage::Parse,
                reason: PipelineFailureReason::ExtractionOutputLimitExceeded,
            }),
            "parse_extraction_output_limit_exceeded"
        );

        let error_codes = [
            (
                ProjectError::BeginGenerationFailed,
                "generation_start_failed",
            ),
            (ProjectError::SourceScanFailed, "source_scan_failed"),
            (ProjectError::StatusFailed, "status_failed"),
            (ProjectError::IndexLeaseFailed, "lease_failed"),
            (ProjectError::IndexPublicationFailed, "publication_failed"),
            (ProjectError::IndexCleanupFailed, "index_cleanup_failed"),
            (ProjectError::ScipOverlayInvalid, "scip_overlay_invalid"),
            (ProjectError::RequestCancelled, "request_cancelled"),
            (ProjectError::InvalidOptions, "index_failed"),
        ];
        for (error, expected) in error_codes {
            assert_eq!(project_error_code(&error), expected);
        }
    }

    #[test]
    fn recovery_preserves_bounded_failure_history_and_clears_retry_state() {
        let state = AutoSyncState::default();
        for timestamp in 1..=20 {
            state.record_unknown_failure(&ProjectError::StatusFailed.into(), timestamp);
            state.record_index_success();
            assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
        }
        let history = state.recent_failures();
        assert_eq!(history.len(), 16);
        assert_eq!(history.first().map(|event| event.at), Some(5));
        assert_eq!(history.last().map(|event| event.at), Some(20));
        assert!(history.iter().all(|event| event.code == "status_failed"));
        assert_eq!(state.errors.load(Ordering::Acquire), 20);
    }

    #[test]
    fn a_failed_cleanup_is_reported_beside_the_latest_failure_code_only() {
        let state = AutoSyncState::default();
        let revision = ContentDigest::from_bytes([1; 32]);
        state.record_index_failure(
            revision.clone(),
            &IndexFailure::from(ProjectError::IndexLeaseBusy).with_failed_cleanup(),
            1_000,
        );
        let failed = state.failure_status();
        assert_eq!(failed.last_error_code, Some("lease_busy"));
        assert_eq!(
            failed.last_cleanup_failure_code,
            Some("index_cleanup_failed")
        );
        // The cleanup detail does not change the retry policy of its primary.
        assert!(failed.next_retry_at.is_some());
        assert_eq!(failed.repeated_failure_attempts, 0);
        let wire = serde_json::to_value(AutoSyncStatus {
            last_error_code: failed.last_error_code,
            last_cleanup_failure_code: failed.last_cleanup_failure_code,
            ..AutoSyncStatus::default()
        })
        .unwrap_or_else(|error| panic!("auto-sync status did not serialize: {error}"));
        assert_eq!(wire["lastErrorCode"], "lease_busy");
        assert_eq!(wire["lastCleanupFailureCode"], "index_cleanup_failed");

        // A later failure whose cleanup completed describes only itself.
        state.record_index_failure(revision, &ProjectError::IndexLeaseBusy.into(), 2_000);
        assert_eq!(state.failure_status().last_cleanup_failure_code, None);
        let wire = serde_json::to_value(AutoSyncStatus::default())
            .unwrap_or_else(|error| panic!("auto-sync status did not serialize: {error}"));
        assert!(wire.get("lastCleanupFailureCode").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn native_watcher_debounces_an_edit_and_publishes_a_fresh_generation() {
        let project = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let source = project.path().join("service.rs");
        std::fs::write(&source, "pub fn value() -> u32 { 1 }\n")
            .unwrap_or_else(|error| panic!("watcher fixture failed: {error}"));
        let runtime = Arc::new(
            ProjectRuntime::open(project.path())
                .await
                .unwrap_or_else(|error| panic!("watcher runtime failed: {error}")),
        );
        let first = runtime
            .index(IndexOptions::default().with_history_refresh(false))
            .await
            .unwrap_or_else(|error| panic!("watcher initial index failed: {error}"));
        let watcher = ProjectAutoSync::start(runtime.clone(), true)
            .unwrap_or_else(|error| panic!("watcher start failed: {error}"));
        std::fs::write(&source, "pub fn value() -> u32 { 2 }\n")
            .unwrap_or_else(|error| panic!("watcher edit failed: {error}"));
        let refreshed = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let status = runtime
                    .status()
                    .await
                    .unwrap_or_else(|error| panic!("watcher status failed: {error}"));
                if status.fresh
                    && status.snapshot.as_ref().and_then(|snapshot| {
                        snapshot
                            .current
                            .as_ref()
                            .map(|current| current.generation_id.clone())
                    }) != Some(first.generation_id.clone())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(
            refreshed.is_ok(),
            "watcher did not refresh within its bound"
        );
        let watcher_status = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let status = watcher.status();
                if status.publications > 0 || status.noops > 0 || status.errors > 0 {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("watcher did not record its terminal outcome within its bound"));
        assert!(watcher_status.active);
        assert!(watcher_status.events >= 1 || watcher_status.reconciliations >= 1);
        assert!(watcher_status.sync_attempts >= 1);
        assert!(
            watcher_status.publications >= 1,
            "watcher did not record its publication: {watcher_status:?}"
        );
        assert_eq!(watcher_status.errors, 0);
        watcher.shutdown().await;
        runtime
            .shutdown()
            .await
            .unwrap_or_else(|error| panic!("native runtime close: {error}"));
    }
}

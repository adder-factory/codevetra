use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use thiserror::Error;
use tokio::{
    sync::{RwLock, watch},
    time::Instant,
};

/// Source-free transitions emitted by a supervised native index operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeIndexPhase {
    /// Contending for host publication capacity.
    Waiting,
    /// Admitted and observing the source manifest.
    Preparation,
    /// The named pipeline stage is starting.
    Stage(PipelineStage),
    /// Native work has been drained.
    Finished,
}

/// Optional host diagnostics. A transition is delivered before its work starts.
pub trait NativeIndexObserver: Send + Sync {
    /// Count edit-interrupted reads only after a complete retry has succeeded.
    fn recovered_reads(&self, _count: u64) {}

    /// Record one bounded transition without access to source or paths.
    fn observe(
        &self,
        phase: NativeIndexPhase,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Ordered stages in the v2 indexing and publication pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineStage {
    /// Discover normalized project paths.
    Discover,
    /// Read and hash bounded source bytes.
    Read,
    /// Parse and extract file-local structural facts.
    Parse,
    /// Resolve cross-file symbols and references.
    Resolve,
    /// Reconcile an optional persistent SCIP per-file overlay.
    Overlay,
    /// Canonically reduce unordered worker facts.
    Reduce,
    /// Prepare the validated logical generation for durable storage.
    Copy,
    /// Build relational/derived graph state.
    RelationalMerge,
    /// Maintain the `ParadeDB` BM25 index.
    Bm25,
    /// Generate and persist model-scoped vectors.
    Vector,
    /// Atomically publish the completed generation.
    Publish,
}

/// Every stage in its exact pipeline order.
const PIPELINE_STAGES: [PipelineStage; 11] = [
    PipelineStage::Discover,
    PipelineStage::Read,
    PipelineStage::Parse,
    PipelineStage::Resolve,
    PipelineStage::Overlay,
    PipelineStage::Reduce,
    PipelineStage::Copy,
    PipelineStage::RelationalMerge,
    PipelineStage::Bm25,
    PipelineStage::Vector,
    PipelineStage::Publish,
];

impl PipelineStage {
    /// Position in [`PIPELINE_STAGES`], used for lock-free stage observation.
    const fn position(self) -> u8 {
        self as u8
    }

    const fn at(position: u8) -> Option<Self> {
        let index = position as usize;
        if index < PIPELINE_STAGES.len() {
            Some(PIPELINE_STAGES[index])
        } else {
            None
        }
    }

    /// Stable credential-safe stage name used by CLI and MCP diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discover => "discover",
            Self::Read => "read",
            Self::Parse => "parse",
            Self::Resolve => "resolve",
            Self::Overlay => "overlay",
            Self::Reduce => "reduce",
            Self::Copy => "copy",
            Self::RelationalMerge => "relational_merge",
            Self::Bm25 => "bm25",
            Self::Vector => "vector",
            Self::Publish => "publish",
        }
    }
}

impl std::fmt::Display for PipelineStage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Exact monotonic wall time spent in one supervisor stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PipelineStageTiming {
    stage: PipelineStage,
    elapsed_millis: u64,
}

impl PipelineStageTiming {
    /// Timed native pipeline/publication stage.
    #[must_use]
    pub const fn stage(self) -> PipelineStage {
        self.stage
    }

    /// Saturating monotonic duration for this stage.
    #[must_use]
    pub const fn elapsed_millis(self) -> u64 {
        self.elapsed_millis
    }
}

/// Observable lifecycle for one one-shot supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorState {
    /// Constructed but not yet holding a lease.
    Queued,
    /// Lease-owned work is running and making bounded progress.
    Active,
    /// Cancellation was signalled; the work is inside its grace period or,
    /// past it, still finishing a synchronous section before cleanup.
    Cancelling,
    /// Progress stalled or cooperative cancellation exceeded its grace period.
    Wedged,
    /// Work published successfully and released its exact lease token.
    Completed,
    /// Acquisition, work, durable cleanup, or release failed.
    Failed,
    /// Work cancelled cooperatively and owned cleanup completed.
    Cancelled,
}

/// Stable reason the supervisor asked work to stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationReason {
    /// A local caller explicitly requested cancellation.
    Requested,
    /// The whole-operation deadline elapsed.
    OperationDeadline,
    /// No stage or counter progress arrived before its deadline.
    ProgressStalled,
    /// PostgreSQL rejected the exact lease token after takeover/expiry.
    LeaseLost,
    /// A heartbeat request failed or exceeded its database deadline.
    LeaseHeartbeatFailed,
}

/// Immutable status packet suitable for future CLI/MCP diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SupervisorStatus {
    state: SupervisorState,
    stage: Option<PipelineStage>,
    completed_items: u64,
    completed_bytes: u64,
    heartbeat_count: u64,
    progress_idle_millis: u64,
    cancellation_reason: Option<CancellationReason>,
    grace_exceeded: bool,
    stage_timings: Vec<PipelineStageTiming>,
    total_elapsed_millis: u64,
    work_units: u64,
}

impl SupervisorStatus {
    /// Current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> SupervisorState {
        self.state
    }

    /// Current or most recently entered pipeline stage.
    #[must_use]
    pub const fn stage(&self) -> Option<PipelineStage> {
        self.stage
    }

    /// Monotonic completed-item counter.
    #[must_use]
    pub const fn completed_items(&self) -> u64 {
        self.completed_items
    }

    /// Monotonic completed-byte counter.
    #[must_use]
    pub const fn completed_bytes(&self) -> u64 {
        self.completed_bytes
    }

    /// Successful database-side ownership renewals.
    #[must_use]
    pub const fn heartbeat_count(&self) -> u64 {
        self.heartbeat_count
    }

    /// Milliseconds since the latest stage/counter progress update.
    #[must_use]
    pub const fn progress_idle_millis(&self) -> u64 {
        self.progress_idle_millis
    }

    /// Cancellation cause when cancellation has started or completed.
    #[must_use]
    pub const fn cancellation_reason(&self) -> Option<CancellationReason> {
        self.cancellation_reason
    }

    /// Whether work ignored cancellation beyond the configured grace period.
    #[must_use]
    pub const fn grace_exceeded(&self) -> bool {
        self.grace_exceeded
    }

    /// Completed stage durations in exact pipeline order.
    #[must_use]
    pub fn stage_timings(&self) -> &[PipelineStageTiming] {
        &self.stage_timings
    }

    /// Monotonic wall time since this supervisor became active.
    #[must_use]
    pub const fn total_elapsed_millis(&self) -> u64 {
        self.total_elapsed_millis
    }

    /// Completed units of work inside long stage items, such as files whose
    /// references were resolved. Like items and bytes, it only increases.
    #[must_use]
    pub const fn work_units(&self) -> u64 {
        self.work_units
    }
}

/// Lock-free record of genuine progress for the no-progress watchdog.
///
/// The watchdog shares a task with pipeline work, so it must never await the
/// progress record lock (see [`SharedProgress`]). Stage entries, completed
/// items or bytes, and completed work units each advance `events`.
#[derive(Default)]
struct ProgressPulse {
    events: AtomicU64,
    /// Current stage position plus one, or zero before the first stage.
    stage: AtomicU8,
    work_units: AtomicU64,
}

/// One lock-free observation of genuine progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProgressMark {
    events: u64,
    stage: Option<PipelineStage>,
}

/// Reports completed units of work from inside one long stage item.
///
/// A unit is finished work, such as one source file whose references were
/// resolved; a liveness probe or a cancellation poll is not progress.
#[derive(Clone)]
pub struct WorkProgress {
    pulse: Arc<ProgressPulse>,
}

impl WorkProgress {
    /// A reporter no watchdog observes, for work outside a supervised stage.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        Self {
            pulse: Arc::default(),
        }
    }

    /// Record `units` newly completed units of work.
    pub fn completed(&self, units: u64) {
        if units == 0 {
            return;
        }
        self.pulse.work_units.fetch_add(units, Ordering::Relaxed);
        self.pulse.events.fetch_add(1, Ordering::Release);
    }
}

/// Decides that a stage stalled after a bounded time without genuine progress.
///
/// It is a pure function of observed progress marks and their observation
/// times, so the bound is testable without a clock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StallWatchdog {
    timeout: Duration,
    last: ProgressMark,
    since: Instant,
}

impl StallWatchdog {
    pub(crate) const fn new(timeout: Duration, mark: ProgressMark, now: Instant) -> Self {
        Self {
            timeout,
            last: mark,
            since: now,
        }
    }

    /// Observe progress at `now`. Returns the stalled stage once no progress
    /// arrived for the whole timeout while a stage was running.
    pub(crate) fn observe(&mut self, mark: ProgressMark, now: Instant) -> Option<PipelineStage> {
        if mark.events != self.last.events {
            self.last = mark;
            self.since = now;
            return None;
        }
        let stage = mark.stage?;
        (now.saturating_duration_since(self.since) >= self.timeout).then_some(stage)
    }
}

struct ProgressRecord {
    status: SupervisorStatus,
    last_progress: Instant,
    started: bool,
    operation_started: Option<Instant>,
    stage_started: Option<Instant>,
}

/// Supervisor progress shared by pipeline work, the monitor, and status readers.
///
/// The record sits behind Tokio's fair `RwLock`: a pending write acquisition
/// already owns permits, and later readers queue behind it. A task must never
/// await this lock while one of its own suspended futures (for example pipeline
/// work polled inline in a `select!`) holds a pending acquisition, or the two
/// deadlock and every status reader blocks behind them. The supervisor therefore
/// drives pipeline work on its own task.
#[derive(Clone)]
pub(crate) struct SharedProgress {
    pub(crate) observer: Option<Arc<dyn NativeIndexObserver>>,
    record: Arc<RwLock<ProgressRecord>>,
    pulse: Arc<ProgressPulse>,
}

impl SharedProgress {
    pub(crate) fn new() -> Self {
        Self {
            observer: None,
            record: Arc::new(RwLock::new(ProgressRecord {
                status: SupervisorStatus {
                    state: SupervisorState::Queued,
                    stage: None,
                    completed_items: 0,
                    completed_bytes: 0,
                    heartbeat_count: 0,
                    progress_idle_millis: 0,
                    cancellation_reason: None,
                    grace_exceeded: false,
                    stage_timings: Vec::new(),
                    total_elapsed_millis: 0,
                    work_units: 0,
                },
                last_progress: Instant::now(),
                started: false,
                operation_started: None,
                stage_started: None,
            })),
            pulse: Arc::default(),
        }
    }

    /// Lock-free mark of the latest genuine progress.
    pub(crate) fn mark(&self) -> ProgressMark {
        let events = self.pulse.events.load(Ordering::Acquire);
        let stage = self
            .pulse
            .stage
            .load(Ordering::Acquire)
            .checked_sub(1)
            .and_then(PipelineStage::at);
        ProgressMark { events, stage }
    }

    /// Reporter for completed work inside long stage items.
    pub(crate) fn work(&self) -> WorkProgress {
        WorkProgress {
            pulse: Arc::clone(&self.pulse),
        }
    }

    pub(crate) async fn reserve(&self) -> bool {
        let mut record = self.record.write().await;
        if record.started {
            false
        } else {
            record.started = true;
            true
        }
    }

    pub(crate) async fn status(&self) -> SupervisorStatus {
        let record = self.record.read().await;
        let mut status = record.status.clone();
        status.progress_idle_millis = millis(record.last_progress.elapsed());
        status.work_units = self.pulse.work_units.load(Ordering::Relaxed);
        if let Some(started) = record.operation_started {
            status.total_elapsed_millis = millis(started.elapsed());
        }
        if let (Some(stage), Some(started)) = (status.stage, record.stage_started) {
            push_or_extend_stage_timing(&mut status.stage_timings, stage, started.elapsed());
        }
        status
    }

    pub(crate) async fn mark_active(&self) {
        let mut record = self.record.write().await;
        let now = Instant::now();
        record.status.state = SupervisorState::Active;
        record.status.stage_timings.clear();
        record.status.total_elapsed_millis = 0;
        record.operation_started = Some(now);
        record.stage_started = None;
        record.last_progress = now;
    }

    pub(crate) async fn mark_completed(&self) {
        let mut record = self.record.write().await;
        finalize_timing(&mut record);
        record.status.state = SupervisorState::Completed;
        record.status.cancellation_reason = None;
        record.status.grace_exceeded = false;
    }

    pub(crate) async fn mark_failed(&self) {
        let mut record = self.record.write().await;
        finalize_timing(&mut record);
        record.status.state = SupervisorState::Failed;
    }

    pub(crate) async fn mark_cancelled(&self, reason: CancellationReason, grace_exceeded: bool) {
        let mut record = self.record.write().await;
        finalize_timing(&mut record);
        record.status.state = if reason == CancellationReason::ProgressStalled || grace_exceeded {
            SupervisorState::Wedged
        } else {
            SupervisorState::Cancelled
        };
        record.status.cancellation_reason = Some(reason);
        record.status.grace_exceeded = grace_exceeded;
    }

    pub(crate) async fn begin_stage(&self, stage: PipelineStage) -> Result<(), ProgressError> {
        let mut record = self.record.write().await;
        if record.status.state != SupervisorState::Active {
            return Err(ProgressError::NotActive);
        }
        if record.status.stage.is_some_and(|current| stage <= current) {
            return Err(ProgressError::StageRegression);
        }
        finalize_current_stage(&mut record);
        record.status.stage = Some(stage);
        let now = Instant::now();
        record.stage_started = Some(now);
        record.last_progress = now;
        self.pulse
            .stage
            .store(stage.position().saturating_add(1), Ordering::Release);
        self.pulse.events.fetch_add(1, Ordering::Release);
        drop(record);
        if let Some(observer) = &self.observer {
            observer.observe(NativeIndexPhase::Stage(stage)).await;
        }
        Ok(())
    }

    pub(crate) async fn advance(&self, items: u64, bytes: u64) -> Result<(), ProgressError> {
        if items == 0 && bytes == 0 {
            return Err(ProgressError::EmptyIncrement);
        }
        let mut record = self.record.write().await;
        if record.status.state != SupervisorState::Active {
            return Err(ProgressError::NotActive);
        }
        record.status.completed_items = record
            .status
            .completed_items
            .checked_add(items)
            .ok_or(ProgressError::CounterOverflow)?;
        record.status.completed_bytes = record
            .status
            .completed_bytes
            .checked_add(bytes)
            .ok_or(ProgressError::CounterOverflow)?;
        record.last_progress = Instant::now();
        self.pulse.events.fetch_add(1, Ordering::Release);
        Ok(())
    }
}

fn finalize_current_stage(record: &mut ProgressRecord) {
    if let (Some(stage), Some(started)) = (record.status.stage, record.stage_started.take()) {
        push_or_extend_stage_timing(&mut record.status.stage_timings, stage, started.elapsed());
    }
}

fn finalize_timing(record: &mut ProgressRecord) {
    finalize_current_stage(record);
    if let Some(started) = record.operation_started.take() {
        record.status.total_elapsed_millis = millis(started.elapsed());
    }
}

fn push_or_extend_stage_timing(
    timings: &mut Vec<PipelineStageTiming>,
    stage: PipelineStage,
    elapsed: Duration,
) {
    let elapsed_millis = millis(elapsed);
    if let Some(existing) = timings.last_mut().filter(|timing| timing.stage == stage) {
        existing.elapsed_millis = existing.elapsed_millis.saturating_add(elapsed_millis);
    } else {
        timings.push(PipelineStageTiming {
            stage,
            elapsed_millis,
        });
    }
}

/// Controlled progress reporting surface passed to pipeline work.
#[derive(Clone)]
pub struct ProgressReporter {
    shared: SharedProgress,
}

impl ProgressReporter {
    /// Enter the next strictly ordered stage and reset the progress watchdog.
    /// # Errors
    ///
    /// Returns an error if `stage` is supervisor-owned, progress is inactive,
    /// or the requested stage repeats/regresses the current stage.
    pub async fn begin_stage(&self, stage: PipelineStage) -> Result<(), ProgressError> {
        if stage == PipelineStage::Publish {
            return Err(ProgressError::SupervisorOwnedStage);
        }
        self.shared.begin_stage(stage).await
    }

    /// Add nonzero monotonic item/byte progress and reset the watchdog.
    /// # Errors
    ///
    /// Returns an error if both increments are zero, progress is inactive, or
    /// monotonic item/byte counters overflow.
    pub async fn advance(&self, items: u64, bytes: u64) -> Result<(), ProgressError> {
        self.shared.advance(items, bytes).await
    }
}

/// Cooperative cancellation receiver inherited by every pipeline stage.
#[derive(Clone)]
pub struct CancellationSignal {
    receiver: watch::Receiver<bool>,
}

impl CancellationSignal {
    /// Whether cancellation has already been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }

    /// Wait until cancellation is requested or the supervisor is dropped.
    pub async fn cancelled(&mut self) {
        while !*self.receiver.borrow_and_update() {
            if self.receiver.changed().await.is_err() {
                return;
            }
        }
    }
}

/// Invalid or non-monotonic pipeline progress.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum ProgressError {
    /// Work tried to report outside the active state.
    #[error("CodeVetra indexing progress is not active")]
    NotActive,
    /// Work re-entered the same or an earlier ordered stage.
    #[error("CodeVetra indexing stage progress must be strictly monotonic")]
    StageRegression,
    /// A zero/zero update cannot prove useful work.
    #[error("CodeVetra indexing progress increment must be nonzero")]
    EmptyIncrement,
    /// Monotonic counters exceeded their durable representation.
    #[error("CodeVetra indexing progress counter overflowed")]
    CounterOverflow,
    /// Publication is an exact-token database transition owned only by the supervisor.
    #[error("CodeVetra publication progress is owned by the indexer supervisor")]
    SupervisorOwnedStage,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
pub(crate) async fn hold_progress_write_for_test(
    shared: SharedProgress,
    entered: tokio::sync::oneshot::Sender<()>,
    mut release: watch::Receiver<bool>,
) {
    let _guard = shared.record.write().await;
    let _ = entered.send(());
    while !*release.borrow_and_update() {
        if release.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_stage_names_are_stable_and_display_safe() {
        let expected = [
            (PipelineStage::Discover, "discover"),
            (PipelineStage::Read, "read"),
            (PipelineStage::Parse, "parse"),
            (PipelineStage::Resolve, "resolve"),
            (PipelineStage::Overlay, "overlay"),
            (PipelineStage::Reduce, "reduce"),
            (PipelineStage::Copy, "copy"),
            (PipelineStage::RelationalMerge, "relational_merge"),
            (PipelineStage::Bm25, "bm25"),
            (PipelineStage::Vector, "vector"),
            (PipelineStage::Publish, "publish"),
        ];

        for (stage, name) in expected {
            assert_eq!(stage.as_str(), name);
            assert_eq!(stage.to_string(), name);
        }
    }

    #[test]
    fn every_stage_round_trips_through_its_lock_free_position() {
        for stage in PIPELINE_STAGES {
            assert_eq!(PipelineStage::at(stage.position()), Some(stage));
        }
        assert_eq!(PipelineStage::at(11), None);
    }

    const STALL: Duration = Duration::from_mins(10);

    fn mark(events: u64, stage: Option<PipelineStage>) -> ProgressMark {
        ProgressMark { events, stage }
    }

    /// The watchdog is a pure function of observed marks and times.
    #[test]
    fn a_stage_without_progress_stalls_exactly_at_the_timeout() {
        let start = Instant::now();
        let running = mark(1, Some(PipelineStage::Resolve));
        let mut watchdog = StallWatchdog::new(STALL, running, start);
        let just_before = start + STALL - Duration::from_millis(1);
        assert_eq!(watchdog.observe(running, just_before), None);
        assert_eq!(
            watchdog.observe(running, start + STALL),
            Some(PipelineStage::Resolve)
        );
    }

    #[test]
    fn genuine_progress_restarts_the_window_and_no_stage_never_stalls() {
        let start = Instant::now();
        let mut events = 1;
        let mut watchdog =
            StallWatchdog::new(STALL, mark(events, Some(PipelineStage::Parse)), start);
        // Progress every nine minutes keeps a stage alive for an hour.
        let step = Duration::from_mins(9);
        let mut now = start;
        for _ in 0..7 {
            now += step;
            events += 1;
            let progressed = mark(events, Some(PipelineStage::Parse));
            assert_eq!(watchdog.observe(progressed, now), None);
        }
        let idle = mark(events, Some(PipelineStage::Parse));
        assert_eq!(watchdog.observe(idle, now + step), None);
        assert_eq!(
            watchdog.observe(idle, now + STALL),
            Some(PipelineStage::Parse)
        );
        // Before the first stage there is nothing to stall.
        let mut idle_start = StallWatchdog::new(STALL, mark(0, None), start);
        assert_eq!(idle_start.observe(mark(0, None), start + STALL * 6), None);
    }

    /// Work units, items and stage entries all count as progress; a status
    /// read does not.
    #[tokio::test]
    async fn work_units_items_and_stages_advance_the_mark() {
        let shared = SharedProgress::new();
        assert!(shared.reserve().await);
        shared.mark_active().await;
        let initial = shared.mark();
        assert_eq!(initial.stage, None);
        shared
            .begin_stage(PipelineStage::Resolve)
            .await
            .unwrap_or_else(|error| panic!("stage entry failed: {error}"));
        let entered = shared.mark();
        assert_ne!(entered, initial);
        assert_eq!(entered.stage, Some(PipelineStage::Resolve));
        let _ = shared.status().await;
        assert_eq!(shared.mark(), entered);
        shared.work().completed(0);
        assert_eq!(shared.mark(), entered);
        shared.work().completed(3);
        let worked = shared.mark();
        assert_ne!(worked, entered);
        assert_eq!(shared.status().await.work_units(), 3);
        shared
            .advance(1, 0)
            .await
            .unwrap_or_else(|error| panic!("item progress failed: {error}"));
        assert_ne!(shared.mark(), worked);
    }

    #[tokio::test]
    async fn progress_is_one_shot_ordered_and_monotonic() {
        let shared = SharedProgress::new();
        assert!(shared.reserve().await);
        assert!(!shared.reserve().await);
        shared.mark_active().await;
        let reporter = ProgressReporter {
            shared: shared.clone(),
        };
        assert!(reporter.begin_stage(PipelineStage::Read).await.is_ok());
        assert_eq!(
            reporter.begin_stage(PipelineStage::Publish).await,
            Err(ProgressError::SupervisorOwnedStage)
        );
        assert_eq!(
            reporter.begin_stage(PipelineStage::Discover).await,
            Err(ProgressError::StageRegression)
        );
        assert_eq!(
            reporter.advance(0, 0).await,
            Err(ProgressError::EmptyIncrement)
        );
        assert!(reporter.advance(2, 128).await.is_ok());
        let status = shared.status().await;
        assert_eq!(status.stage(), Some(PipelineStage::Read));
        assert_eq!(status.completed_items(), 2);
        assert_eq!(status.completed_bytes(), 128);
    }
}

//! Opt-in semantic coverage catch-up that follows automatic synchronization.
//!
//! Hybrid retrieval uses semantic evidence only while every current document
//! has a vector for the configured model. A project opts in by running one
//! explicit embedding sweep, which registers that model. After each
//! successful automatic sync this follower runs one bounded catch-up that
//! sends only the documents lacking vectors; unchanged documents keep their
//! content-addressed vectors. It runs beside the watcher in the same
//! supervised task, never holds the index writer lease and never delays a
//! publication. Its failures and backoff are recorded apart from index
//! failures, so a failed catch-up never fails or retries a sync.

use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use codevetra_agent::{AutomaticEmbeddingOutcome, ProjectCancellation, ProjectError};
use codevetra_db::{NativeDatabase, rocks::StorageRequest};
use serde::Serialize;
use tokio::sync::{Notify, watch};

use super::{AutoSyncState, SyncProject, retry_interval, unix_millis};

/// The ceiling of an explicit `embed` admin job; storage calls keep their own bounds.
const EMBEDDING_OPERATION_TIMEOUT: Duration = Duration::from_mins(5);
/// Requests closer together than this share one catch-up.
const EMBEDDING_QUIET_WINDOW: Duration = Duration::from_secs(1);
/// A continuous burst of requests still starts its catch-up within this bound.
const EMBEDDING_MAXIMUM_SETTLE: Duration = Duration::from_secs(10);
/// Consecutive failures retried without a new request; later ones wait for the next sync.
const MAXIMUM_SCHEDULED_EMBEDDING_RETRIES: u64 = 5;
const EMBEDDING_DEADLINE_CODE: &str = "embedding_deadline_exceeded";

/// Coalesced catch-up requests and their privacy-safe outcome counters.
#[derive(Default)]
pub(super) struct EmbeddingFollower {
    requested: Notify,
    activity: watch::Sender<Activity>,
    /// Finished checks, including those that found nothing to send.
    checks: AtomicU64,
    status: RwLock<AutoSyncEmbeddingStatus>,
}

// The graph pointer can advance before sync returns and enqueues its sweep.
// Cover that interval as well as requests received during an active sweep.
#[derive(Default)]
struct Activity {
    synchronizing: bool,
    catch_up: CatchUp,
}

#[derive(Default, PartialEq, Eq)]
enum CatchUp {
    #[default]
    Idle,
    Queued,
    Running,
}

/// Opt-in embedding catch-up health, independent from index failures and retries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutoSyncEmbeddingStatus {
    /// Automatic sweeps run for a model this project already opted into.
    pub embedding_attempts: u64,
    /// Consecutive failed automatic sweeps; a completed catch-up clears it.
    pub embedding_failures: u64,
    /// Unix-millisecond time of the next scheduled retry after a failure.
    pub next_embedding_at: Option<u64>,
    /// Stable code of the latest failed automatic sweep, retained after recovery.
    pub last_embedding_error_code: Option<&'static str>,
    /// Safe underlying class, including failed status reads before a sweep.
    pub last_embedding_error_class: Option<&'static str>,
    /// Documents the latest successful automatic sweep sent to the endpoint.
    pub last_embedding_endpoint_documents: Option<u64>,
}

/// One bounded attempt's terminal state.
#[derive(Debug, PartialEq, Eq)]
enum Attempt {
    Outcome(AutomaticEmbeddingOutcome),
    Failed(super::AutoSyncFailureEvent),
    Stopped,
}

impl EmbeddingFollower {
    /// Ask for one catch-up. Requests made before it starts share it, and
    /// requests made while it runs share exactly one follow-up.
    pub(super) fn request(&self) {
        self.activity
            .send_modify(|activity| activity.catch_up = CatchUp::Queued);
        self.requested.notify_one();
    }

    pub(super) fn synchronizing(&self, active: bool) {
        self.activity
            .send_modify(|activity| activity.synchronizing = active);
    }

    pub(super) fn settled(&self) -> impl Future<Output = ()> + use<> {
        let mut activity = self.activity.subscribe();
        async move {
            let _ = activity
                .wait_for(|state| !state.synchronizing && state.catch_up == CatchUp::Idle)
                .await;
        }
    }

    fn finished(&self) {
        let retry = self.status().next_embedding_at.is_some();
        self.activity.send_modify(|activity| {
            if activity.catch_up == CatchUp::Running {
                activity.catch_up = if retry {
                    CatchUp::Queued
                } else {
                    CatchUp::Idle
                };
            }
        });
    }

    pub(super) fn status(&self) -> AutoSyncEmbeddingStatus {
        self.status
            .read()
            .map_or_else(|_| AutoSyncEmbeddingStatus::default(), |status| *status)
    }

    #[cfg(test)]
    pub(super) fn checks(&self) -> u64 {
        self.checks.load(Ordering::Acquire)
    }

    fn update(&self, change: impl FnOnce(&mut AutoSyncEmbeddingStatus)) {
        if let Ok(mut status) = self.status.write() {
            change(&mut status);
        }
    }

    pub(super) fn record_outcome(&self, outcome: &AutomaticEmbeddingOutcome) {
        self.update(|status| match outcome {
            AutomaticEmbeddingOutcome::NotConfigured
            | AutomaticEmbeddingOutcome::NotOptedIn
            | AutomaticEmbeddingOutcome::Complete => {
                status.embedding_failures = 0;
                status.next_embedding_at = None;
            }
            AutomaticEmbeddingOutcome::Embedded(report) => {
                status.embedding_attempts = status.embedding_attempts.saturating_add(1);
                status.embedding_failures = 0;
                status.next_embedding_at = None;
                status.last_embedding_endpoint_documents = Some(report.endpoint_documents());
            }
            // A newer generation is requested again at once; not a failure.
            AutomaticEmbeddingOutcome::Superseded => {
                status.embedding_attempts = status.embedding_attempts.saturating_add(1);
                status.next_embedding_at = None;
            }
        });
    }

    pub(super) fn record_failure(&self, code: &'static str, class: &'static str, now: u64) {
        self.update(|status| {
            status.embedding_attempts = status.embedding_attempts.saturating_add(1);
            status.embedding_failures = status.embedding_failures.saturating_add(1);
            status.last_embedding_error_code = Some(code);
            status.last_embedding_error_class = Some(class);
            status.next_embedding_at =
                (status.embedding_failures < MAXIMUM_SCHEDULED_EMBEDDING_RETRIES).then(|| {
                    let failures = u8::try_from(status.embedding_failures).unwrap_or(u8::MAX);
                    let delay =
                        u64::try_from(retry_interval(failures).as_millis()).unwrap_or(u64::MAX);
                    now.saturating_add(delay)
                });
        });
    }
}

/// Run catch-ups for requests until the watcher stops. Never returns earlier.
pub(super) async fn follow_synchronization<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    state: &AutoSyncState,
    mut cancellation: watch::Receiver<bool>,
) {
    let follower = &state.embedding;
    loop {
        let retry_at = follower.status().next_embedding_at;
        tokio::select! {
            biased;
            () = stopped(&mut cancellation) => return,
            () = follower.requested.notified() => {}
            () = tokio::time::sleep(delay_until(retry_at.unwrap_or(0))), if retry_at.is_some() => {}
        }
        // A request that arrives during failure backoff waits for the scheduled retry.
        if let Some(retry_at) = follower.status().next_embedding_at {
            tokio::select! {
                biased;
                () = stopped(&mut cancellation) => return,
                () = tokio::time::sleep(delay_until(retry_at)) => {}
            }
        }
        // A headless watcher does not park between a sync and its catch-up.
        let work = state
            .watch_policy
            .as_ref()
            .map(crate::watch_policy::WatchPolicy::working);
        if settle(follower, &mut cancellation).await {
            return;
        }
        follower
            .activity
            .send_modify(|activity| activity.catch_up = CatchUp::Running);
        let result = attempt(runtime, &mut cancellation).await;
        drop(work);
        match result {
            Attempt::Stopped => return,
            Attempt::Outcome(outcome) => {
                follower.record_outcome(&outcome);
                if outcome == AutomaticEmbeddingOutcome::Superseded {
                    follower.request();
                }
            }
            Attempt::Failed(event) => {
                follower.record_failure(event.code, event.error_class, event.at);
                crate::watch_policy::warn(state.watch_policy.as_ref(), "embedding_failure", &event)
                    .await;
            }
        }
        follower.finished();
        follower.checks.fetch_add(1, Ordering::AcqRel);
    }
}

/// Absorb requests until they pause. Returns `true` when the watcher stopped.
async fn settle(follower: &EmbeddingFollower, cancellation: &mut watch::Receiver<bool>) -> bool {
    let maximum = tokio::time::sleep(EMBEDDING_MAXIMUM_SETTLE);
    tokio::pin!(maximum);
    loop {
        tokio::select! {
            biased;
            () = stopped(cancellation) => return true,
            () = &mut maximum => return false,
            () = tokio::time::sleep(EMBEDDING_QUIET_WINDOW) => return false,
            () = follower.requested.notified() => {}
        }
    }
}

/// One sweep under the explicit job's operation ceiling. Shutdown and the
/// deadline both cancel cooperatively and wait for admitted work to drain.
async fn attempt<Project: SyncProject + ?Sized>(
    runtime: &Arc<Project>,
    cancellation: &mut watch::Receiver<bool>,
) -> Attempt {
    let Ok(control) = StorageRequest::operation(EMBEDDING_OPERATION_TIMEOUT) else {
        return classify(Err(ProjectError::InvalidOptions));
    };
    let sweep = ProjectCancellation::new();
    let operation = NativeDatabase::with_request(
        control.clone(),
        runtime.clone().sync_embeddings(sweep.clone()),
    );
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => classify(result),
        () = stopped(cancellation) => {
            sweep.cancel();
            control.cancel();
            let _drained = operation.await;
            Attempt::Stopped
        }
        () = tokio::time::sleep(EMBEDDING_OPERATION_TIMEOUT) => {
            sweep.cancel();
            control.cancel();
            match operation.await {
                Ok(outcome) => Attempt::Outcome(outcome),
                Err(_) => Attempt::Failed(super::AutoSyncFailureEvent::new(&ProjectError::EmbeddingOperationFailed, EMBEDDING_DEADLINE_CODE, "embedding", unix_millis())),
            }
        }
    }
}

fn classify(result: Result<AutomaticEmbeddingOutcome, ProjectError>) -> Attempt {
    match result {
        Ok(outcome) => Attempt::Outcome(outcome),
        Err(error) => Attempt::Failed(super::AutoSyncFailureEvent::new(
            &error,
            embedding_error_code(&error),
            "embedding",
            unix_millis(),
        )),
    }
}

/// Stable, credential-safe codes matching the admin job's embedding reasons.
const fn embedding_error_code(error: &ProjectError) -> &'static str {
    use codevetra_agent::{RetrievalFailureCause, RetrievalFailureStage};
    match error {
        ProjectError::EmbeddingConfigurationUnavailable => "embedding_configuration_unavailable",
        ProjectError::EmbeddingOperationFailed => "embedding_operation_failed",
        ProjectError::HnswCreateSharedMemoryUnavailable => "hnsw_shared_memory_unavailable",
        ProjectError::NoPublishedGeneration => "no_published_generation",
        // Embedding reads the project status before it starts a sweep.
        ProjectError::StatusFailed
        | ProjectError::StatusReadFailed(_)
        | ProjectError::RetrievalFailed {
            stage: RetrievalFailureStage::Retrieval,
            cause:
                RetrievalFailureCause::NativeCapacityExceeded { .. }
                | RetrievalFailureCause::StorageTimeout,
        } => super::failure::STATUS_FAILED,
        ProjectError::RequestCancelled => "request_cancelled",
        ProjectError::InvalidOptions => "invalid_options",
        _ => "embedding_failed",
    }
}

async fn stopped(cancellation: &mut watch::Receiver<bool>) {
    while !*cancellation.borrow_and_update() {
        if cancellation.changed().await.is_err() {
            return;
        }
    }
}

fn delay_until(deadline: u64) -> Duration {
    Duration::from_millis(deadline.saturating_sub(unix_millis()))
}

#[test]
fn embedding_status_read_deadline_keeps_its_code_and_cause() {
    let error = ProjectError::status_read_error(&codevetra_db::StorageError::StatementTimeout {
        operation: "read_deadline",
    });
    assert!(matches!(
        classify(Err(error)),
        Attempt::Failed(super::AutoSyncFailureEvent {
            code: "status_failed",
            stage: "embedding",
            error_class: "storage_timeout",
            ..
        })
    ));
}

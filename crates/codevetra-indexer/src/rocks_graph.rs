use codevetra_db::rocks::{GraphPreparation, GraphPublicationInput, RocksError, StorageRequest};
use std::{future::Future, time::Duration};
use thiserror::Error;
use tokio::{sync::watch, time::Instant};

use crate::{
    CancellationReason, PipelineFailureReason, PipelineStage, SupervisorStatus,
    progress::{SharedProgress, StallWatchdog},
    task_scope::TaskScope,
};

mod prepare;

const NATIVE_TASK_CAPACITY: usize = 64;
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(20);
const REAP_DEADLINE: Duration = Duration::from_secs(10);
const REAP_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// Longest a native build stage may run without genuine progress: a stage
/// entry, a completed item or bytes, or a completed unit of work inside a
/// long item. A stage that keeps progressing is bounded by its own stage and
/// item deadlines and by the index operation's deadline instead.
pub const NATIVE_PROGRESS_TIMEOUT: Duration = Duration::from_mins(10);

/// One-shot native build and publication progress, shared with its request host.
#[derive(Clone)]
pub struct NativeBuildProgress {
    shared: SharedProgress,
}

impl Default for NativeBuildProgress {
    fn default() -> Self {
        Self {
            shared: SharedProgress::new(),
        }
    }
}

impl std::fmt::Debug for NativeBuildProgress {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativeBuildProgress")
            .finish_non_exhaustive()
    }
}

impl NativeBuildProgress {
    /// Attach diagnostics before handing this attempt to the native workers.
    pub fn set_observer(&mut self, observer: std::sync::Arc<dyn crate::NativeIndexObserver>) {
        self.shared.observer = Some(observer);
    }

    /// Report a transition outside the ordered pipeline stages.
    pub async fn observe(&self, phase: crate::NativeIndexPhase) {
        if let Some(observer) = &self.shared.observer {
            observer.observe(phase).await;
        }
    }

    /// Start an owner-validated sparse publication without reserving full stages.
    /// # Errors
    /// Rejects observer reuse, including an already completed full build.
    pub async fn publishing_incremental(&self) -> Result<(), RocksError> {
        if !self.shared.reserve().await {
            return Err(RocksError::Operation {
                operation: "native_stage_admission",
            });
        }
        self.shared.mark_active().await;
        self.publishing().await
    }

    /// Current counters and actual monotonic stage timings.
    pub async fn status(&self) -> SupervisorStatus {
        self.shared.status().await
    }

    /// Start the atomic native storage phase after canonical extraction.
    /// # Errors
    /// Rejects reuse of a completed observer or regressing stage order.
    pub async fn publishing(&self) -> Result<(), RocksError> {
        self.shared
            .begin_stage(PipelineStage::Publish)
            .await
            .map_err(|_| RocksError::Operation {
                operation: "native_publication_progress",
            })
    }

    /// Complete only after native work and publication have actually settled.
    pub async fn finish(&self, success: bool, cancelled: bool) {
        if cancelled {
            self.shared
                .mark_cancelled(CancellationReason::Requested, false)
                .await;
        } else if success {
            self.shared.mark_completed().await;
        } else {
            self.shared.mark_failed().await;
        }
    }
}

use crate::{
    NativeGenerationBuild, NativePipelineError, NativePipelineReport, StageRunner,
    build_native_generation_with_scip_and_cache,
};

/// Canonical native extraction or the typed `RocksDB` handoff failed.
#[derive(Debug, Error)]
pub enum NativeRocksGraphError {
    /// Existing discovery, parsing, resolution, and canonical validation failure.
    #[error(transparent)]
    Native(#[from] NativePipelineError),
    /// Bounded typed-storage admission failure, without source or paths.
    #[error(transparent)]
    Storage(#[from] RocksError),
}

/// Build complete native facts and prepare their bounded `RocksDB` publication.
///
/// This reuses the existing supervised discovery, extraction, cross-file
/// resolution, and canonical digest. The blocking handoff measures retained
/// memory before the storage owner admits it; no database I/O occurs here.
/// The caller retains its pipeline reservation until `publish_graph` consumes
/// the input and must revalidate live source according to its runtime policy.
/// Native work retains the supplied runner's cancellation and stage deadlines;
/// The preparation's request controls the publication handoff and storage admission.
///
/// # Errors
/// Returns native pipeline, memory-policy, cancellation, or deadline failures.
pub async fn build_native_rocks_graph(
    runner: &StageRunner,
    build: NativeGenerationBuild,
    preparation: GraphPreparation,
) -> Result<(GraphPublicationInput, NativePipelineReport), NativeRocksGraphError> {
    preparation.check()?;
    let preparation_bytes =
        build
            .maximum_stage_reservation_bytes()
            .map_err(|_| RocksError::Limit {
                resource: "native_stage_bytes",
            })?;
    let preparation_deadlines = build.publication_deadlines();
    let generation = build_native_generation_with_scip_and_cache(runner, build).await?;
    preparation.check()?;
    let (facts, report) = generation.into_parts();
    let input = prepare::Preparation {
        facts,
        graph: preparation,
        policy: prepare::Policy {
            maximum_bytes: preparation_bytes,
            deadlines: preparation_deadlines,
        },
    }
    .run(runner)
    .await?;
    Ok((
        input.with_skipped_items(report.skipped_items().clone())?,
        report,
    ))
}

/// Own native stage tasks without a PostgreSQL lease or connection.
///
/// The project `RocksDB` owner supplies exclusive writer admission. This scope
/// reuses the normal ordered stages, byte admission, cancellation, and reaping.
///
/// # Errors
/// Returns build, request, or worker-cleanup errors, preserving build failure.
pub async fn build_native_rocks_graph_owned(
    build: NativeGenerationBuild,
    preparation: GraphPreparation,
) -> Result<(GraphPublicationInput, NativePipelineReport), NativeRocksGraphError> {
    let request = preparation.request().clone();
    let progress = NativeBuildProgress::default();
    let result = Box::pin(build_native_rocks_graph_observed(
        build,
        preparation,
        &progress,
    ))
    .await;
    progress
        .finish(result.is_ok(), request.check().is_err())
        .await;
    result
}

/// Build under the project's observer; the owner completes it after publication.
/// # Errors
/// Returns bounded native, storage-admission, cancellation or worker-reaping failures.
pub async fn build_native_rocks_graph_observed(
    build: NativeGenerationBuild,
    preparation: GraphPreparation,
    observer: &NativeBuildProgress,
) -> Result<(GraphPublicationInput, NativePipelineReport), NativeRocksGraphError> {
    let request = preparation.request().clone();
    request.check()?;
    let maximum_bytes = build
        .maximum_stage_reservation_bytes()
        .map_err(|_| RocksError::Limit {
            resource: "native_stage_bytes",
        })?;
    let progress = observer.shared.clone();
    if !progress.reserve().await {
        return Err(RocksError::Operation {
            operation: "native_stage_admission",
        }
        .into());
    }
    progress.mark_active().await;
    let tasks = TaskScope::new(NATIVE_TASK_CAPACITY, maximum_bytes);
    let (cancellation, receiver) = watch::channel(false);
    let owner = NativeGraphTasks {
        tasks,
        cancellation,
    };
    let runner = StageRunner::new(progress.clone(), receiver, owner.tasks.clone());
    let (result, stalled) = supervise(
        Box::pin(build_native_rocks_graph(&runner, build, preparation)),
        Supervision {
            request: &request,
            progress: &progress,
            cancellation: &owner.cancellation,
            progress_timeout: NATIVE_PROGRESS_TIMEOUT,
        },
    )
    .await;
    // The project retains this coordinator beyond request cancellation. Keep
    // its scope and admission until blocking native tasks actually finish;
    // shutdown may time out while retaining this unfinished operation.
    let reaped = loop {
        let reaped = owner
            .tasks
            .close_abort_and_reap_retained(Instant::now() + REAP_DEADLINE)
            .await;
        if reaped.all_joined {
            break reaped;
        }
        tokio::time::sleep(REAP_RETRY_INTERVAL).await;
    };
    if result.is_ok()
        && (!reaped.all_joined
            || reaped.active_tasks > 0
            || reaped.worker_failed
            || reaped.unobserved_results)
    {
        return Err(RocksError::Operation {
            operation: "native_worker_cleanup",
        }
        .into());
    }
    match (result, stalled) {
        // The watchdog stopped this build: report the stage it stalled in,
        // not the cancellation it used to stop the stage's work.
        (Err(_), Some(stage)) => {
            progress
                .mark_cancelled(CancellationReason::ProgressStalled, false)
                .await;
            Err(NativePipelineError::StageWithReason {
                stage,
                reason: PipelineFailureReason::ProgressStalled,
            }
            .into())
        }
        (result, _) => result,
    }
}

/// Bounds that stop one supervised native build.
struct Supervision<'a> {
    request: &'a StorageRequest,
    progress: &'a SharedProgress,
    cancellation: &'a watch::Sender<bool>,
    progress_timeout: Duration,
}

/// Drive `work` until it ends, cancelling its stages when the request stops
/// or when no genuine progress arrives for `progress_timeout` while a stage
/// runs. Returns the work's result and the stage that stalled, if any.
///
/// Work is polled inline on this task, so the probe only takes lock-free
/// progress marks and never awaits the progress record lock.
async fn supervise<Work: Future>(
    work: Work,
    bounds: Supervision<'_>,
) -> (Work::Output, Option<PipelineStage>) {
    let Supervision {
        request,
        progress,
        cancellation,
        progress_timeout,
    } = bounds;
    tokio::pin!(work);
    let mut probe = tokio::time::interval(CANCELLATION_POLL_INTERVAL);
    let mut watchdog = StallWatchdog::new(progress_timeout, progress.mark(), Instant::now());
    let mut stalled = None;
    loop {
        tokio::select! {
            result = &mut work => return (result, stalled),
            _ = probe.tick() => {
                if request.check().is_err() {
                    cancellation.send_replace(true);
                }
                if stalled.is_none()
                    && let Some(stage) = watchdog.observe(progress.mark(), Instant::now())
                {
                    stalled = Some(stage);
                    cancellation.send_replace(true);
                }
            }
        }
    }
}

struct NativeGraphTasks {
    tasks: TaskScope,
    cancellation: watch::Sender<bool>,
}

impl Drop for NativeGraphTasks {
    fn drop(&mut self) {
        self.cancellation.send_replace(true);
        self.tasks.close_and_abort();
    }
}

#[cfg(test)]
mod tests;

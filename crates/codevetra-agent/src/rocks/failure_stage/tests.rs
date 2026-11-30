use std::{
    error::Error,
    sync::{Arc, Condvar, Mutex, atomic::AtomicBool},
    time::Duration,
};

use codevetra_db::rocks::{GraphPublicationError, RocksError, StorageRequest};
use codevetra_indexer::{
    NativeBuildProgress, NativePipelineError, NativeRocksGraphError, PipelineFailureReason,
    PipelineStage, StageRunError,
};

use super::attribute;
use crate::{
    ProjectError, RocksIndexOptions, RocksProjectError, RocksProjectRuntime,
    index_stage_failure_code,
};

type TestResult = Result<(), Box<dyn Error>>;

/// A request whose own deadline has already elapsed, without being cancelled.
fn expired_request() -> Result<StorageRequest, Box<dyn Error>> {
    let request = StorageRequest::new(Duration::from_nanos(1))?;
    for _ in 0..1_000 {
        if request.check().is_err() {
            return Ok(request);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Err("a one-nanosecond request never expired".into())
}

fn live_request() -> Result<StorageRequest, Box<dyn Error>> {
    Ok(StorageRequest::new(Duration::from_mins(5))?)
}

/// The project failure and stable code one attributed attempt reports.
fn reported(
    primary: RocksProjectError,
    stage: Option<PipelineStage>,
    request: &StorageRequest,
) -> (ProjectError, Option<&'static str>) {
    let error = attribute(primary, stage, request).project_error();
    let code = index_stage_failure_code(&error);
    (error, code)
}

const fn failed(stage: PipelineStage, reason: PipelineFailureReason) -> ProjectError {
    ProjectError::IndexStageFailedWithReason { stage, reason }
}

fn expired_storage_error(request: &StorageRequest) -> Result<RocksError, Box<dyn Error>> {
    request
        .check()
        .err()
        .ok_or_else(|| "expired request still admitted work".into())
}

/// Storage checks that observe the elapsed whole-request deadline used to be
/// reported as `reduce_deadline_exceeded`, whatever stage was running.
#[test]
fn storage_that_observes_the_elapsed_request_names_the_operation_deadline_and_its_stage()
-> TestResult {
    let request = expired_request()?;
    let deadline = expired_storage_error(&request)?;
    let cases = [
        (RocksProjectError::Storage(deadline), PipelineStage::Publish),
        (
            RocksProjectError::Native(NativeRocksGraphError::Storage(deadline)),
            PipelineStage::Parse,
        ),
        (
            RocksProjectError::Publication(GraphPublicationError::from(deadline)),
            PipelineStage::Copy,
        ),
        (
            RocksProjectError::Storage(RocksError::Limit {
                resource: "read_deadline",
            }),
            PipelineStage::Resolve,
        ),
    ];
    for (primary, stage) in cases {
        assert_eq!(
            reported(primary, Some(stage), &request),
            (
                failed(stage, PipelineFailureReason::OperationDeadlineExceeded),
                Some("index_deadline_exceeded")
            )
        );
    }
    Ok(())
}

/// The stage runner and the source scan stop on the elapsed request as a
/// cancellation. Only a caller's cancellation is reported as one.
#[test]
fn an_elapsed_request_is_not_reported_as_a_cancellation() -> TestResult {
    let stopped_stage = || {
        RocksProjectError::Native(NativeRocksGraphError::Native(NativePipelineError::Stage(
            StageRunError::Cancelled {
                stage: PipelineStage::Parse,
            },
        )))
    };
    let stopped_scan = || RocksProjectError::Source(ProjectError::RequestCancelled);
    let stopped_storage = || RocksProjectError::Storage(RocksError::Cancelled);
    let expired = expired_request()?;
    for (primary, stage, reported_stage) in [
        (
            stopped_stage(),
            Some(PipelineStage::Parse),
            PipelineStage::Parse,
        ),
        (stopped_scan(), None, PipelineStage::Discover),
        (
            stopped_storage(),
            Some(PipelineStage::Publish),
            PipelineStage::Publish,
        ),
    ] {
        assert_eq!(
            reported(primary, stage, &expired),
            (
                failed(
                    reported_stage,
                    PipelineFailureReason::OperationDeadlineExceeded
                ),
                Some("index_deadline_exceeded")
            )
        );
    }
    let live = live_request()?;
    let cancelled_after_expiry = expired_request()?;
    cancelled_after_expiry.cancel();
    for request in [&live, &cancelled_after_expiry] {
        for primary in [stopped_stage(), stopped_scan(), stopped_storage()] {
            assert_eq!(
                reported(primary, Some(PipelineStage::Parse), request).0,
                ProjectError::RequestCancelled
            );
        }
    }
    Ok(())
}

/// A nested storage bound that expires inside a live request is a failure of
/// the stage that was running, with the classifier's usual reason.
#[test]
fn nested_storage_bounds_name_the_stage_that_was_running() -> TestResult {
    let request = live_request()?;
    let cases = [
        (
            RocksError::Limit {
                resource: "read_deadline",
            },
            PipelineStage::Publish,
            PipelineFailureReason::DeadlineExceeded,
            "publication_deadline_exceeded",
        ),
        (
            RocksError::Limit {
                resource: "operation_deadline",
            },
            PipelineStage::Parse,
            PipelineFailureReason::DeadlineExceeded,
            "parse_deadline_exceeded",
        ),
        (
            RocksError::Limit {
                resource: "read_rows",
            },
            PipelineStage::Copy,
            PipelineFailureReason::NativeReadCapacityExceeded,
            "native_read_capacity_exceeded",
        ),
        (
            RocksError::Limit {
                resource: "worker_bytes",
            },
            PipelineStage::Resolve,
            PipelineFailureReason::GenerationCapacityExceeded,
            "resolve_generation_capacity_exceeded",
        ),
    ];
    for (error, stage, reason, code) in cases {
        assert_eq!(
            reported(RocksProjectError::Storage(error), Some(stage), &request),
            (failed(stage, reason), Some(code))
        );
    }
    // Discovery is the stage before the native pipeline begins.
    assert_eq!(
        reported(
            RocksProjectError::Storage(RocksError::Limit {
                resource: "read_deadline"
            }),
            None,
            &request
        ),
        (
            failed(
                PipelineStage::Discover,
                PipelineFailureReason::DeadlineExceeded
            ),
            Some("discover_deadline_exceeded")
        )
    );
    Ok(())
}

/// Failures the pipeline classified itself keep their own stage and reason,
/// even when the observer reached a later stage or the request also expired.
#[test]
fn pipeline_classified_failures_are_not_reattributed() -> TestResult {
    let expired = expired_request()?;
    let capacity = || {
        RocksProjectError::Native(NativeRocksGraphError::Native(
            NativePipelineError::StageWithReason {
                stage: PipelineStage::Resolve,
                reason: PipelineFailureReason::GenerationCapacityExceeded,
            },
        ))
    };
    let stage_deadline = || {
        RocksProjectError::Native(NativeRocksGraphError::Native(NativePipelineError::Stage(
            StageRunError::StageDeadline {
                stage: PipelineStage::Parse,
            },
        )))
    };
    assert_eq!(
        reported(capacity(), Some(PipelineStage::Reduce), &expired),
        (
            failed(
                PipelineStage::Resolve,
                PipelineFailureReason::GenerationCapacityExceeded
            ),
            Some("resolve_generation_capacity_exceeded")
        )
    );
    assert_eq!(
        reported(stage_deadline(), Some(PipelineStage::Copy), &expired),
        (
            failed(
                PipelineStage::Parse,
                PipelineFailureReason::DeadlineExceeded
            ),
            Some("parse_deadline_exceeded")
        )
    );
    // Contention and source drift are not bounds; they keep their own codes.
    for (primary, expected) in [
        (
            RocksProjectError::Storage(RocksError::WriterBusy),
            ProjectError::IndexLeaseBusy,
        ),
        (
            RocksProjectError::SourceChanged,
            ProjectError::SourceChangedDuringIndex,
        ),
    ] {
        assert_eq!(
            reported(primary, Some(PipelineStage::Parse), &expired).0,
            expected
        );
    }
    Ok(())
}

struct ReleaseGate(Arc<(Mutex<bool>, Condvar)>);

impl ReleaseGate {
    fn new() -> Self {
        Self(Arc::new((Mutex::new(false), Condvar::new())))
    }

    fn pause(&self) -> Arc<super::super::SourceScanPause> {
        Arc::new(super::super::SourceScanPause {
            entered: tokio::sync::Notify::new(),
            gate: Arc::clone(&self.0),
            finished: AtomicBool::new(false),
        })
    }
}

impl Drop for ReleaseGate {
    fn drop(&mut self) {
        if let Ok(mut released) = self.0.0.lock() {
            *released = true;
            self.0.1.notify_all();
        }
    }
}

async fn recorded_failure(
    runtime: &RocksProjectRuntime,
) -> Result<codevetra_db::FailedGeneration, Box<dyn Error>> {
    let identity = codevetra_domain::project_root_identity(runtime.identity());
    Ok(runtime
        .database
        .project_snapshot_by_root(&identity)
        .await?
        .and_then(|snapshot| snapshot.last_failed_generation)
        .ok_or("the failed attempt was not recorded")?)
}

/// An index request whose own deadline elapses before its first pipeline
/// stage is recorded as the operation deadline in discovery. It used to be
/// returned as `request_cancelled` and left no failure record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_request_that_expires_before_the_pipeline_records_discovery() -> TestResult {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("lib.rs"), "pub fn target() {}\n")?;
    let runtime =
        RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    let gate = ReleaseGate::new();
    let pause = gate.pause();
    *runtime.source_pause.lock().map_err(|_| "pause lock")? = Some(Arc::clone(&pause));
    // Generous enough that even a slow runner reaches the held scan first;
    // the pause, not the clock, then keeps the request there until it expires.
    let request = StorageRequest::new(Duration::from_secs(15))?;
    let index = {
        let runtime = Arc::clone(&runtime);
        let request = request.clone();
        tokio::spawn(async move { runtime.index(RocksIndexOptions::default(), &request).await })
    };
    tokio::time::timeout(Duration::from_secs(15), pause.entered.notified()).await?;
    // Hold the source scan until the request's own deadline has elapsed.
    assert!(matches!(
        request.stopped().await,
        RocksError::Limit {
            resource: "operation_deadline"
        }
    ));
    drop(gate);
    let error = index
        .await?
        .err()
        .ok_or("an expired index request published")?;
    assert_eq!(
        error.project_error(),
        failed(
            PipelineStage::Discover,
            PipelineFailureReason::OperationDeadlineExceeded
        )
    );
    let recorded = recorded_failure(&runtime).await?;
    assert_eq!(
        (recorded.stage.as_str(), recorded.code.as_str()),
        ("discover", "index_deadline_exceeded")
    );
    runtime.shutdown().await?;
    Ok(())
}

/// The request's deadline elapses after canonical reduction, while the built
/// graph's source is verified before publication. The recorded failure names
/// the stage the build observer reached, never a stage it did not run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_request_that_expires_after_reduction_records_the_stage_it_reached() -> TestResult
{
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("lib.rs"), "pub fn target() {}\n")?;
    let runtime =
        RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    let admission = ReleaseGate::new();
    let admission_pause = admission.pause();
    *runtime.source_pause.lock().map_err(|_| "pause lock")? = Some(Arc::clone(&admission_pause));
    let progress = NativeBuildProgress::default();
    // The one-file build needs well under a second; thirty seconds lets a slow
    // runner still reach the held verification scan before the request ends.
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let index = {
        let runtime = Arc::clone(&runtime);
        let request = request.clone();
        let options = RocksIndexOptions {
            progress: Some(progress.clone()),
            ..RocksIndexOptions::default()
        };
        tokio::spawn(async move { runtime.index(options, &request).await })
    };
    tokio::time::timeout(Duration::from_secs(30), admission_pause.entered.notified()).await?;
    // The admission scan holds its own pause; the next scan is the
    // verification of the built graph's source.
    let verification = ReleaseGate::new();
    let verification_pause = verification.pause();
    *runtime.source_pause.lock().map_err(|_| "pause lock")? = Some(Arc::clone(&verification_pause));
    drop(admission);
    // The verification scan must be the place where the deadline elapses;
    // reaching the deadline first would assert a different stage.
    let verifying = tokio::select! {
        () = verification_pause.entered.notified() => true,
        _ = request.stopped() => false,
    };
    assert!(
        verifying,
        "the build did not reach source verification within the request budget"
    );
    assert!(matches!(
        request.stopped().await,
        RocksError::Limit {
            resource: "operation_deadline"
        }
    ));
    drop(verification);
    let error = index
        .await?
        .err()
        .ok_or("an expired index request published")?;
    let observed = progress
        .status()
        .await
        .stage()
        .ok_or("the native build never started")?;
    assert_eq!(observed, PipelineStage::Copy);
    assert_eq!(
        error.project_error(),
        failed(
            PipelineStage::Copy,
            PipelineFailureReason::OperationDeadlineExceeded
        )
    );
    let recorded = recorded_failure(&runtime).await?;
    assert_eq!(
        (recorded.stage.as_str(), recorded.code.as_str()),
        ("copy", "index_deadline_exceeded")
    );
    runtime.shutdown().await?;
    Ok(())
}

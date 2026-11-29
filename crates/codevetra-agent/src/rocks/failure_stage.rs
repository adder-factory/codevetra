//! Name the stage an index attempt had reached when a native bound stopped it.
//!
//! Storage errors carry no pipeline position, and the index request's own
//! deadline surfaces through whichever check observes it first: a storage
//! call, the stage runner's cancellation, or a source scan. Classifying the
//! raw error alone therefore cannot say where the attempt was, nor whether the
//! whole-operation budget or a stage-local bound expired. The attempt's build
//! observer and its own request decide both, once, before the failure is
//! recorded or returned, so the receipt and the caller agree.

use codevetra_db::rocks::{RocksError, StorageRequest};
use codevetra_indexer::{
    NativePipelineError, NativeRocksGraphError, PipelineFailureReason, PipelineStage, StageRunError,
};

use super::RocksProjectError;
use crate::ProjectError;

/// Which bound stopped an index attempt attributed to its observed stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexStopBound {
    /// The index request's own whole-operation deadline elapsed. The stage
    /// only records where it ran out; no item or stage horizon was reached.
    OperationDeadline,
    /// A finite native storage bound (a nested deadline, read or capacity
    /// limit) was exhausted while the attempt was in the stage.
    StageStorage,
}

/// Attribute one failed attempt to the stage its build observer had reached.
///
/// `stage` is the observer's current stage, or `None` before the native
/// pipeline started, which is source discovery. A failure the pipeline already
/// classified with its own stage and reason is returned unchanged.
pub(super) fn attribute(
    primary: RocksProjectError,
    stage: Option<PipelineStage>,
    request: &StorageRequest,
) -> RocksProjectError {
    let bound = if operation_deadline_elapsed(request) && stopped_by_deadline(&primary) {
        IndexStopBound::OperationDeadline
    } else if storage_cause(&primary).is_some_and(classified_as_stage_bound) {
        IndexStopBound::StageStorage
    } else {
        return primary;
    };
    RocksProjectError::IndexStage {
        stage: stage.unwrap_or(PipelineStage::Discover),
        bound,
        error: Box::new(primary),
    }
}

/// The stable failure of an attributed attempt.
pub(crate) fn classify(
    stage: PipelineStage,
    bound: IndexStopBound,
    error: &RocksProjectError,
) -> ProjectError {
    match (bound, crate::runtime::classify_native_error(error)) {
        (IndexStopBound::OperationDeadline, _) => ProjectError::IndexStageFailedWithReason {
            stage,
            reason: PipelineFailureReason::OperationDeadlineExceeded,
        },
        (IndexStopBound::StageStorage, ProjectError::IndexStageFailedWithReason { reason, .. }) => {
            ProjectError::IndexStageFailedWithReason { stage, reason }
        }
        (IndexStopBound::StageStorage, other) => other,
    }
}

/// Whether the attempt's own request, not a caller's cancellation, stopped it.
/// An explicit cancellation takes precedence over a deadline that also passed.
fn operation_deadline_elapsed(request: &StorageRequest) -> bool {
    matches!(
        request.check(),
        Err(RocksError::Limit {
            resource: "operation_deadline"
        })
    )
}

/// Failures that an expired request produces: a storage deadline or
/// cancellation, the stage runner's cancellation, an extractor stopped by it,
/// or a source scan refusing to continue.
fn stopped_by_deadline(error: &RocksProjectError) -> bool {
    if let Some(error) = storage_cause(error) {
        return matches!(
            error,
            RocksError::Cancelled
                | RocksError::Limit {
                    resource: "operation_deadline" | "read_deadline" | "deadline"
                }
                | RocksError::Operation {
                    operation: "operation_deadline"
                }
        );
    }
    match error {
        RocksProjectError::Native(NativeRocksGraphError::Native(error)) => {
            matches!(
                error,
                NativePipelineError::Stage(StageRunError::Cancelled { .. })
            ) || error.reason() == Some(PipelineFailureReason::ExtractionCancelled)
        }
        RocksProjectError::Source(ProjectError::RequestCancelled) => true,
        _ => false,
    }
}

const fn storage_cause(error: &RocksProjectError) -> Option<RocksError> {
    match error {
        RocksProjectError::Storage(error)
        | RocksProjectError::Native(NativeRocksGraphError::Storage(error)) => Some(*error),
        RocksProjectError::Publication(error) => Some(error.primary),
        _ => None,
    }
}

/// Storage errors the context-free classifier maps to a stage failure.
fn classified_as_stage_bound(error: RocksError) -> bool {
    matches!(
        error,
        RocksError::Limit { .. }
            | RocksError::Operation {
                operation: "operation_deadline"
            }
    )
}

#[cfg(test)]
mod tests;

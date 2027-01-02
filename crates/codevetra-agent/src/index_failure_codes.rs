//! Stable index failure codes shared by the stored receipt, CLI and MCP.

use crate::{PipelineFailureReason, PipelineStage, ProjectError};

/// Stable code for a failed bounded cleanup of index staging state.
pub const INDEX_CLEANUP_FAILED_CODE: &str = "index_cleanup_failed";
/// Stable code for a schema migration that another session's PostgreSQL locks
/// kept from applying for its whole lock-contention budget. Like `lease_busy`,
/// it is retryable contention: nothing was applied.
pub const SCHEMA_BUSY_CODE: &str = "schema_busy";
/// Stable code for a project state that a newer binary wrote. It is not
/// retryable: this binary left the state unchanged and cannot read it.
pub const SCHEMA_VERSION_AHEAD_CODE: &str = "schema_version_ahead";
/// Stable code for an index attempt that outlived its own whole-request
/// deadline. Unlike `<stage>_deadline_exceeded`, no item or stage horizon was
/// reached: the failure's stage only records where the operation budget ran
/// out, so the code is the same whichever stage was running.
pub const INDEX_DEADLINE_EXCEEDED_CODE: &str = "index_deadline_exceeded";
/// Stable machine-readable codes one pipeline stage can report.
struct StageCodes {
    failed: &'static str,
    deadline_exceeded: &'static str,
    progress_stalled: &'static str,
}

/// Every stage's code family in one place, so a new stage cannot be added to
/// one lookup and forgotten in another.
const STAGE_CODES: [(PipelineStage, StageCodes); 11] = [
    (
        PipelineStage::Discover,
        StageCodes {
            failed: "discover_failed",
            deadline_exceeded: "discover_deadline_exceeded",
            progress_stalled: "discover_progress_stalled",
        },
    ),
    (
        PipelineStage::Read,
        StageCodes {
            failed: "read_failed",
            deadline_exceeded: "read_deadline_exceeded",
            progress_stalled: "read_progress_stalled",
        },
    ),
    (
        PipelineStage::Parse,
        StageCodes {
            failed: "parse_failed",
            deadline_exceeded: "parse_deadline_exceeded",
            progress_stalled: "parse_progress_stalled",
        },
    ),
    (
        PipelineStage::Resolve,
        StageCodes {
            failed: "resolve_failed",
            deadline_exceeded: "resolve_deadline_exceeded",
            progress_stalled: "resolve_progress_stalled",
        },
    ),
    (
        PipelineStage::Overlay,
        StageCodes {
            failed: "overlay_failed",
            deadline_exceeded: "overlay_deadline_exceeded",
            progress_stalled: "overlay_progress_stalled",
        },
    ),
    (
        PipelineStage::Reduce,
        StageCodes {
            failed: "reduce_failed",
            deadline_exceeded: "reduce_deadline_exceeded",
            progress_stalled: "reduce_progress_stalled",
        },
    ),
    (
        PipelineStage::Copy,
        StageCodes {
            failed: "copy_failed",
            deadline_exceeded: "copy_deadline_exceeded",
            progress_stalled: "copy_progress_stalled",
        },
    ),
    (
        PipelineStage::RelationalMerge,
        StageCodes {
            failed: "relational_merge_failed",
            deadline_exceeded: "relational_merge_deadline_exceeded",
            progress_stalled: "relational_merge_progress_stalled",
        },
    ),
    (
        PipelineStage::Bm25,
        StageCodes {
            failed: "bm25_failed",
            deadline_exceeded: "bm25_deadline_exceeded",
            progress_stalled: "bm25_progress_stalled",
        },
    ),
    (
        PipelineStage::Vector,
        StageCodes {
            failed: "vector_failed",
            deadline_exceeded: "vector_deadline_exceeded",
            progress_stalled: "vector_progress_stalled",
        },
    ),
    (
        PipelineStage::Publish,
        StageCodes {
            failed: "publication_failed",
            deadline_exceeded: "publication_deadline_exceeded",
            progress_stalled: "publication_progress_stalled",
        },
    ),
];

const fn stage_codes(stage: PipelineStage) -> &'static StageCodes {
    let mut index = 0;
    while index < STAGE_CODES.len() {
        let (candidate, ref codes) = STAGE_CODES[index];
        if candidate as u8 == stage as u8 {
            return codes;
        }
        index += 1;
    }
    // Every stage is listed above; the table is exhaustive by construction.
    &STAGE_CODES[0].1
}

const fn pipeline_stage_failure_code(stage: PipelineStage) -> &'static str {
    stage_codes(stage).failed
}

const fn pipeline_failure_reason_code(
    stage: PipelineStage,
    reason: PipelineFailureReason,
) -> &'static str {
    match reason {
        PipelineFailureReason::DeadlineExceeded => pipeline_deadline_code(stage),
        PipelineFailureReason::ProgressStalled => pipeline_progress_stalled_code(stage),
        PipelineFailureReason::OperationDeadlineExceeded => INDEX_DEADLINE_EXCEEDED_CODE,
        PipelineFailureReason::NativeReadCapacityExceeded => "native_read_capacity_exceeded",
        _ => pipeline_stage_reason_code(stage, reason),
    }
}

const fn pipeline_stage_reason_code(
    stage: PipelineStage,
    reason: PipelineFailureReason,
) -> &'static str {
    match stage {
        PipelineStage::Parse => parse_failure_reason_code(reason),
        PipelineStage::Resolve => resolve_failure_reason_code(reason),
        PipelineStage::Reduce => reduce_failure_reason_code(reason),
        _ => pipeline_stage_failure_code(stage),
    }
}

const fn parse_failure_reason_code(reason: PipelineFailureReason) -> &'static str {
    match reason {
        PipelineFailureReason::GenerationCapacityExceeded => "parse_generation_capacity_exceeded",
        PipelineFailureReason::SourceReadFailed
        | PipelineFailureReason::SourceChangedDuringParse => parse_source_failure_code(reason),
        PipelineFailureReason::ExtractionUnsupportedLanguage
        | PipelineFailureReason::ExtractionLanguageMismatch
        | PipelineFailureReason::ExtractionGrammarUnavailable
        | PipelineFailureReason::ExtractionParserStopped
        | PipelineFailureReason::ExtractionCancelled
        | PipelineFailureReason::ExtractionInvalidSpan
        | PipelineFailureReason::ExtractionInvalidNestingLimit
        | PipelineFailureReason::ExtractionNestingLimitExceeded
        | PipelineFailureReason::ExtractionOutputLimitExceeded
        | PipelineFailureReason::FileProcessingFailed => parse_extraction_failure_code(reason),
        _ => pipeline_stage_failure_code(PipelineStage::Parse),
    }
}

const fn parse_source_failure_code(reason: PipelineFailureReason) -> &'static str {
    match reason {
        PipelineFailureReason::SourceReadFailed => "parse_source_read_failed",
        PipelineFailureReason::SourceChangedDuringParse => "parse_source_changed",
        _ => pipeline_stage_failure_code(PipelineStage::Parse),
    }
}

const fn parse_extraction_failure_code(reason: PipelineFailureReason) -> &'static str {
    match reason {
        PipelineFailureReason::ExtractionNestingLimitExceeded => {
            "parse_extraction_nesting_limit_exceeded"
        }
        PipelineFailureReason::ExtractionOutputLimitExceeded => {
            "parse_extraction_output_limit_exceeded"
        }
        PipelineFailureReason::ExtractionUnsupportedLanguage => "parse_unsupported_language",
        PipelineFailureReason::ExtractionLanguageMismatch => "parse_language_mismatch",
        PipelineFailureReason::ExtractionGrammarUnavailable => "parse_grammar_unavailable",
        PipelineFailureReason::ExtractionParserStopped => "parse_parser_stopped",
        PipelineFailureReason::ExtractionCancelled => "parse_extraction_cancelled",
        PipelineFailureReason::ExtractionInvalidSpan => "parse_invalid_span",
        PipelineFailureReason::ExtractionInvalidNestingLimit => "parse_invalid_nesting_limit",
        PipelineFailureReason::FileProcessingFailed => "parse_file_processing_failed",
        _ => pipeline_stage_failure_code(PipelineStage::Parse),
    }
}

const fn resolve_failure_reason_code(reason: PipelineFailureReason) -> &'static str {
    match reason {
        PipelineFailureReason::GenerationCapacityExceeded => "resolve_generation_capacity_exceeded",
        _ => pipeline_stage_failure_code(PipelineStage::Resolve),
    }
}

const fn reduce_failure_reason_code(reason: PipelineFailureReason) -> &'static str {
    match reason {
        PipelineFailureReason::GenerationCapacityExceeded => "reduce_generation_capacity_exceeded",
        PipelineFailureReason::ReferenceNameTooLong => "reduce_reference_name_too_long",
        PipelineFailureReason::CanonicalFieldRejected(_) => "reduce_canonical_field_rejected",
        _ => pipeline_stage_failure_code(PipelineStage::Reduce),
    }
}

/// Stable code for a failure of the index pipeline itself.
///
/// Callers layer their own surface-specific arms on top; the shared indexing
/// vocabulary lives here so the CLI and the MCP admin surface cannot drift.
#[must_use]
pub const fn index_stage_failure_code(error: &ProjectError) -> Option<&'static str> {
    match error {
        ProjectError::IndexStageFailed { stage } => Some(pipeline_stage_failure_code(*stage)),
        ProjectError::IndexCapacity(detail) => Some(pipeline_failure_reason_code(
            detail.stage,
            PipelineFailureReason::GenerationCapacityExceeded,
        )),
        ProjectError::IndexStageFailedWithReason { stage, reason } => {
            Some(pipeline_failure_reason_code(*stage, *reason))
        }
        ProjectError::IndexStageFileFailed { stage, failure } => {
            Some(pipeline_failure_reason_code(*stage, failure.reason()))
        }
        other => index_lifecycle_failure_code(other),
    }
}

/// Failures outside supervised stages: discovery, ownership, publication, and setup.
const fn index_lifecycle_failure_code(error: &ProjectError) -> Option<&'static str> {
    match error {
        ProjectError::BeginGenerationFailed => Some("generation_start_failed"),
        ProjectError::IgnoreMarkerTooLarge(_) => Some(crate::IgnoreMarkerLimit::CODE),
        ProjectError::SourceScanFailed
        | ProjectError::SourceDiscoveryFailed(_)
        | ProjectError::SourceReadFailed { .. } => Some("source_scan_failed"),
        ProjectError::SourceChangedDuringIndex => Some("source_changed_during_index"),
        ProjectError::IndexFailed => Some("index_failed"),
        ProjectError::IndexLeaseBusy => Some("lease_busy"),
        ProjectError::SchemaBusy => Some(SCHEMA_BUSY_CODE),
        ProjectError::SchemaVersionAhead { .. } => Some(SCHEMA_VERSION_AHEAD_CODE),
        ProjectError::IndexRetentionBacklog => Some("retention_backlog"),
        ProjectError::IndexLeaseFailed => Some("lease_failed"),
        ProjectError::IndexPublicationFailed => Some("publication_failed"),
        ProjectError::IndexCleanupFailed => Some(INDEX_CLEANUP_FAILED_CODE),
        ProjectError::ScipOverlayInvalid => Some("scip_overlay_invalid"),
        ProjectError::ProjectConfiguration(_) => Some("project_configuration_invalid"),
        _ => None,
    }
}

const fn pipeline_deadline_code(stage: PipelineStage) -> &'static str {
    stage_codes(stage).deadline_exceeded
}

const fn pipeline_progress_stalled_code(stage: PipelineStage) -> &'static str {
    stage_codes(stage).progress_stalled
}

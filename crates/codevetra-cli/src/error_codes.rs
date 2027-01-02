use codevetra_agent::{IndexFailure, PipelineFailureReason, PipelineStage, ProjectError};
use serde::Serialize;

/// The command line or input was rejected, or the operation failed.
pub(crate) const EXIT_FAILURE: u8 = 1;
/// The report of `doctor`, `setup` or `llm install` is not ready.
pub(crate) const EXIT_NOT_READY: u8 = 2;
/// The command needs an existing index, found none for its path and created nothing.
pub(crate) const EXIT_NOT_INITIALIZED: u8 = 3;

/// Process contract shared by the manual and the CLI reference. The entry
/// point maps clap errors to status 1, reserving 2 for readiness reports.
pub(crate) const EXIT_STATUSES: [(u8, &str); 4] = [
    (0, "Success, including help and version output"),
    (
        EXIT_FAILURE,
        "Rejected command line or input, or failed operation",
    ),
    (
        EXIT_NOT_READY,
        "Readiness report failed for doctor, setup or llm install",
    ),
    (
        EXIT_NOT_INITIALIZED,
        "Required index missing, no state created",
    ),
];

pub(crate) const GENERATION_CAPACITY_LIMIT: &str = "maxGenerationBytes";
pub(crate) const GENERATION_CAPACITY_SCOPE: &str = "codevetra_process";
pub(crate) const GENERATION_CAPACITY_NEXT_ACTION: &str = "Check native working limits and maxGenerationBytes (at most 8589934592 bytes (8 GiB)). To reduce input, exclude machine-generated or compiled artifacts such as generated JSON caches with .codevetraignore, --exclude or project configuration. Run codevetra index to verify recovery. After five capacity failures auto-sync backs off.";
pub(crate) use codevetra_agent::{
    INDEX_CLEANUP_FAILED_CODE, SCHEMA_BUSY_CODE, SCHEMA_VERSION_AHEAD_CODE,
    index_stage_failure_code,
};
/// Stable code for a SCIP import that could not restore the project's
/// previous overlay after its forced index failed or was cancelled.
const SCIP_OVERLAY_ROLLBACK_FAILED_CODE: &str = "scip_overlay_rollback_failed";
/// What [`SCIP_OVERLAY_ROLLBACK_FAILED_CODE`] leaves behind for an operator.
const SCIP_OVERLAY_ROLLBACK_FAILED_MESSAGE: &str = "CodeVetra could not roll back the SCIP overlay after the import failed; .codevetra/scip/overlay.scip may still hold the requested artifact, which the next index would use";

pub(crate) const fn is_generation_capacity_failure(error: &ProjectError) -> bool {
    matches!(
        error,
        ProjectError::IndexCapacity(_)
            | ProjectError::IndexStageFailedWithReason {
                reason: PipelineFailureReason::GenerationCapacityExceeded,
                ..
            }
    )
}

pub(crate) const fn project_index_failure_code(error: &ProjectError) -> Option<&'static str> {
    match error {
        ProjectError::RequestCancelled => Some("request_cancelled"),
        other => index_stage_failure_code(other),
    }
}

/// Text for one failed direct index attempt: the primary failure, then any
/// secondary cleanup failure so it cannot be mistaken for the primary code.
pub(crate) fn direct_index_attempt_failure_message(failure: &IndexFailure) -> String {
    let mut primary = direct_index_failure_message(failure.error());
    if failure.record_failed() {
        primary.push_str(". The last failed generation could not be recorded.");
    }
    if failure.cleanup_failed() {
        let cleanup = ProjectError::IndexCleanupFailed;
        format!("{primary}; secondary failure: {cleanup} (reason: {INDEX_CLEANUP_FAILED_CODE})")
    } else {
        primary
    }
}

pub(crate) fn direct_index_failure_message(error: &ProjectError) -> String {
    let message = project_index_failure_code(error).map_or_else(
        || error.to_string(),
        |code| format!("{error} (reason: {code})"),
    );
    if is_generation_capacity_failure(error) {
        format!(
            "{message}; limit: {GENERATION_CAPACITY_LIMIT}; scope: {GENERATION_CAPACITY_SCOPE}; next action: {GENERATION_CAPACITY_NEXT_ACTION}"
        )
    } else {
        message
    }
}

#[derive(Serialize)]
struct DirectIndexFailureReport<'failure> {
    error: DirectIndexFailure<'failure>,
}

#[derive(Serialize)]
struct DirectIndexFailure<'failure> {
    code: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    stage: Option<PipelineStage>,
    /// Observed after the failure; `null` when that lookup itself failed.
    previous_generation_visible: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cleanup_failure: Option<SecondaryFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_record_error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity: Option<&'failure codevetra_db::GenerationCapacity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity_limit: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capacity_scope: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_failure: Option<DirectFileFailure<'failure>>,
}

/// A failure observed after, and subordinate to, the primary failure.
///
/// Direct `index --format json` reports a failed cleanup as `cleanup_failure`
/// and MCP admin job status as `cleanupFailure`; both carry the same `code`
/// and `message`. Admin job status reports a SCIP import's failed overlay
/// rollback in the same shape as `overlayRollbackFailure`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SecondaryFailure {
    code: &'static str,
    message: String,
}

impl SecondaryFailure {
    /// The secondary cleanup failure `failure` carries, if any: bounded
    /// cleanup of the attempt's own staging generation also failed, and the
    /// next index attempt retries it.
    pub(crate) fn index_cleanup(failure: &IndexFailure) -> Option<Self> {
        failure.cleanup_failed().then(|| Self {
            code: INDEX_CLEANUP_FAILED_CODE,
            message: ProjectError::IndexCleanupFailed.to_string(),
        })
    }

    /// The secondary overlay rollback failure `failure` carries, if any: a
    /// SCIP import's forced index failed or was cancelled, and restoring the
    /// project's previous overlay failed too. Unlike a failed cleanup, no
    /// later operation retries that restore.
    pub(crate) fn scip_overlay_rollback(failure: &IndexFailure) -> Option<Self> {
        failure.overlay_rollback_failed().then(|| Self {
            code: SCIP_OVERLAY_ROLLBACK_FAILED_CODE,
            message: SCIP_OVERLAY_ROLLBACK_FAILED_MESSAGE.to_owned(),
        })
    }
}

/// One failed direct index attempt plus what readers still see afterward.
#[derive(Clone, Copy)]
pub(crate) struct DirectIndexFailureInput<'failure> {
    /// The primary failure and any secondary cleanup failure.
    pub(crate) failure: &'failure IndexFailure,
    /// Whether a published generation is still current; `None` when unknown.
    pub(crate) previous_generation_visible: Option<bool>,
}

#[derive(Serialize)]
struct DirectFileFailure<'failure> {
    path: &'failure str,
    reason: &'static str,
    description: &'static str,
}

/// Serialize one direct-index failure without adding the ordinary text prefix.
///
/// `code` is always the primary failure; a cleanup that also failed is the
/// separate `cleanup_failure` object, and `previous_generation_visible` is the
/// observed database state rather than an assumption about the error kind.
pub(crate) fn direct_index_failure_json(
    input: DirectIndexFailureInput<'_>,
) -> Result<String, serde_json::Error> {
    let error = input.failure.error();
    let (stage, file_failure) = match error {
        ProjectError::IgnoreMarkerTooLarge(marker) => (
            Some(PipelineStage::Discover),
            marker.project_filename().map(|path| DirectFileFailure {
                path,
                reason: codevetra_agent::IgnoreMarkerLimit::CODE,
                description: codevetra_agent::IgnoreMarkerLimit::ACTION,
            }),
        ),
        ProjectError::IndexCapacity(detail) => (
            Some(detail.stage),
            detail.path.as_ref().map(|path| DirectFileFailure {
                path: path.as_str(),
                reason: PipelineFailureReason::GenerationCapacityExceeded.as_str(),
                description: PipelineFailureReason::GenerationCapacityExceeded.description(),
            }),
        ),
        ProjectError::IndexStageFailed { stage }
        | ProjectError::IndexStageFailedWithReason { stage, .. } => (Some(*stage), None),
        ProjectError::IndexStageFileFailed { stage, failure } => (
            Some(*stage),
            Some(DirectFileFailure {
                path: failure.path().as_str(),
                reason: failure.reason().as_str(),
                description: failure.reason().description(),
            }),
        ),
        _ => (None, None),
    };
    let capacity = is_generation_capacity_failure(error);
    serde_json::to_string_pretty(&DirectIndexFailureReport {
        error: DirectIndexFailure {
            code: project_index_failure_code(error).unwrap_or("index_failed"),
            message: error.to_string(),
            stage,
            previous_generation_visible: input.previous_generation_visible,
            cleanup_failure: SecondaryFailure::index_cleanup(input.failure),
            failure_record_error: input
                .failure
                .record_failed()
                .then_some("index_failure_record_unavailable"),
            capacity: error.generation_capacity(),
            capacity_limit: capacity.then_some(GENERATION_CAPACITY_LIMIT),
            capacity_scope: capacity.then_some(GENERATION_CAPACITY_SCOPE),
            next_action: capacity.then_some(GENERATION_CAPACITY_NEXT_ACTION),
            file_failure,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use codevetra_agent::PipelineFileFailure;
    use codevetra_config::ProjectConfigError;
    use codevetra_domain::NormalizedPath;

    #[test]
    fn direct_cli_progress_stall_message_includes_the_qualified_stable_code() {
        let error = ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Resolve,
            reason: PipelineFailureReason::ProgressStalled,
        };
        let message = direct_index_failure_message(&error);
        assert!(message.contains("resolve/progress_stalled"));
        assert!(message.ends_with("(reason: resolve_progress_stalled)"));
    }

    #[test]
    fn a_state_from_a_newer_codevetra_keeps_its_own_code_and_recovery_choice() {
        let error = ProjectError::SchemaVersionAhead {
            binary_version: "4.0.0",
            database_schema_version: 41,
            supported_schema_version: 40,
        };
        let message = direct_index_failure_message(&error);
        assert!(message.contains("newer CodeVetra (contract V41)"));
        assert!(message.contains("Upgrade, or move this state aside and reindex"));
        assert!(message.ends_with("(reason: schema_version_ahead)"));
    }

    #[test]
    fn direct_cli_capacity_failure_names_the_bound_scope_and_next_action() {
        let error = ProjectError::IndexStageFailedWithReason {
            stage: PipelineStage::Resolve,
            reason: PipelineFailureReason::GenerationCapacityExceeded,
        };
        let message = direct_index_failure_message(&error);
        assert!(message.contains("resolve_generation_capacity_exceeded"));
        assert!(message.contains(GENERATION_CAPACITY_LIMIT));
        assert!(message.contains(GENERATION_CAPACITY_SCOPE));
        assert!(!message.contains("generationStorage=postgres"));
        assert!(message.contains("native working limits"));
        assert!(message.contains("8589934592 bytes (8 GiB)"));
        assert!(message.contains("exclude machine-generated or compiled artifacts"));
        assert!(!message.contains("raise maxGenerationBytes"));

        let encoded = direct_index_failure_json(DirectIndexFailureInput {
            failure: &IndexFailure::from(error),
            previous_generation_visible: Some(true),
        })
        .unwrap_or_else(|serialization| {
            panic!("capacity failure JSON was unavailable: {serialization}")
        });
        let report: serde_json::Value = serde_json::from_str(&encoded)
            .unwrap_or_else(|error| panic!("capacity failure JSON was invalid: {error}"));
        assert_eq!(
            report["error"]["code"],
            "resolve_generation_capacity_exceeded"
        );
        assert_eq!(report["error"]["capacity_limit"], GENERATION_CAPACITY_LIMIT);
        assert_eq!(report["error"]["capacity_scope"], GENERATION_CAPACITY_SCOPE);
        assert!(
            report["error"]["next_action"]
                .as_str()
                .is_some_and(|action| action.contains("maxGenerationBytes"))
        );
    }

    #[test]
    fn direct_cli_configuration_failure_names_the_field_range_and_stable_code() {
        let error =
            ProjectError::ProjectConfiguration(ProjectConfigError::NumericFieldOutOfRange {
                field: "maxGenerationBytes",
                minimum: 1,
                maximum: 8_589_934_592,
            });
        let message = direct_index_failure_message(&error);
        assert!(message.contains("`maxGenerationBytes`"));
        assert!(message.contains("8589934592"));
        let encoded = direct_index_failure_json(DirectIndexFailureInput {
            failure: &IndexFailure::from(error),
            previous_generation_visible: Some(false),
        })
        .unwrap_or_else(|serialization| panic!("config JSON failed: {serialization}"));
        let report: serde_json::Value = serde_json::from_str(&encoded)
            .unwrap_or_else(|serialization| panic!("config JSON was invalid: {serialization}"));
        assert_eq!(report["error"]["code"], "project_configuration_invalid");
        assert!(
            report["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("maxGenerationBytes"))
        );
    }

    fn failure_report(input: DirectIndexFailureInput<'_>) -> serde_json::Value {
        let encoded = direct_index_failure_json(input)
            .unwrap_or_else(|serialization| panic!("failure JSON failed: {serialization}"));
        serde_json::from_str(&encoded)
            .unwrap_or_else(|serialization| panic!("failure JSON was invalid: {serialization}"))
    }

    #[test]
    fn a_busy_schema_reaches_index_json_as_its_own_retryable_code() {
        // `upgrade --apply` reads this code from the index child's stderr to
        // report contention instead of a permanent `blocked` index step.
        let report = failure_report(DirectIndexFailureInput {
            failure: &IndexFailure::from(ProjectError::SchemaBusy),
            previous_generation_visible: None,
        });
        assert_eq!(report["error"]["code"], SCHEMA_BUSY_CODE);
        assert!(report["error"]["previous_generation_visible"].is_null());
        let message = direct_index_failure_message(&ProjectError::SchemaBusy);
        assert!(message.contains("MCP server started from an older binary"));
        assert!(message.contains("Restart or stop that process"));
        assert!(message.ends_with("(reason: schema_busy)"));
    }

    #[test]
    fn direct_cli_cleanup_failure_is_secondary_to_the_retryable_primary_code() {
        let failure = IndexFailure::from(ProjectError::IndexLeaseBusy).with_failed_cleanup();
        let report = failure_report(DirectIndexFailureInput {
            failure: &failure,
            previous_generation_visible: Some(true),
        });
        assert_eq!(report["error"]["code"], "lease_busy");
        assert_eq!(report["error"]["previous_generation_visible"], true);
        assert_eq!(
            report["error"]["cleanup_failure"]["code"],
            "index_cleanup_failed"
        );
        assert!(
            report["error"]["cleanup_failure"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("cleanup failed"))
        );

        let message = direct_index_attempt_failure_message(&failure);
        assert!(message.starts_with(&ProjectError::IndexLeaseBusy.to_string()));
        assert!(message.contains("(reason: lease_busy); secondary failure:"));
        assert!(message.ends_with("(reason: index_cleanup_failed)"));
    }

    #[test]
    fn direct_cli_visibility_reports_observed_state_not_the_error_kind() {
        let cleanup = IndexFailure::from(ProjectError::IndexCleanupFailed);
        let visible = failure_report(DirectIndexFailureInput {
            failure: &cleanup,
            previous_generation_visible: Some(true),
        });
        assert_eq!(visible["error"]["code"], "index_cleanup_failed");
        assert_eq!(visible["error"]["previous_generation_visible"], true);
        assert!(visible["error"].get("cleanup_failure").is_none());

        let first_index = IndexFailure::from(ProjectError::IndexLeaseBusy);
        let absent = failure_report(DirectIndexFailureInput {
            failure: &first_index,
            previous_generation_visible: Some(false),
        });
        assert_eq!(absent["error"]["previous_generation_visible"], false);

        let unknown = failure_report(DirectIndexFailureInput {
            failure: &first_index,
            previous_generation_visible: None,
        });
        assert!(unknown["error"]["previous_generation_visible"].is_null());
        assert_eq!(
            direct_index_attempt_failure_message(&first_index),
            direct_index_failure_message(&ProjectError::IndexLeaseBusy)
        );
    }

    #[test]
    fn direct_cli_file_failure_is_structured_relative_and_terminal_safe() {
        let path = NormalizedPath::parse("src/broken\nfile.rs")
            .unwrap_or_else(|error| panic!("fixture path was invalid: {error}"));
        let error = ProjectError::IndexStageFileFailed {
            stage: PipelineStage::Parse,
            failure: PipelineFileFailure::new(
                path,
                PipelineFailureReason::SourceChangedDuringParse,
            ),
        };

        let message = direct_index_failure_message(&error);
        assert_eq!(message.lines().count(), 1);
        assert!(message.contains("src/broken\\nfile.rs"));
        assert!(message.ends_with("(reason: parse_source_changed)"));

        let encoded = direct_index_failure_json(DirectIndexFailureInput {
            failure: &IndexFailure::from(error),
            previous_generation_visible: Some(true),
        })
        .unwrap_or_else(|serialization| panic!("failure JSON was unavailable: {serialization}"));
        let report: serde_json::Value = serde_json::from_str(&encoded)
            .unwrap_or_else(|serialization| panic!("failure JSON was invalid: {serialization}"));
        assert_eq!(report["error"]["code"], "parse_source_changed");
        assert_eq!(report["error"]["stage"], "parse");
        assert_eq!(report["error"]["previous_generation_visible"], true);
        assert_eq!(
            report["error"]["file_failure"]["path"],
            "src/broken\nfile.rs"
        );
        assert_eq!(
            report["error"]["file_failure"]["reason"],
            "source_changed_during_parse"
        );
        assert!(
            report["error"]["file_failure"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("manifest entry"))
        );
    }
}

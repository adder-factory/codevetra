//! Keep only typed causes and validated relative paths at the watcher boundary.
use super::{
    AutoSyncFailureEvent, AutoSyncFailureState, AutoSyncState, INDEX_CLEANUP_FAILED_CODE,
    IndexFailure, ProjectError, project_error_code, unix_millis,
};
use crate::watch_policy::{self, Observation};
use codevetra_agent::{PipelineFailureReason, SourceDiscoveryError, SourceReadError};
use codevetra_domain::NormalizedPath;
use std::sync::atomic::Ordering;

pub(super) const STATUS_FAILED: &str = "status_failed";
const HISTORY_LIMIT: usize = 16;
// Allow the first normal retry and one reconciliation interval to finish.
// A further failure must not restart the window for the same outage.
const READ_RETRY_WINDOW: std::time::Duration =
    super::INITIAL_RETRY_INTERVAL.saturating_add(super::RECONCILIATION_INTERVAL);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recovery {
    Read,
    SourceChanged,
    Persistent,
}

impl AutoSyncFailureEvent {
    pub(super) fn index(attempt: &IndexFailure, observed: &Observation, at: u64) -> Self {
        let error = attempt.error();
        let stage = match error {
            ProjectError::IndexStageFileFailed { stage, .. }
            | ProjectError::IndexStageFailed { stage }
            | ProjectError::IndexStageFailedWithReason { stage, .. } => stage.as_str(),
            ProjectError::SourceReadFailed { .. } => "read",
            ProjectError::SourceScanFailed
            | ProjectError::SourceDiscoveryFailed(_)
            | ProjectError::IgnoreMarkerTooLarge(_) => "discover",
            ProjectError::SourceChangedDuringIndex => "verify_source",
            ProjectError::IndexPublicationFailed => "publish",
            ProjectError::StatusFailed | ProjectError::StatusReadFailed(_) => "status",
            _ => observed.stage,
        };
        let mut event = Self::new(
            attempt.verification_error().unwrap_or(error),
            project_error_code(error),
            stage,
            at,
        );
        event.operation_id = observed.operation_id;
        event.cleanup_code = attempt
            .cleanup_failed()
            .then_some(INDEX_CLEANUP_FAILED_CODE);
        if attempt.cleanup_failed() || attempt.record_failed() {
            event.recovery = Recovery::Persistent;
        }
        event
    }

    pub(super) fn new(
        error: &ProjectError,
        code: &'static str,
        stage: &'static str,
        at: u64,
    ) -> Self {
        Self {
            code,
            stage,
            at,
            cleanup_code: None,
            operation_id: None,
            path: relative_path(error),
            error_class: error_class(error, code),
            retry_succeeded: false,
            recovery: if edit_interrupted(error) {
                Recovery::Read
            } else if matches!(error, ProjectError::SourceChangedDuringIndex) {
                Recovery::SourceChanged
            } else {
                Recovery::Persistent
            },
        }
    }
}

fn relative_path(error: &ProjectError) -> Option<NormalizedPath> {
    match error {
        ProjectError::SourceReadFailed { path, .. } => Some(path.clone()),
        ProjectError::IndexStageFileFailed { failure, .. } => Some(failure.path().clone()),
        ProjectError::IgnoreMarkerTooLarge(marker) => marker.project_path().cloned(),
        ProjectError::ProjectConfiguration(_) => {
            NormalizedPath::parse(super::CONFIG_RELATIVE_PATH).ok()
        }
        ProjectError::ScipOverlayInvalid => {
            NormalizedPath::parse(super::SCIP_OVERLAY_RELATIVE_PATH).ok()
        }
        _ => None,
    }
}

fn error_class(error: &ProjectError, code: &'static str) -> &'static str {
    match error {
        ProjectError::StatusReadFailed(cause) | ProjectError::RetrievalFailed { cause, .. } => {
            cause.as_str()
        }
        ProjectError::SourceDiscoveryFailed(cause) => discovery_class(cause),
        ProjectError::SourceReadFailed { cause, .. } => cause.code(),
        ProjectError::IndexStageFileFailed { failure, .. } => failure
            .read_error()
            .map_or_else(|| failure.reason().as_str(), SourceReadError::code),
        ProjectError::IndexStageFailedWithReason { reason, .. } => reason.as_str(),
        ProjectError::ProjectRootUnavailable => "project_root_unavailable",
        ProjectError::DatabaseUnavailable => "database_unavailable",
        ProjectError::InvalidOptions => "invalid_options",
        ProjectError::QuerySourceChanged => "query_source_changed",
        ProjectError::StatusFailed => "status_unavailable",
        _ => super::project_index_failure_code(error).unwrap_or(code),
    }
}

const fn discovery_class(cause: &SourceDiscoveryError) -> &'static str {
    match cause {
        SourceDiscoveryError::IgnoreMarkerTooLarge(_) => codevetra_agent::IgnoreMarkerLimit::CODE,
        SourceDiscoveryError::Cancelled => "cancelled",
        SourceDiscoveryError::Changed => "source_changed",
        SourceDiscoveryError::Walk => "walk_failed",
        SourceDiscoveryError::NonUtf8Path => "non_utf8_path",
        SourceDiscoveryError::InvalidPath => "invalid_path",
        SourceDiscoveryError::Limit => "discovery_limit",
        SourceDiscoveryError::ResourceLimit => "resource_limit",
    }
}

pub(super) const fn changed_file(error: SourceReadError) -> bool {
    matches!(
        error,
        SourceReadError::Missing
            | SourceReadError::NotRegularFile
            | SourceReadError::SourceTooLarge
    )
}

fn edit_interrupted(error: &ProjectError) -> bool {
    match error {
        ProjectError::SourceReadFailed { cause, .. } => cause.may_be_edit(),
        ProjectError::IndexStageFailedWithReason { reason, .. } => {
            *reason == PipelineFailureReason::SourceChangedDuringParse
        }
        ProjectError::IndexStageFileFailed { failure, .. } => {
            failure.reason() == PipelineFailureReason::SourceChangedDuringParse
                || failure
                    .read_error()
                    .is_some_and(SourceReadError::may_be_edit)
        }
        _ => false,
    }
}

impl AutoSyncFailureState {
    pub(super) fn remember(&mut self, event: AutoSyncFailureEvent) {
        // Counters outlive the history window during sustained edits.
        match event.recovery {
            Recovery::Read => {
                self.first_interrupted_read.get_or_insert(event.at);
                self.unresolved_reads = self.unresolved_reads.saturating_add(1);
            }
            Recovery::SourceChanged => {
                self.unresolved_changes = self.unresolved_changes.saturating_add(1);
            }
            Recovery::Persistent => {}
        }
        if self.recent.len() == HISTORY_LIMIT {
            self.recent.pop_front();
        }
        self.recent.push_back(event);
    }
}

impl AutoSyncState {
    pub(super) fn recovered(&self, failure: &mut AutoSyncFailureState, now: u64) {
        let pending = std::mem::take(&mut failure.unresolved_reads);
        let reads = failure
            .first_interrupted_read
            .take()
            .and_then(|first| now.checked_sub(first))
            .filter(|age| u128::from(*age) <= READ_RETRY_WINDOW.as_millis())
            .map_or(0, |_| pending);
        let changes = std::mem::take(&mut failure.unresolved_changes);
        if reads != 0 || changes != 0 {
            self.transient_read_failures
                .fetch_add(reads, Ordering::AcqRel);
            self.recovered_source_changes
                .fetch_add(changes, Ordering::AcqRel);
            self.errors
                .fetch_sub(reads.saturating_add(changes), Ordering::AcqRel);
        }
        for event in &mut failure.recent {
            event.retry_succeeded = true;
        }
    }

    pub(super) async fn status_failure(&self, error: &ProjectError, schedule: bool) {
        let event = AutoSyncFailureEvent::new(error, STATUS_FAILED, "status", unix_millis());
        if schedule {
            // The status bucket throttles unknown revisions without consuming
            // a known revision's capacity or repeated-index-failure allowance.
            self.record_failure(super::FailedRevision::Unknown, error, event.clone());
        } else if let Ok(mut history) = self.failure.write() {
            self.errors.fetch_add(1, Ordering::AcqRel);
            history.remember(event.clone());
        }
        watch_policy::warn(self.watch_policy.as_ref(), "sync_failure", &event).await;
    }
}

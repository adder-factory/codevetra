//! Admin jobs offered as MCP tasks.
//!
//! A task is a second name for a `codevetra_admin` job. Reading or cancelling
//! it makes the same `status` or `cancel` call a client can make itself.

use codevetra_mcp::{BackgroundJob, BackgroundJobs, JobProgress, ToolCall, ToolResult};
use serde_json::{Map, Value, json};
use std::time::Duration;

use super::ADMIN_TOOL;

/// The jobs `codevetra_admin` starts.
pub(crate) struct AdminJobTasks;

/// Shared by every handler that serves or forwards `codevetra_admin`.
pub(crate) static ADMIN_JOB_TASKS: AdminJobTasks = AdminJobTasks;

impl BackgroundJobs for AdminJobTasks {
    fn started(&self, call: &ToolCall, result: &ToolResult) -> Option<BackgroundJob> {
        let action = call.arguments.get("action")?.as_str()?;
        // These two describe a job some earlier call started.
        if call.name != ADMIN_TOOL || matches!(action, "status" | "cancel") {
            return None;
        }
        let view = result.structured_content()?;
        // Newer jobs can displace one without a stated lifetime at any time.
        if view.get("status")? != "running" || retained_for(view).is_none() {
            return None;
        }
        let job_id = view.get("jobId")?.as_u64()?;
        let job_call = |action: &str| {
            let mut arguments = Map::from_iter([
                ("action".to_owned(), json!(action)),
                ("jobId".to_owned(), json!(job_id)),
            ]);
            if let Some(project) = call.arguments.get("projectPath") {
                arguments.insert("projectPath".to_owned(), project.clone());
            }
            ToolCall {
                name: ADMIN_TOOL.to_owned(),
                arguments,
            }
        };
        Some(BackgroundJob {
            status: job_call("status"),
            cancel: job_call("cancel"),
            message: format!(
                "{action} runs as admin job {job_id}; {ADMIN_TOOL} status and cancel accept that jobId"
            ),
        })
    }

    fn readable_for(&self, result: &ToolResult) -> Duration {
        result
            .structured_content()
            .and_then(retained_for)
            .unwrap_or_default()
    }

    fn progress(&self, result: &ToolResult) -> JobProgress {
        if result.is_error() {
            return match result.error_code() {
                // A conflict means another owner answers now. It never had the
                // job, and its own jobs can reuse the number.
                Some("not_found" | "conflict") => JobProgress::Forgotten,
                _ => JobProgress::Unavailable,
            };
        }
        let Some(view) = result.structured_content() else {
            return JobProgress::Unavailable;
        };
        match view.get("status").and_then(Value::as_str) {
            Some("running") => JobProgress::Working(running_message(view)),
            Some("cancelling") => JobProgress::Working("stopping".to_owned()),
            Some("succeeded") => JobProgress::Succeeded,
            Some("failed") => JobProgress::Failed,
            Some("cancelled") => JobProgress::Cancelled(unrecovered(view)),
            _ => JobProgress::Unavailable,
        }
    }
}

fn retained_for(view: &Map<String, Value>) -> Option<Duration> {
    view.get("retainedForMs")?
        .as_u64()
        .map(Duration::from_millis)
}

/// What a cancelled job could not put back, from the same fixed codes and
/// messages its status reports.
fn unrecovered(view: &Map<String, Value>) -> Option<String> {
    let mut failures = ["cleanupFailure", "overlayRollbackFailure"]
        .into_iter()
        .filter_map(|field| {
            let failure = view.get(field)?;
            let code = failure.get("code")?.as_str()?;
            let message = failure.get("message")?.as_str()?;
            Some(format!("{field} {code}: {message}"))
        })
        .collect::<Vec<_>>();
    if let Some(code) = view.get("failureRecordError").and_then(Value::as_str) {
        failures.push(format!("failureRecordError {code}"));
    }
    (!failures.is_empty()).then(|| failures.join("; "))
}

/// The pipeline stage an index job reports, or that the job runs.
fn running_message(view: &Map<String, Value>) -> String {
    view.get("progress")
        .and_then(|progress| progress.get("stage"))
        .and_then(Value::as_str)
        .map_or_else(|| "running".to_owned(), |stage| format!("running: {stage}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(action: &str) -> ToolCall {
        let Value::Object(arguments) =
            json!({"action": action, "projectPath": "/srv/projects/app", "force": true})
        else {
            panic!("fixture arguments are not an object");
        };
        ToolCall {
            name: ADMIN_TOOL.to_owned(),
            arguments,
        }
    }

    fn view(status: &str) -> ToolResult {
        ToolResult::text("job").with_structured_content(Map::from_iter([
            ("jobId".to_owned(), json!(7)),
            ("status".to_owned(), json!(status)),
            ("progress".to_owned(), json!({"stage": "parse"})),
            ("retainedForMs".to_owned(), json!(600_000)),
        ]))
    }

    #[test]
    fn only_a_call_that_leaves_its_own_job_running_becomes_a_task() {
        let job = ADMIN_JOB_TASKS
            .started(&call("index"), &view("running"))
            .unwrap_or_else(|| panic!("a running index is a job"));
        for (tool_call, action) in [(&job.status, "status"), (&job.cancel, "cancel")] {
            assert_eq!(tool_call.name, ADMIN_TOOL);
            assert_eq!(
                Value::Object(tool_call.arguments.clone()),
                json!({"action": action, "jobId": 7, "projectPath": "/srv/projects/app"})
            );
        }
        assert!(job.message.contains("jobId") && job.message.contains('7'));
        for (action, status) in [
            ("status", "running"),
            ("cancel", "running"),
            ("index", "succeeded"),
        ] {
            assert_eq!(ADMIN_JOB_TASKS.started(&call(action), &view(status)), None);
        }
        assert_eq!(
            ADMIN_JOB_TASKS.started(&call("doctor"), &ToolResult::text("done")),
            None
        );
        let displaceable = ToolResult::text("job").with_structured_content(Map::from_iter([
            ("jobId".to_owned(), json!(7)),
            ("status".to_owned(), json!("running")),
        ]));
        assert_eq!(ADMIN_JOB_TASKS.started(&call("index"), &displaceable), None);
    }

    #[test]
    fn a_cancelled_job_says_what_it_could_not_restore() {
        let mut fields = Map::from_iter([
            ("status".to_owned(), json!("cancelled")),
            (
                "overlayRollbackFailure".to_owned(),
                json!({"code": "scip_overlay_rollback_failed", "message": "Import it again."}),
            ),
        ]);
        let cancelled = |fields: &Map<String, Value>| {
            ADMIN_JOB_TASKS
                .progress(&ToolResult::text("job").with_structured_content(fields.clone()))
        };
        assert_eq!(
            cancelled(&fields),
            JobProgress::Cancelled(Some(
                "overlayRollbackFailure scip_overlay_rollback_failed: Import it again.".to_owned()
            ))
        );
        fields.insert(
            "failureRecordError".to_owned(),
            json!("index_failure_record_unavailable"),
        );
        let JobProgress::Cancelled(Some(outcome)) = cancelled(&fields) else {
            panic!("the outcome is missing");
        };
        assert!(
            outcome.ends_with("; failureRecordError index_failure_record_unavailable"),
            "{outcome}"
        );
    }

    #[test]
    fn every_job_status_has_one_task_state() {
        for (status, progress) in [
            ("running", JobProgress::Working("running: parse".to_owned())),
            ("cancelling", JobProgress::Working("stopping".to_owned())),
            ("succeeded", JobProgress::Succeeded),
            ("failed", JobProgress::Failed),
            ("cancelled", JobProgress::Cancelled(None)),
            ("a later status", JobProgress::Unavailable),
        ] {
            assert_eq!(ADMIN_JOB_TASKS.progress(&view(status)), progress);
        }
    }

    #[test]
    fn a_job_of_a_replaced_owner_is_gone_but_an_unreachable_owner_keeps_its_jobs()
    -> Result<(), Box<dyn std::error::Error>> {
        for (code, progress) in [
            ("not_found", JobProgress::Forgotten),
            ("conflict", JobProgress::Forgotten),
            ("unavailable", JobProgress::Unavailable),
            ("timeout", JobProgress::Unavailable),
        ] {
            let error: ToolResult = serde_json::from_value(json!({
                "content": [], "isError": true, "_meta": {"code": code}
            }))?;
            assert_eq!(ADMIN_JOB_TASKS.progress(&error), progress, "{code}");
        }
        Ok(())
    }
}

//! Poll and cancel an explicitly started job on the existing project owner.

use super::owner::{OwnerClient, REPLY_HEADROOM_MILLIS};
use codevetra_mcp::{ToolCall, ToolCallContext, ToolError, ToolErrorCode, ToolResult};
use serde_json::{Map, Value};
use std::{path::Path, time::Duration};

const POLL: Duration = Duration::from_millis(100);
const DRAIN: Duration = Duration::from_secs(30);

/// Poll and cancel jobs within one project owner's routing scope.
pub(crate) struct RemoteJobs<'a> {
    root: &'a Path,
}

impl<'a> RemoteJobs<'a> {
    pub(crate) const fn new(root: &'a Path) -> Self {
        Self { root }
    }
    pub(crate) async fn run(
        self,
        initial: ToolCall,
        context: ToolCallContext,
        progress: impl FnMut(&Value),
    ) -> Result<ToolResult, String> {
        let client = self.connect().await?;
        self.run_connected(client, initial, context, progress).await
    }

    /// Send the initial call on the socket that supplied the caller's peer credentials.
    pub(crate) async fn run_connected(
        self,
        client: OwnerClient,
        initial: ToolCall,
        context: ToolCallContext,
        mut progress: impl FnMut(&Value),
    ) -> Result<ToolResult, String> {
        let observe_only = is_status_request(&initial);
        let (owner, result) = client
            .call_owned(initial, context.clone(), None)
            .await
            .map_err(|error| error.wire_message().to_owned())?;
        if observe_only {
            return Ok(result);
        }
        let Some((job, status)) = identity(&result) else {
            return Ok(result);
        };
        if !active(status) {
            return Ok(result);
        }
        let mut previous = None;
        loop {
            if context.should_stop() {
                return self.stop(job, &owner).await;
            }
            tokio::select! {
                biased;
                ()=context.cancellation().cancelled()=>return self.stop(job,&owner).await,
                ()=tokio::time::sleep_until(context.deadline())=>return self.stop(job,&owner).await,
                ()=tokio::time::sleep(POLL)=>{},
            }
            let outcome = self
                .call(request("status", job), context.clone(), Some(owner.clone()))
                .await
                .map(|(_, result)| result);
            let result = match outcome {
                Ok(result) => result,
                Err(_) if should_stop_after_poll_error(&context) => {
                    return self.stop(job, &owner).await;
                }
                Err(error) => return Err(error.wire_message().to_owned()),
            };
            let value = payload(&result)?;
            if let Some(observed) = value.get("progress")
                && previous.as_ref() != Some(observed)
            {
                progress(observed);
                previous = Some(observed.clone());
            }
            let (_, status) = identity(&result)
                .ok_or_else(|| "native owner returned malformed job status".to_owned())?;
            if !active(status) {
                return Ok(result);
            }
        }
    }
}

fn should_stop_after_poll_error(context: &ToolCallContext) -> bool {
    // The owner can report either timeout or unavailability at its work
    // deadline. Compare the time left at the same precision as the wire.
    let remaining = context
        .deadline()
        .saturating_duration_since(tokio::time::Instant::now());
    context.cancellation().is_cancelled()
        || remaining.as_millis() <= u128::from(REPLY_HEADROOM_MILLIS)
}

pub(crate) fn is_status_request(call: &ToolCall) -> bool {
    call.name == "codevetra_status"
        || (call.name == "codevetra_admin"
            && call.arguments.get("action").and_then(Value::as_str) == Some("status"))
}

impl RemoteJobs<'_> {
    async fn stop(&self, job: u64, owner: &str) -> Result<ToolResult, String> {
        let context = ToolCallContext::local(DRAIN);
        let (_, mut result) = self
            .call(request("cancel", job), context.clone(), Some(owner.to_owned()))
            .await
            .map_err(|error| cancellation_failure(&error, "native job cancellation could not be acknowledged. The prior job outcome is unverified."))?;
        loop {
            let (_, status) = identity(&result)
                .ok_or_else(|| "native owner returned malformed cancellation status".to_owned())?;
            if !active(status) {
                return Ok(result);
            }
            if context.should_stop() {
                return Err("native job cancellation is still draining; the owner retains the admitted job and cleanup is unverified".to_owned());
            }
            tokio::time::sleep(POLL).await;
            result = self
                .call(
                    request("status", job),
                    context.clone(),
                    Some(owner.to_owned()),
                )
                .await
                .map(|(_, result)| result)
                .map_err(|error| cancellation_failure(&error, "native job cleanup could not be verified. Check codevetra_status before starting new work."))?;
        }
    }

    async fn call(
        &self,
        call: ToolCall,
        context: ToolCallContext,
        expected_owner: Option<String>,
    ) -> Result<(String, ToolResult), ToolError> {
        self.connect()
            .await
            .map_err(super::owner::transport_error)?
            .call_owned(call, context, expected_owner)
            .await
    }

    async fn connect(&self) -> Result<OwnerClient, String> {
        OwnerClient::connect(self.root)
            .await?
            .ok_or_else(|| "native project owner became unavailable".to_owned())
    }
}

fn cancellation_failure(error: &ToolError, fallback: &'static str) -> String {
    if error.code() == ToolErrorCode::Conflict {
        error.wire_message().to_owned()
    } else {
        fallback.to_owned()
    }
}

fn request(action: &str, job: u64) -> ToolCall {
    ToolCall {
        name: "codevetra_admin".to_owned(),
        arguments: Map::from_iter([
            ("action".to_owned(), Value::from(action)),
            ("jobId".to_owned(), Value::from(job)),
        ]),
    }
}
fn payload(result: &ToolResult) -> Result<Value, String> {
    serde_json::from_str(
        result
            .primary_text()
            .ok_or_else(|| "native job returned no report".to_owned())?,
    )
    .map_err(|_| "native job returned malformed report".to_owned())
}
fn identity(result: &ToolResult) -> Option<(u64, &str)> {
    let data = result.structured_content()?;
    Some((data.get("jobId")?.as_u64()?, data.get("status")?.as_str()?))
}
fn active(status: &str) -> bool {
    matches!(status, "running" | "cancelling")
}

/// A job status is a successful MCP request even when the job itself failed.
/// Preserve its full report while giving command-line callers a failure exit.
pub(crate) fn failed(result: &ToolResult) -> bool {
    result.is_error()
        || identity(result).is_some_and(|(_, status)| matches!(status, "failed" | "cancelled"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_job_failure_is_distinct_from_successful_status_transport() {
        for (status, expected) in [("succeeded", false), ("failed", true), ("cancelled", true)] {
            let report = serde_json::json!({"jobId": 7, "status": status, "cleanupFailure": {"code": "fixture"}});
            let result = ToolResult::text(report.to_string())
                .with_structured_content(report.as_object().cloned().unwrap_or_default());
            assert!(!result.is_error());
            assert_eq!(failed(&result), expected);
            assert!(
                result
                    .structured_content()
                    .is_some_and(|value| value.contains_key("cleanupFailure"))
            );
        }
    }
}

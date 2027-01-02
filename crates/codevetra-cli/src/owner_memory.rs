//! One fair admission queue for the host, including its cached project listeners.
use codevetra_mcp::{ToolCallContext, ToolError, ToolErrorCode, ToolErrorDiagnostic};
use std::sync::Arc;
use tokio::sync::{Semaphore, SemaphorePermit};

pub(crate) const BUSY_CODE: &str = "owner_busy";
const HEAVY_READS: &str = "CODEVETRA_OWNER_HEAVY_READS";
const DEFAULT_READS: u8 = 1;
const MAX_READS: u8 = 4;

#[derive(Clone)]
pub(crate) struct Budget {
    slots: Arc<Semaphore>,
    limit: u8,
}

impl Default for Budget {
    fn default() -> Self {
        Self::from_setting(None)
    }
}

impl Budget {
    pub(crate) const fn limit(&self) -> u8 {
        self.limit
    }

    pub(crate) fn configured() -> Self {
        Self::from_setting(codevetra_config::product_var(HEAVY_READS).ok().as_deref())
    }

    fn from_setting(value: Option<&str>) -> Self {
        let limit = value
            .and_then(|s| s.parse::<u8>().ok())
            .filter(|n| (1..=MAX_READS).contains(n))
            .unwrap_or(DEFAULT_READS);
        Self {
            slots: Arc::new(Semaphore::new(usize::from(limit))),
            limit,
        }
    }

    pub(crate) async fn read(
        &self,
        context: &ToolCallContext,
    ) -> Result<SemaphorePermit<'_>, ToolError> {
        // Waiters are already bounded by stdio and IPC connection admission.
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(context.deadline()) => Err(busy()),
            () = context.cancellation().cancelled() => {
                // The deadline can pass before the timer wakes the waiter.
                if tokio::time::Instant::now() >= context.deadline() {
                    return Err(busy());
                }
                Err(crate::mcp_handler::safe_error(
                    ToolErrorCode::Unavailable, "Owner read cancelled before admission"))
            }
            permit = self.slots.acquire() => permit.map_err(|_| ToolError::internal()),
        }
    }
}

fn busy() -> ToolError {
    crate::mcp_handler::safe_error(
        ToolErrorCode::Unavailable,
        "owner_busy: source scan admission is full. Retry after 1 second.",
    )
    .with_diagnostic(ToolErrorDiagnostic {
        code: BUSY_CODE,
        stage: "owner_admission",
        cause: "source_scan_queue_timeout",
        retryable: true,
        next_action: "Retry after 1 second.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn scan_waits_past_two_seconds_when_the_deadline_allows_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = Budget::from_setting(Some("1"));
        let context = ToolCallContext::local(Duration::from_secs(20));
        let held = budget.read(&context).await?;
        let release = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            drop(held);
        };
        let (permit, ()) = tokio::join!(budget.read(&context), release);
        drop(permit?);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_at_the_queue_deadline_preserves_busy_guidance()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = Budget::default();
        let holder = ToolCallContext::local(Duration::from_secs(5));
        let _held = budget.read(&holder).await?;
        // Start between timer ticks so the deadline elapses before sleep_until wakes.
        tokio::time::advance(Duration::from_micros(500)).await;
        let timeout = Duration::from_millis(500);
        let context = ToolCallContext::local(timeout);
        let read = budget.read(&context);
        tokio::pin!(read);
        assert!(futures_util::poll!(read.as_mut()).is_pending());
        tokio::time::advance(timeout).await;
        assert_eq!(tokio::time::Instant::now(), context.deadline());
        context.cancellation().cancel();
        let error = read.await.err().ok_or("scan unexpectedly admitted")?;
        let diagnostic = error.diagnostic().ok_or("missing retry guidance")?;
        assert_eq!(diagnostic.code, "owner_busy");
        assert!(diagnostic.retryable);
        assert_eq!(diagnostic.next_action, "Retry after 1 second.");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn shorter_deadlines_and_cancellation_leave_no_queued_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = Budget::from_setting(Some("1"));
        let context = ToolCallContext::local(Duration::from_secs(5));
        let held = budget.read(&context).await?;
        let short = ToolCallContext::local(Duration::from_millis(100));
        let error = budget.read(&short).await.err().ok_or("expired read")?;
        assert_eq!(
            error.diagnostic().ok_or("missing retry hint")?.code,
            "owner_busy"
        );
        let cancelled = ToolCallContext::local(Duration::from_secs(5));
        cancelled.cancellation().cancel();
        let error = budget
            .read(&cancelled)
            .await
            .err()
            .ok_or("cancelled read")?;
        assert!(error.diagnostic().is_none());
        drop(held);
        drop(budget.read(&context).await?);
        Ok(())
    }

    #[test]
    fn invalid_or_missing_concurrency_uses_one_slot() {
        for value in [None, Some(""), Some("0"), Some("5"), Some("many")] {
            assert_eq!(Budget::from_setting(value).limit, 1);
        }
        assert_eq!(Budget::from_setting(Some("4")).limit, 4);
    }
}

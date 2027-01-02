//! The `io.modelcontextprotocol/tasks` extension over a handler's own jobs.
//!
//! A tool call that leaves a background job running can answer a client that
//! declares the extension with a task handle. The task is only a second name
//! for that job: reading or cancelling it makes the handler's existing status
//! or cancel call, so the job tools keep working for every client.

use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::{ToolCall, ToolResult};

/// Extension name in client and server capabilities.
pub(crate) const TASKS_EXTENSION: &str = "io.modelcontextprotocol/tasks";
/// Tasks one connection may hold. A full table drops only tasks whose stated
/// lifetime has passed, and otherwise leaves the next job without a task.
const MAXIMUM_TASKS: usize = 32;
/// Random bytes in a task ID, written as hexadecimal.
const TASK_ID_BYTES: usize = 16;
/// How long a client is asked to wait between two reads.
const POLL_INTERVAL_MILLISECONDS: u64 = 2_000;

/// A job a completed tool call left running.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundJob {
    /// Call that reads the job.
    pub status: ToolCall,
    /// Call that cancels the job.
    pub cancel: ToolCall,
    /// What the job does, shown while it runs.
    pub message: String,
}

/// Where a job stands, read from its status call's result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobProgress {
    /// Still running, with what it is doing now.
    Working(String),
    /// Finished; the status result says what it produced.
    Succeeded,
    /// Finished without what it was asked for; the status result says why.
    Failed,
    /// Ended by a cancellation, with what it left to recover, if anything. The
    /// extension gives a cancelled task no result, so this is the only place
    /// its client can learn it.
    Cancelled(Option<String>),
    /// The handler no longer knows the job.
    Forgotten,
    /// The job could not be read now.
    Unavailable,
}

/// A handler's view of the jobs its own calls start.
pub trait BackgroundJobs: Send + Sync {
    /// The job `result` left running, if `call` started one that stays readable
    /// for a stated time.
    fn started(&self, call: &ToolCall, result: &ToolResult) -> Option<BackgroundJob>;

    /// How much longer, at least, the job in `result` can be read.
    fn readable_for(&self, result: &ToolResult) -> Duration;

    /// Where the job stands according to its status call's `result`.
    fn progress(&self, result: &ToolResult) -> JobProgress;
}

/// What a task request does to its task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskMethod {
    Get,
    Cancel,
    /// Only supplies requested input, which no task here asks for.
    Update,
}

impl TaskMethod {
    pub(crate) fn parse(method: &str) -> Option<Self> {
        match method {
            "tasks/get" => Some(Self::Get),
            "tasks/cancel" => Some(Self::Cancel),
            "tasks/update" => Some(Self::Update),
            _ => None,
        }
    }
}

/// One task handed to a client.
#[derive(Clone, Debug)]
pub(crate) struct Task {
    id: String,
    created_at: String,
    created: Instant,
    job: BackgroundJob,
}

/// What one read of a task's job found.
pub(crate) struct TaskReading {
    pub(crate) progress: JobProgress,
    /// How much longer, at least, the job can be read.
    pub(crate) readable_for: Duration,
}

impl Task {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) const fn job(&self) -> &BackgroundJob {
        &self.job
    }

    /// The handle returned in place of the tool result.
    pub(crate) fn created(&self, readable_for: Duration) -> Map<String, Value> {
        self.fields(
            ("task", "working"),
            Some(&self.job.message),
            self.lifetime(readable_for),
        )
    }

    /// Time from the task's creation to the end of its guaranteed lifetime. It
    /// grows while the job runs and then stays, so a client is never told to
    /// expect less than it was told before.
    fn lifetime(&self, readable_for: Duration) -> Duration {
        self.created.elapsed().saturating_add(readable_for)
    }

    /// The task as a `tasks/get` result, or `None` when it cannot be read.
    /// A finished job is `completed` even when it failed: the extension keeps
    /// `failed` for JSON-RPC errors, and the result carries `isError`.
    pub(crate) fn detailed(
        &self,
        reading: &TaskReading,
        mut result: Value,
    ) -> Option<Map<String, Value>> {
        let lifetime = self.lifetime(reading.readable_for);
        if reading.progress == JobProgress::Failed {
            result["isError"] = Value::Bool(true);
        }
        match &reading.progress {
            JobProgress::Working(message) => {
                Some(self.fields(("complete", "working"), Some(message), lifetime))
            }
            JobProgress::Cancelled(outcome) => {
                Some(self.fields(("complete", "cancelled"), outcome.as_deref(), lifetime))
            }
            JobProgress::Succeeded | JobProgress::Failed => {
                let mut fields = self.fields(("complete", "completed"), None, lifetime);
                fields.insert("result".to_owned(), result);
                Some(fields)
            }
            JobProgress::Forgotten | JobProgress::Unavailable => None,
        }
    }

    fn fields(
        &self,
        (result_type, status): (&str, &str),
        message: Option<&str>,
        lifetime: Duration,
    ) -> Map<String, Value> {
        let mut fields = Map::from_iter([
            ("resultType".to_owned(), json!(result_type)),
            ("taskId".to_owned(), json!(self.id)),
            ("status".to_owned(), json!(status)),
            ("createdAt".to_owned(), json!(self.created_at)),
            ("lastUpdatedAt".to_owned(), json!(now())),
            (
                "ttlMs".to_owned(),
                json!(u64::try_from(lifetime.as_millis()).unwrap_or(u64::MAX)),
            ),
            (
                "pollIntervalMs".to_owned(),
                json!(POLL_INTERVAL_MILLISECONDS),
            ),
        ]);
        if let Some(message) = message {
            fields.insert("statusMessage".to_owned(), json!(message));
        }
        fields
    }
}

/// The tasks one connection was given.
#[derive(Debug, Default)]
pub(crate) struct TaskTable {
    tasks: Vec<HeldTask>,
}

#[derive(Debug)]
struct HeldTask {
    task: Task,
    /// End of the lifetime its client was last told.
    readable_until: Option<Instant>,
}

impl TaskTable {
    /// Name `job` as a task. `None` means the table is full of tasks still owed
    /// to the client, or no unguessable ID could be made; the caller answers
    /// with the plain tool result instead.
    pub(crate) fn create(&mut self, job: BackgroundJob, readable_for: Duration) -> Option<Task> {
        if self.tasks.len() >= MAXIMUM_TASKS {
            let now = Instant::now();
            self.tasks
                .retain(|held| held.readable_until.is_none_or(|until| until > now));
        }
        if self.tasks.len() >= MAXIMUM_TASKS {
            return None;
        }
        let task = Task {
            id: random_id()?,
            created_at: now(),
            created: Instant::now(),
            job,
        };
        self.tasks.push(HeldTask {
            task: task.clone(),
            readable_until: Instant::now().checked_add(readable_for),
        });
        Some(task)
    }

    pub(crate) fn find(&self, id: &str) -> Option<Task> {
        self.tasks
            .iter()
            .find(|held| held.task.id == id)
            .map(|held| held.task.clone())
    }

    /// Keep the task for as long as its latest reading promised.
    pub(crate) fn renew(&mut self, id: &str, readable_for: Duration) {
        if let Some(held) = self.tasks.iter_mut().find(|held| held.task.id == id) {
            held.readable_until = Instant::now().checked_add(readable_for);
        }
    }

    pub(crate) fn forget(&mut self, id: &str) {
        self.tasks.retain(|held| held.task.id != id);
    }
}

fn now() -> String {
    jiff::Timestamp::now().to_string()
}

fn random_id() -> Option<String> {
    let mut bytes = [0_u8; TASK_ID_BYTES];
    getrandom::fill(&mut bytes).ok()?;
    Some(u128::from_be_bytes(bytes)).map(|id| format!("{id:032x}"))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, time::Duration};

    use serde_json::Map;

    use super::{BackgroundJob, MAXIMUM_TASKS, TaskTable};
    use crate::ToolCall;

    fn job() -> BackgroundJob {
        let call = ToolCall {
            name: "job".to_owned(),
            arguments: Map::new(),
        };
        BackgroundJob {
            status: call.clone(),
            cancel: call,
            message: "running".to_owned(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_table_drops_only_tasks_past_the_lifetime_they_stated() {
        const LIFETIME: Duration = Duration::from_secs(60);
        let mut table = TaskTable::default();
        let create = |table: &mut TaskTable| table.create(job(), LIFETIME).map(|task| task.id);
        let ids = (0..MAXIMUM_TASKS)
            .map(|_| create(&mut table).unwrap_or_else(|| panic!("no task for a free place")))
            .collect::<Vec<_>>();
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len());
        assert!(ids.iter().all(|id| id.len() == 32));
        assert_eq!(create(&mut table), None, "a live task was dropped");
        assert!(ids.iter().all(|id| table.find(id).is_some()));

        tokio::time::advance(LIFETIME / 2).await;
        table.renew(&ids[0], LIFETIME);
        tokio::time::advance(LIFETIME / 2).await;
        assert!(create(&mut table).is_some());
        assert!(table.find(&ids[0]).is_some(), "a renewed task was dropped");
        assert!(ids[1..].iter().all(|id| table.find(id).is_none()));

        table.forget(&ids[0]);
        assert!(table.find(&ids[0]).is_none());
    }
}

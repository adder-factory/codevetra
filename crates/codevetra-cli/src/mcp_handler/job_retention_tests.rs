//! A task's stated lifetime is the lifetime its job's report really has.

use std::time::Duration;

use codevetra_agent::{ProjectCancellation, ProjectError};
use codevetra_mcp::{
    BackgroundJobs, BoxToolFuture, ProtocolRevision, ProtocolServer, ServerConfig, ToolCall,
    ToolCallContext, ToolDefinition, ToolDefinitionInput, ToolHandler,
};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};

use super::{
    ADMIN_JOB_RETENTION, ADMIN_JOB_TASKS, ADMIN_RECENT_JOB_LIMIT, ADMIN_RETAINED_JOB_LIMIT,
    ADMIN_TOOL, AdminAction, AdminJobRequest, AdminJobs, json_result,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RETENTION_MS: u64 = 600_000;

/// The admin tool's job actions over the real job table. Its jobs end at once.
struct JobTool(AdminJobs);

impl ToolHandler for JobTool {
    fn tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(ToolDefinitionInput::new(
                ADMIN_TOOL,
                "Starts and reads jobs",
                json!({"type": "object"}),
            ))
            .unwrap_or_else(|error| panic!("fixture tool: {error}")),
        ]
    }

    fn call(&self, call: ToolCall, _context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            let view = if call.arguments.get("action") == Some(&json!("status")) {
                self.0
                    .status(call.arguments.get("jobId").and_then(Value::as_u64))
                    .await?
            } else {
                self.0
                    .start(AdminJobRequest {
                        action: AdminAction::Index,
                        cancellation: ProjectCancellation::new(),
                        operation: async { Ok::<_, ProjectError>(json!({"published": true})) },
                    })
                    .await?
            };
            json_result(&view)
        })
    }

    fn background_jobs(&self) -> Option<&dyn BackgroundJobs> {
        Some(&ADMIN_JOB_TASKS)
    }
}

struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Client {
    fn open() -> TestResult<Self> {
        let server = ProtocolServer::new(ServerConfig::default(), JobTool(AdminJobs::new("app")))?;
        let (near, far) = tokio::io::duplex(64 * 1_024);
        let (reader, writer) = tokio::io::split(near);
        let (input, output) = tokio::io::split(far);
        tokio::spawn(async move { server.serve(input, output).await });
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
        })
    }

    async fn request(&mut self, method: &str, mut params: Value) -> TestResult<Value> {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": ProtocolRevision::NEWEST,
            "io.modelcontextprotocol/clientCapabilities":
                {"extensions": {"io.modelcontextprotocol/tasks": {}}},
        });
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        let mut line = String::new();
        self.reader.read_line(&mut line).await?;
        Ok(serde_json::from_str(&line)?)
    }

    /// Start one job and let it finish.
    async fn run_job(&mut self) -> TestResult<Value> {
        let started = self
            .request(
                "tools/call",
                json!({"name": ADMIN_TOOL, "arguments": {"action": "index"}}),
            )
            .await?["result"]
            .take();
        tokio::time::sleep(Duration::from_millis(1)).await;
        Ok(started)
    }

    async fn read_task(&mut self, task: &Value) -> TestResult<Value> {
        self.request("tasks/get", json!({"taskId": task["taskId"]}))
            .await
    }
}

#[tokio::test(start_paused = true)]
async fn a_task_stays_readable_for_its_stated_lifetime_however_many_jobs_follow() -> TestResult {
    let mut client = Client::open()?;
    let mut tasks = Vec::new();
    for _ in 0..ADMIN_RETAINED_JOB_LIMIT {
        let task = client.run_job().await?;
        assert_eq!(task["resultType"], "task", "{task}");
        assert_eq!(task["ttlMs"], RETENTION_MS);
        tasks.push(task);
    }
    // Later jobs still run, as plain jobs that newer ones may displace.
    for _ in 0..2 * ADMIN_RECENT_JOB_LIMIT {
        let job = client.run_job().await?;
        assert_eq!(job["resultType"], "complete", "{job}");
        let view = &job["structuredContent"];
        assert_eq!(view["status"], "running", "{job}");
        assert!(view.get("retainedForMs").is_none(), "{job}");
    }
    for task in &tasks {
        let read = client.read_task(task).await?;
        assert_eq!(read["result"]["status"], "completed", "{read}");
        let report = &read["result"]["result"]["structuredContent"]["report"];
        assert_eq!(report["published"], true, "{read}");
    }

    // Past its lifetime a task makes room for a later job, and is then unknown.
    tokio::time::advance(ADMIN_JOB_RETENTION).await;
    let renewed = client.run_job().await?;
    assert_eq!(renewed["resultType"], "task", "{renewed}");
    let displaced = client.read_task(&tasks[0]).await?;
    assert_eq!(displaced["error"]["code"], -32_602, "{displaced}");
    assert_eq!(displaced["error"]["data"]["code"], "unknown_task");
    let read = client.read_task(&renewed).await?;
    assert_eq!(read["result"]["status"], "completed", "{read}");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_job_table_never_holds_more_reports_than_its_limit() -> TestResult {
    let jobs = JobTool(AdminJobs::new("app"));
    for _ in 0..3 * ADMIN_RECENT_JOB_LIMIT {
        let start = ToolCall {
            name: ADMIN_TOOL.to_owned(),
            arguments: Map::from_iter([("action".to_owned(), json!("index"))]),
        };
        jobs.call(start, ToolCallContext::local(Duration::from_secs(1)))
            .await?;
        tokio::time::sleep(Duration::from_millis(1)).await;
        let held = jobs.0.shared.state.lock().await.recent.len();
        assert!(held <= ADMIN_RECENT_JOB_LIMIT, "{held} reports are held");
    }
    Ok(())
}

//! The tasks extension: who gets a task, and how it follows the job behind it.

use std::{
    error::Error,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use codevetra_mcp::{
    BackgroundJob, BackgroundJobs, BoxToolFuture, JobProgress, ProtocolRevision, ProtocolServer,
    ServerConfig, ToolCall, ToolCallContext, ToolDefinition, ToolDefinitionInput, ToolError,
    ToolErrorCode, ToolHandler, ToolResult,
};
use serde as _;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf},
    time::timeout,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const TASKS: &str = "io.modelcontextprotocol/tasks";
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

/// A job tool whose one job is in whatever state the test puts it in.
#[derive(Clone)]
struct Jobs {
    state: Arc<Mutex<&'static str>>,
}

/// How long a job can still be read: fixed while it runs, less afterwards.
const READABLE: Duration = Duration::from_secs(600);
const READABLE_AFTER_END: Duration = Duration::from_secs(590);

impl Jobs {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new("running")),
        }
    }

    fn set(&self, state: &'static str) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    fn get(&self) -> &'static str {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ToolHandler for Jobs {
    fn tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(ToolDefinitionInput::new(
                "job",
                "Starts, reads and cancels one job",
                json!({"type": "object", "properties": {"action": {"type": "string"}}}),
            ))
            .unwrap_or_else(|error| panic!("fixture tool: {error}")),
        ]
    }

    fn call(&self, call: ToolCall, _context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            if call.arguments.get("action") == Some(&json!("cancel")) {
                self.set("cancelled");
            }
            if self.get() == "forgotten" {
                return Err(ToolError::safe(ToolErrorCode::NotFound, "no such job")
                    .unwrap_or_else(|error| panic!("fixture error: {error}")));
            }
            let result = ToolResult::text(self.get())
                .with_structured_content(Map::from_iter([("state".to_owned(), json!(self.get()))]));
            Ok(if call.arguments.contains_key("afterHandoff") {
                result.with_owner_change()
            } else {
                result
            })
        })
    }

    fn background_jobs(&self) -> Option<&dyn BackgroundJobs> {
        Some(self)
    }
}

impl BackgroundJobs for Jobs {
    fn started(&self, call: &ToolCall, _result: &ToolResult) -> Option<BackgroundJob> {
        let job_call = |action: &str| ToolCall {
            name: "job".to_owned(),
            arguments: Map::from_iter([("action".to_owned(), json!(action))]),
        };
        (call.arguments.get("action") == Some(&json!("start"))).then(|| BackgroundJob {
            status: job_call("status"),
            cancel: job_call("cancel"),
            message: "working on it".to_owned(),
        })
    }

    fn readable_for(&self, result: &ToolResult) -> Duration {
        if result.primary_text() == Some("running") {
            READABLE
        } else {
            READABLE_AFTER_END
        }
    }

    fn progress(&self, result: &ToolResult) -> JobProgress {
        match result.primary_text() {
            Some("running") => JobProgress::Working("halfway".to_owned()),
            Some("succeeded") => JobProgress::Succeeded,
            Some("failed") => JobProgress::Failed,
            Some("cancelled") => JobProgress::Cancelled(None),
            Some("cancelled, not restored") => {
                JobProgress::Cancelled(Some("the overlay was not restored".to_owned()))
            }
            _ if result.error_code() == Some("not_found") => JobProgress::Forgotten,
            _ => JobProgress::Unavailable,
        }
    }
}

struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    /// Declares the tasks extension on every request.
    tasks: bool,
}

impl Client {
    fn open(jobs: Jobs, tasks: bool) -> TestResult<Self> {
        let server = ProtocolServer::new(ServerConfig::default(), jobs)?;
        let (client_end, server_end) = tokio::io::duplex(64 * 1_024);
        let (reader, writer) = tokio::io::split(client_end);
        let (server_reader, server_writer) = tokio::io::split(server_end);
        tokio::spawn(async move { server.serve(server_reader, server_writer).await });
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            tasks,
        })
    }

    async fn request(&mut self, method: &str, mut params: Value) -> TestResult<Value> {
        let extensions = if self.tasks {
            json!({TASKS: {}})
        } else {
            json!({})
        };
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": ProtocolRevision::NEWEST,
            "io.modelcontextprotocol/clientCapabilities": {"extensions": extensions},
        });
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        self.send(&message).await
    }

    async fn send(&mut self, message: &Value) -> TestResult<Value> {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        let mut line = String::new();
        timeout(RESPONSE_TIMEOUT, self.reader.read_line(&mut line)).await??;
        Ok(serde_json::from_str(&line)?)
    }

    async fn start(&mut self) -> TestResult<Value> {
        self.request(
            "tools/call",
            json!({"name": "job", "arguments": {"action": "start"}}),
        )
        .await
    }
}

#[tokio::test]
async fn a_started_job_is_a_task_that_follows_it_to_its_result() -> TestResult {
    let jobs = Jobs::new();
    let mut client = Client::open(jobs.clone(), true)?;
    let discovered = client.request("server/discover", json!({})).await?;
    assert_eq!(
        discovered["result"]["capabilities"],
        json!({"tools": {}, "extensions": {TASKS: {}}})
    );

    let created = client.start().await?["result"].take();
    assert_eq!(created["resultType"], "task");
    assert_eq!(created["status"], "working");
    assert_eq!(created["statusMessage"], "working on it");
    assert_eq!(created["ttlMs"], 600_000);
    assert!(created["pollIntervalMs"].is_u64());
    assert!(created.get("content").is_none());
    for field in ["createdAt", "lastUpdatedAt"] {
        assert!(
            created[field]
                .as_str()
                .is_some_and(|time| time.ends_with('Z'))
        );
    }
    let task = json!({"taskId": created["taskId"]});

    let working = client.request("tasks/get", task.clone()).await?;
    assert_eq!(working["result"]["resultType"], "complete");
    assert_eq!(working["result"]["taskId"], task["taskId"]);
    assert_eq!(working["result"]["status"], "working");
    assert_eq!(working["result"]["statusMessage"], "halfway");
    assert_eq!(working["result"]["createdAt"], created["createdAt"]);

    jobs.set("succeeded");
    let completed = client.request("tasks/get", task.clone()).await?;
    assert_eq!(completed["result"]["status"], "completed");
    assert_eq!(
        completed["result"]["result"],
        json!({
            "content": [{"type": "text", "text": "succeeded"}],
            "structuredContent": {"state": "succeeded"},
        })
    );

    // `failed` is reserved for protocol errors: a failed job is a tool error.
    jobs.set("failed");
    let failed = client.request("tasks/get", task).await?;
    assert_eq!(failed["result"]["status"], "completed");
    assert_eq!(failed["result"]["result"]["isError"], true);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_task_cancels_its_job_and_forgotten_jobs_end_it() -> TestResult {
    let jobs = Jobs::new();
    let mut client = Client::open(jobs.clone(), true)?;
    let task = json!({"taskId": client.start().await?["result"]["taskId"]});
    for (method, params) in [
        ("tasks/update", json!({"inputResponses": {}})),
        ("tasks/cancel", json!({})),
    ] {
        let mut params = params;
        params["taskId"] = task["taskId"].clone();
        let acknowledged = client.request(method, params).await?;
        assert_eq!(acknowledged["result"]["resultType"], "complete", "{method}");
        assert!(acknowledged["result"].get("status").is_none(), "{method}");
    }
    assert_eq!(jobs.get(), "cancelled");
    for (state, outcome) in [
        ("cancelled", Value::Null),
        (
            "cancelled, not restored",
            json!("the overlay was not restored"),
        ),
    ] {
        jobs.set(state);
        let cancelled = client.request("tasks/get", task.clone()).await?["result"].take();
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled["statusMessage"], outcome, "{state}");
        assert!(cancelled.get("result").is_none(), "{cancelled}");
    }

    jobs.set("forgotten");
    let mut reasons = Vec::new();
    for _ in 0..2 {
        let unknown = client.request("tasks/get", task.clone()).await?;
        assert_eq!(unknown["error"]["code"], -32_602);
        assert_eq!(unknown["error"]["data"]["code"], "unknown_task");
        reasons.push(unknown["error"]["message"].clone());
    }
    assert_eq!(reasons, ["Task not found: no such job", "Task not found"]);
    for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
        for params in [json!({"taskId": "unknown"}), json!({})] {
            let unknown = client.request(method, params).await?;
            assert_eq!(unknown["error"]["code"], -32_602, "{method}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_task_handle_still_says_that_the_owner_changed() -> TestResult {
    let mut client = Client::open(Jobs::new(), true)?;
    let plain = client.start().await?["result"].take();
    let handoff = client
        .request(
            "tools/call",
            json!({"name": "job", "arguments": {"action": "start", "afterHandoff": true}}),
        )
        .await?["result"]
        .take();
    for (handle, changed) in [(&plain, Value::Null), (&handoff, json!("true"))] {
        assert_eq!(handle["resultType"], "task");
        assert_eq!(handle["_meta"]["ownerChanged"], changed, "{handle}");
        assert!(
            handle["_meta"]["io.modelcontextprotocol/serverInfo"].is_object(),
            "{handle}"
        );
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_task_states_how_long_it_can_be_read_from_its_creation() -> TestResult {
    let jobs = Jobs::new();
    let mut client = Client::open(jobs.clone(), true)?;
    let created = client.start().await?["result"].take();
    assert_eq!(created["ttlMs"], 600_000);
    let task = json!({"taskId": created["taskId"]});
    // A running job is readable for the full time after every read.
    for elapsed in [60_000, 120_000] {
        tokio::time::advance(Duration::from_secs(60)).await;
        let working = client.request("tasks/get", task.clone()).await?;
        assert_eq!(working["result"]["ttlMs"], 600_000 + elapsed);
    }
    jobs.set("succeeded");
    tokio::time::advance(Duration::from_secs(10)).await;
    let completed = client.request("tasks/get", task).await?;
    assert_eq!(completed["result"]["ttlMs"], 720_000);
    Ok(())
}

#[tokio::test]
async fn clients_without_the_extension_keep_the_job_tool_and_get_no_tasks() -> TestResult {
    let mut client = Client::open(Jobs::new(), false)?;
    let started = client.start().await?;
    assert_eq!(started["result"]["resultType"], "complete");
    assert_eq!(started["result"]["structuredContent"]["state"], "running");
    for method in ["tasks/get", "tasks/cancel", "tasks/update"] {
        let refused = client.request(method, json!({"taskId": "any"})).await?;
        assert_eq!(refused["error"]["code"], -32_021, "{method}");
        assert_eq!(
            refused["error"]["data"],
            json!({"requiredCapabilities": {"extensions": {TASKS: {}}}}),
            "{method}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_session_never_gets_tasks() -> TestResult {
    let mut client = Client::open(Jobs::new(), true)?;
    let initialized = client
        .send(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": ProtocolRevision::NEWEST_INITIALIZE,
                "capabilities": {"extensions": {TASKS: {}}},
                "clientInfo": {"name": "fixture", "version": "1.0"},
            }}),
        )
        .await?;
    assert_eq!(initialized["result"]["capabilities"], json!({"tools": {}}));
    client
        .writer
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await?;
    let started = client
        .send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "job", "arguments": {"action": "start"}}}))
        .await?;
    assert_eq!(started["result"]["structuredContent"]["state"], "running");
    let unknown = client
        .send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tasks/get",
            "params": {"taskId": "any"}}))
        .await?;
    assert_eq!(unknown["error"]["code"], -32_601);
    Ok(())
}

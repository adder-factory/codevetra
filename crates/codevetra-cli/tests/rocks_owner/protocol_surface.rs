//! What MCP clients see is the same from the owner and from a forwarding server.
use super::read_only::McpProcess;
use serde_json::{Value, json};
use std::{collections::BTreeSet, error::Error, path::Path, time::Duration};

type TestResult = Result<(), Box<dyn Error>>;

const SERVE: [&str; 5] = ["serve", "--mcp", "--profile", "full", "--no-auto-sync"];
const LOADED_AT_STARTUP: [&str; 6] = [
    "codevetra_context",
    "codevetra_files",
    "codevetra_find",
    "codevetra_graph",
    "codevetra_node",
    "codevetra_status",
];

async fn owner_and_forwarder(root: &Path) -> Result<[McpProcess; 2], Box<dyn Error>> {
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    Ok([
        McpProcess::open(root, &SERVE).await?,
        McpProcess::open(root, &SERVE).await?,
    ])
}

/// Each tool's name with the metadata it carries.
fn metadata(listed: &Value) -> Vec<(&str, &Value)> {
    listed["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| Some((tool["name"].as_str()?, tool.get("_meta")?)))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarding_server_lists_the_owners_tools_with_their_startup_hints() -> TestResult {
    let project = tempfile::tempdir()?;
    let [mut owner, mut forwarder] = owner_and_forwarder(project.path()).await?;
    let listed = owner.request("tools/list", json!({})).await?;
    assert_eq!(
        listed["result"],
        forwarder.request("tools/list", json!({})).await?["result"]
    );
    let hint = json!({"anthropic/alwaysLoad": true});
    assert_eq!(
        metadata(&listed),
        LOADED_AT_STARTUP.map(|name| (name, &hint)).to_vec()
    );
    forwarder.close().await?;
    owner.close().await
}

/// Start an index as a task and follow it to its end.
async fn index_as_a_task(server: &mut McpProcess) -> Result<Value, Box<dyn Error>> {
    let client = json!({"extensions": {"io.modelcontextprotocol/tasks": {}}});
    let started = server
        .request_as(
            "tools/call",
            json!({"name": "codevetra_admin", "arguments": {"action": "index", "force": true}}),
            client.clone(),
        )
        .await?;
    let task = &started["result"];
    assert_eq!(task["resultType"], "task", "{started}");
    assert_eq!(task["status"], "working", "{started}");
    let finished = async {
        loop {
            let read = server
                .request_as(
                    "tasks/get",
                    json!({"taskId": task["taskId"]}),
                    client.clone(),
                )
                .await?;
            if read["result"]["status"] != "working" {
                return Ok::<_, Box<dyn Error>>(read);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), finished).await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_job_is_a_task_from_the_owner_and_from_a_forwarding_server() -> TestResult {
    let project = tempfile::tempdir()?;
    let mut servers = owner_and_forwarder(project.path()).await?;
    for server in &mut servers {
        let finished = index_as_a_task(server).await?;
        let task = &finished["result"];
        assert_eq!(task["status"], "completed", "{finished}");
        assert_ne!(task["result"]["isError"], true, "{finished}");
        assert_eq!(
            task["result"]["structuredContent"]["status"], "succeeded",
            "{finished}"
        );
    }
    let [owner, forwarder] = servers;
    forwarder.close().await?;
    owner.close().await
}

/// Source with a distinct line at every position, longer than one partial read.
fn long_source() -> String {
    (0..40)
        .map(|index| format!("pub fn step_{index:02}() {{}}\n"))
        .collect::<Vec<_>>()
        .concat()
}

/// Read `long.rs` to its end as a client that sees only text: the source is the
/// first block, and where to continue has to be in another one.
async fn read_by_text(client: &mut McpProcess) -> Result<String, Box<dyn Error>> {
    let mut read = String::new();
    for _ in 0..20 {
        let reply = client
            .exchange(
                "tools/call",
                json!({"name": "codevetra_files", "arguments": {
                    "format": "read", "file": "long.rs",
                    "byteOffset": read.len(), "byteLimit": 200
                }}),
            )
            .await?;
        let result = &reply["result"];
        assert!(result["structuredContent"].is_null(), "{reply}");
        let facts = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|block| serde_json::from_str::<Value>(block["text"].as_str()?).ok())
            .next_back()
            .ok_or_else(|| format!("no facts in the text: {reply}"))?;
        assert_eq!(facts["freshness"], "current", "{reply}");
        let source = &facts["evidence"]["source"];
        let end = source["excerpt"]["endByte"]
            .as_u64()
            .ok_or_else(|| format!("nowhere to continue from: {reply}"))?;
        let end = usize::try_from(end)?;
        assert!(end > read.len(), "{reply}");
        let source_text = long_source();
        let part = source_text.get(read.len()..end).ok_or("range")?;
        let shown = result["content"][0]["text"].as_str().unwrap_or_default();
        assert!(shown.contains(part.trim_end()), "{reply}");
        read.push_str(part);
        if read.len() == source_text.len() {
            return Ok(read);
        }
    }
    Err("the source never ended".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_structured_results_can_continue_a_partial_read() -> TestResult {
    let project = tempfile::tempdir()?;
    std::fs::write(project.path().join("long.rs"), long_source())?;
    super::cli(project.path(), &["index", "--format", "json"]).await?;
    for revision in ["2024-11-05", "2025-03-26"] {
        let mut client = McpProcess::open_as(project.path(), &SERVE, revision).await?;
        assert_eq!(
            read_by_text(&mut client).await?,
            long_source(),
            "{revision}"
        );
        client.close().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_server_answers_embedding_status_without_starting_a_job() -> TestResult {
    let project = tempfile::tempdir()?;
    let arguments = [&SERVE[..], &["--no-write-tools"]].concat();
    std::fs::write(project.path().join("lib.rs"), "pub fn original() {}\n")?;
    super::cli(project.path(), &["index", "--format", "json"]).await?;
    let mut server = McpProcess::open(project.path(), &arguments).await?;
    let probed = server
        .call("codevetra_admin", json!({"action": "embedding-status"}))
        .await?;
    let answer = &probed["result"]["structuredContent"];
    assert_eq!(answer["status"], "succeeded", "{probed}");
    assert_eq!(answer["report"]["state"], "not_configured", "{probed}");
    assert!(answer["jobId"].is_null(), "{probed}");
    let jobs = server
        .call("codevetra_admin", json!({"action": "status"}))
        .await?;
    assert_eq!(jobs["result"]["isError"], true, "{jobs}");
    assert_eq!(
        jobs["result"]["_meta"]["code"], "not_ready",
        "a job was started: {jobs}"
    );
    server.close().await
}

/// Every `codevetra_` tool name in a text.
fn tool_names(text: &str) -> BTreeSet<String> {
    text.split(|letter: char| !(letter.is_ascii_lowercase() || letter == '_'))
        .filter(|word| word.starts_with("codevetra_"))
        .map(str::to_owned)
        .collect()
}

/// The guidance names only listed tools, and a hidden one says where it is.
async fn assert_guidance_fits_the_profile(server: &mut McpProcess) -> TestResult {
    let listed = server.request("tools/list", json!({})).await?;
    let offered = listed["result"]["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect::<BTreeSet<_>>();
    assert!(!offered.contains("codevetra_admin"), "{offered:?}");
    let discovered = server.request("server/discover", json!({})).await?;
    let playbook = server.call("codevetra_playbook", json!({})).await?;
    for text in [
        &discovered["result"]["instructions"],
        &playbook["result"]["content"][0]["text"],
    ] {
        let named = tool_names(text.as_str().ok_or("guidance missing")?);
        assert!(named.contains("codevetra_status"), "{text}");
        assert!(named.is_subset(&offered), "{text}");
    }
    let hidden = server
        .call("codevetra_admin", json!({"action": "status"}))
        .await?;
    assert_eq!(hidden["error"]["data"]["code"], "unknown_tool", "{hidden}");
    let message = hidden["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.ends_with("profiles with it: full, core"),
        "{hidden}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrow_profile_gets_guidance_for_its_own_tools() -> TestResult {
    let project = tempfile::tempdir()?;
    let [mut owner, forwarder] = owner_and_forwarder(project.path()).await?;
    forwarder.close().await?;
    for profile in ["coding", "review", "read-only"] {
        let arguments = ["serve", "--mcp", "--profile", profile, "--no-auto-sync"];
        let mut client = McpProcess::open(project.path(), &arguments).await?;
        assert_guidance_fits_the_profile(&mut client).await?;
        client.close().await?;
    }
    assert_eq!(
        owner.call("codevetra_status", json!({})).await?["error"],
        Value::Null
    );
    owner.close().await?;
    let arguments = ["serve", "--mcp", "--profile", "coding", "--no-auto-sync"];
    let mut alone = McpProcess::open(project.path(), &arguments).await?;
    assert_guidance_fits_the_profile(&mut alone).await?;
    alone.close().await
}

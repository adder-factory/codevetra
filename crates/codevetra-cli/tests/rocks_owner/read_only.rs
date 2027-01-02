//! A secondary MCP host must retain its own branch authorization ceiling.

use super::*;
use serde_json::json;
use tokio::process::ChildStdout;

pub(super) struct McpProcess {
    pub(super) child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl McpProcess {
    pub(super) async fn open(root: &Path, arguments: &[&str]) -> Result<Self, Box<dyn Error>> {
        let child = command(root, arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut process = Self::from_child(child)?;
        let ready = process.request("server/discover", json!({})).await?;
        assert!(ready["result"].is_object(), "MCP discovery failed: {ready}");
        Ok(process)
    }

    pub(super) fn from_child(mut child: Child) -> Result<Self, Box<dyn Error>> {
        let stdin = child.stdin.take().ok_or("MCP stdin missing")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("MCP stdout missing")?);
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    pub(super) async fn request(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn Error>> {
        self.request_as(method, params, json!({})).await
    }

    /// Send one request from a client that declares `capabilities`.
    pub(super) async fn request_as(
        &mut self,
        method: &str,
        mut params: Value,
        capabilities: Value,
    ) -> Result<Value, Box<dyn Error>> {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": codevetra_mcp::ProtocolRevision::NEWEST,
            "io.modelcontextprotocol/clientInfo": {"name":"owner-read-only-test","version":"1"},
            "io.modelcontextprotocol/clientCapabilities": capabilities
        });
        self.exchange(method, params).await
    }

    /// Send one request with exactly these parameters.
    pub(super) async fn exchange(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, Box<dyn Error>> {
        self.send(&json!({"jsonrpc":"2.0","id":"call","method":method,"params":params}))
            .await?;
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(20), self.stdout.read_line(&mut line)).await??;
        let response: Value = serde_json::from_str(&line)?;
        assert_eq!(response["id"], "call");
        Ok(response)
    }

    async fn send(&mut self, message: &Value) -> Result<(), Box<dyn Error>> {
        self.stdin
            .write_all(format!("{message}\n").as_bytes())
            .await?;
        Ok(())
    }

    /// Start a server for a client that knows only an older revision.
    pub(super) async fn open_as(
        root: &Path,
        arguments: &[&str],
        revision: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let child = command(root, arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut process = Self::from_child(child)?;
        let agreed = process
            .exchange(
                "initialize",
                json!({
                    "protocolVersion": revision,
                    "capabilities": {},
                    "clientInfo": {"name": "older-client", "version": "1"}
                }),
            )
            .await?;
        assert_eq!(agreed["result"]["protocolVersion"], revision, "{agreed}");
        process
            .send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(process)
    }

    pub(super) async fn call(
        &mut self,
        name: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn Error>> {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
            .await
    }

    pub(super) async fn close(mut self) -> Result<(), Box<dyn Error>> {
        self.stdin.shutdown().await?;
        drop(self.stdin);
        assert!(
            tokio::time::timeout(Duration::from_secs(20), self.child.wait())
                .await??
                .success()
        );
        Ok(())
    }
}

/// A read-only profile hides the tools that can write. A write gate keeps them
/// listed and refuses only their mutating branches.
async fn assert_proxy_changes_nothing(
    proxy: &mut McpProcess,
    note_id: u64,
    lists_notes: bool,
) -> Result<(), Box<dyn Error>> {
    let listed = proxy
        .call("codevetra_note", json!({"action":"list"}))
        .await?;
    if lists_notes {
        assert_ne!(listed["result"]["isError"], true, "{listed}");
        assert_eq!(
            listed["result"]["structuredContent"]["result"][0]["id"],
            note_id
        );
    } else {
        assert_eq!(listed["error"]["data"]["code"], "unknown_tool", "{listed}");
    }
    for (name, arguments) in [
        (
            "codevetra_note",
            json!({"action":"add","text":"forbidden proxy note"}),
        ),
        ("codevetra_note", json!({"action":"delete","id":note_id})),
        ("codevetra_admin", json!({"action":"index"})),
    ] {
        let denied = proxy.call(name, arguments).await?;
        assert!(
            if lists_notes {
                denied.to_string().contains("read-only write gate")
            } else {
                denied["error"]["data"]["code"] == "unknown_tool"
            },
            "the mutation was not refused at the proxy's own ceiling: {denied}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_native_owner_cannot_expand_a_read_only_proxy_branch_ceiling()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    let mut full = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(root, &["index", "--format", "json"]).await?;
    let added = full
        .call(
            "codevetra_note",
            json!({"action":"add","text":"authorized durable note"}),
        )
        .await?;
    assert!(
        added["error"].is_null() && added["result"]["isError"] != true,
        "authorized owner write failed: {added}"
    );
    let note_id = added["result"]["structuredContent"]["artifact"]["id"]
        .as_u64()
        .ok_or("note id missing")?;
    let initial =
        cli(root, &["status", "--json"]).await?["project"]["snapshot"]["current"]["generation_id"]
            .clone();
    std::fs::write(root.join("lib.rs"), "pub fn changed_source() {}\n")?;

    for (arguments, lists_notes) in [
        (
            vec!["serve", "--mcp", "--profile", "read-only", "--no-auto-sync"],
            false,
        ),
        (
            vec![
                "serve",
                "--mcp",
                "--profile",
                "full",
                "--no-write-tools",
                "--no-auto-sync",
            ],
            true,
        ),
    ] {
        let mut proxy = McpProcess::open(root, &arguments).await?;
        assert_proxy_changes_nothing(&mut proxy, note_id, lists_notes).await?;
        proxy.close().await?;
    }
    let listed = full
        .call("codevetra_note", json!({"action":"list"}))
        .await?;
    let notes = listed["result"]["structuredContent"]["result"]
        .as_array()
        .ok_or("notes missing")?;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["id"], note_id);
    assert_eq!(notes[0]["body"], "authorized durable note");
    full.close().await?;
    let reopened = cli(root, &["status", "--json"]).await?;
    assert_eq!(reopened["project"]["fresh"], false);
    assert_eq!(
        reopened["project"]["snapshot"]["current"]["generation_id"],
        initial
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_macro_cannot_reenable_a_tool_disabled_after_owner_restart()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    let mut full = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(root, &["index", "--format", "json"]).await?;
    let saved = full.call("codevetra_session", json!({"action":"macro_save","name":"refresh-index","steps":[{"tool":"codevetra_admin","args":{"action":"index"}}]})).await?;
    assert!(
        saved["error"].is_null() && saved["result"]["isError"] != true,
        "macro save failed: {saved}"
    );
    let initial =
        cli(root, &["status", "--json"]).await?["project"]["snapshot"]["current"]["generation_id"]
            .clone();
    full.close().await?;
    std::fs::write(root.join("lib.rs"), "pub fn changed_source() {}\n")?;
    let mut restricted = McpProcess::open(
        root,
        &[
            "serve",
            "--mcp",
            "--profile",
            "full",
            "--no-auto-sync",
            "--disable-tool",
            "codevetra_admin",
        ],
    )
    .await?;
    let replayed = restricted
        .call(
            "codevetra_session",
            json!({"action":"macro_run","name":"refresh-index"}),
        )
        .await?;
    assert!(
        replayed["error"].is_null() && replayed["result"]["isError"] != true,
        "macro run failed outside its step: {replayed}"
    );
    let report = &replayed["result"]["structuredContent"];
    assert_eq!(
        report["successfulSteps"], 0,
        "disabled tool ran: {replayed}"
    );
    assert_eq!(report["failedSteps"], 1);
    assert!(
        report["steps"][0]["output"]
            .as_str()
            .is_some_and(|text| text.contains("authorization ceiling"))
    );
    restricted.close().await?;
    let reopened = cli(root, &["status", "--json"]).await?;
    assert_eq!(reopened["project"]["fresh"], false);
    assert_eq!(
        reopened["project"]["snapshot"]["current"]["generation_id"],
        initial
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_proxy_cannot_run_a_disabled_tool_through_a_full_owners_macro()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    let mut full = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(root, &["index", "--format", "json"]).await?;
    for (name, tool, arguments) in [
        (
            "refresh-index",
            "codevetra_admin",
            json!({"action":"index"}),
        ),
        ("read-notes", "codevetra_note", json!({"action":"list"})),
    ] {
        let saved = full
            .call(
                "codevetra_session",
                json!({"action":"macro_save","name":name,"steps":[{"tool":tool,"args":arguments}]}),
            )
            .await?;
        assert!(
            saved["error"].is_null() && saved["result"]["isError"] != true,
            "macro save failed: {saved}"
        );
    }
    let initial =
        cli(root, &["status", "--json"]).await?["project"]["snapshot"]["current"]["generation_id"]
            .clone();
    std::fs::write(root.join("lib.rs"), "pub fn changed_source() {}\n")?;
    let mut restricted = McpProcess::open(
        root,
        &[
            "serve",
            "--mcp",
            "--profile",
            "full",
            "--no-auto-sync",
            "--disable-tool",
            "codevetra_admin",
        ],
    )
    .await?;
    let permitted = restricted
        .call(
            "codevetra_session",
            json!({"action":"macro_run","name":"read-notes"}),
        )
        .await?;
    assert_eq!(
        permitted["result"]["structuredContent"]["successfulSteps"], 1,
        "permitted nested tool was rejected: {permitted}"
    );
    let denied = restricted
        .call(
            "codevetra_session",
            json!({"action":"macro_run","name":"refresh-index"}),
        )
        .await?;
    let report = &denied["result"]["structuredContent"];
    assert_eq!(
        report["successfulSteps"], 0,
        "disabled proxy tool ran: {denied}"
    );
    assert_eq!(report["failedSteps"], 1);
    assert!(
        report["steps"][0]["output"]
            .as_str()
            .is_some_and(|text| text.contains("authorization ceiling"))
    );
    let owner_permitted = full
        .call("codevetra_admin", json!({"action":"embed"}))
        .await?;
    assert!(
        owner_permitted["error"].is_null() && owner_permitted["result"]["isError"] != true,
        "proxy restrictions leaked into the full owner: {owner_permitted}"
    );
    restricted.close().await?;
    full.close().await?;
    let reopened = cli(root, &["status", "--json"]).await?;
    assert_eq!(reopened["project"]["fresh"], false);
    assert_eq!(
        reopened["project"]["snapshot"]["current"]["generation_id"],
        initial
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_recovers_after_watch_restart_with_fresh_jobs_and_handles()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn example() {}\n")?;
    cli(root, &["index", "--format", "json"]).await?;
    let mut first = super::persistent::start_watch(root).await?;
    let mut proxy = McpProcess::open(root, &["serve", "--mcp", "--profile", "full"]).await?;
    let offer = json!({"format":"read","file":"lib.rs","sourceReuse":"offer"});
    let original = proxy.call("codevetra_files", offer.clone()).await?;
    let handle = original["result"]["structuredContent"]["evidence"]["source"]["sourceHandle"]
        .as_str()
        .ok_or("missing source handle")?;
    let job = json!({"action":"embed"});
    let first_job = proxy.call("codevetra_admin", job.clone()).await?;
    assert_eq!(first_job["result"]["structuredContent"]["jobId"], 1);
    tokio::time::timeout(Duration::from_secs(20), first.kill()).await??;
    let mut second = super::persistent::start_watch(root).await?;
    let recover = json!({"format":"read","sourceHandle":handle});
    let stale = proxy.call("codevetra_files", recover.clone()).await?;
    assert_eq!(stale["result"]["_meta"]["code"], "conflict", "{stale}");
    assert!(stale.to_string().contains("source handle"), "{stale}");
    let replacement = proxy.call("codevetra_admin", job).await?;
    assert_eq!(
        replacement["result"]["_meta"]["ownerChanged"], "true",
        "{replacement}"
    );
    let id = replacement["result"]["structuredContent"]["jobId"]
        .as_u64()
        .ok_or("replacement job missing")?;
    assert_ne!(id, 1);
    let rejected = proxy
        .call("codevetra_admin", json!({"action":"cancel","jobId":1}))
        .await?;
    assert_eq!(
        rejected["result"]["_meta"]["code"], "conflict",
        "{rejected}"
    );
    let latest = proxy
        .call("codevetra_admin", json!({"action":"status","jobId":id}))
        .await?;
    assert_eq!(
        latest["result"]["structuredContent"]["jobId"], id,
        "{latest}"
    );
    let stale = proxy.call("codevetra_files", recover).await?;
    assert_eq!(stale["result"]["_meta"]["code"], "conflict", "{stale}");
    let renewed = proxy.call("codevetra_files", offer).await?;
    let source = &renewed["result"]["structuredContent"]["evidence"]["source"];
    let read = proxy
        .call(
            "codevetra_files",
            json!({"format":"read","sourceHandle":source["sourceHandle"]}),
        )
        .await?;
    assert_eq!(
        read["result"]["structuredContent"]["source"]["excerpt"]["text"], "pub fn example() {}\n",
        "{read}"
    );
    proxy.close().await?;
    tokio::time::timeout(Duration::from_secs(20), second.kill()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_lived_proxy_rejects_reused_job_ids_after_owner_replacement()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let first = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    let mut proxy = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    let old = proxy
        .call("codevetra_admin", json!({"action":"embed"}))
        .await?;
    assert_eq!(
        old["result"]["structuredContent"]["jobId"], 1,
        "first job missing: {old}"
    );
    first.close().await?;
    let mut second = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    let new = second
        .call("codevetra_admin", json!({"action":"embed"}))
        .await?;
    assert_eq!(
        new["result"]["structuredContent"]["jobId"], 1,
        "replacement job missing: {new}"
    );
    for action in ["status", "cancel"] {
        let rejected = proxy
            .call("codevetra_admin", json!({"action":action,"jobId":1}))
            .await?;
        assert!(
            rejected["error"].is_object() || rejected["result"]["isError"] == true,
            "old proxy addressed replacement job: {rejected}"
        );
        assert!(
            rejected
                .to_string()
                .contains("native project owner changed"),
            "owner fence did not reject the call: {rejected}"
        );
    }
    let current = second
        .call("codevetra_admin", json!({"action":"status","jobId":1}))
        .await?;
    assert_ne!(
        current["result"]["structuredContent"]["status"], "cancelled",
        "old proxy cancelled replacement job: {current}"
    );
    proxy.close().await?;
    second.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_call_for_an_uninitialized_path_creates_no_state() -> Result<(), Box<dyn Error>>
{
    let primary = tempfile::tempdir()?;
    std::fs::write(primary.path().join("lib.rs"), "pub fn target() {}\n")?;
    let fresh = tempfile::tempdir()?;
    let configured = tempfile::tempdir()?;
    std::fs::create_dir(configured.path().join(".codevetra"))?;
    let args = &["serve", "--mcp", "--profile", "full", "--no-auto-sync"];
    let mut host = McpProcess::open(primary.path(), args).await?;
    for root in [fresh.path(), configured.path()] {
        for (tool, mut arguments) in [
            ("codevetra_status", json!({})),
            ("codevetra_find", json!({"by":"name","query":"target"})),
        ] {
            arguments["projectPath"] = json!(root);
            let reply = host.call(tool, arguments).await?;
            assert_eq!(reply["result"]["isError"], true, "{reply}");
            assert_eq!(reply["result"]["_meta"]["code"], "not_found", "{reply}");
            assert!(reply.to_string().contains("not initialized"), "{reply}");
        }
        assert!(!root.join(".codevetra/data").exists());
    }
    assert!(!fresh.path().join(".codevetra").exists());
    host.close().await
}

/// Every path below a directory, with the content of each file.
type Contents = std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>;

fn contents(root: &Path) -> Result<Contents, Box<dyn Error>> {
    let mut found = Contents::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory)? {
            let path = entry?.path();
            let content = if path.is_dir() {
                pending.push(path.clone());
                None
            } else {
                Some(std::fs::read(&path)?)
            };
            found.insert(path, content);
        }
    }
    Ok(found)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_admin_init_leaves_the_filesystem_untouched() -> Result<(), Box<dyn Error>> {
    let parent = tempfile::tempdir()?;
    let parent = parent.path().canonicalize()?;
    let (allowed, foreign) = (parent.join("app"), parent.join("foreign"));
    std::fs::create_dir(&allowed)?;
    std::fs::create_dir_all(foreign.join("configured/.codevetra"))?;
    std::fs::write(foreign.join("configured/.codevetra/config.json"), "{}")?;
    std::fs::create_dir(foreign.join("empty"))?;
    let child = command(
        &allowed,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .env("CODEVETRA_ALLOWED_PROJECTS", &allowed)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
    let mut server = McpProcess::from_child(child)?;
    let before = contents(&foreign)?;
    for name in ["configured", "empty", "missing/project"] {
        let refused = server
            .call(
                "codevetra_admin",
                json!({"action":"init","path":foreign.join(name),"maxFileSize":"2MB"}),
            )
            .await?;
        assert_eq!(refused["result"]["isError"], true, "{name}: {refused}");
        assert!(
            refused.to_string().contains("CODEVETRA_ALLOWED_PROJECTS"),
            "{name}: {refused}"
        );
        assert_eq!(contents(&foreign)?, before, "{name}");
    }
    // The arguments are checked before the first directory as well.
    let invalid = server
        .call(
            "codevetra_admin",
            json!({"action":"init","path":allowed.join("nested"),"maxFileSize":"many"}),
        )
        .await?;
    assert_eq!(invalid["result"]["isError"], true, "{invalid}");
    assert!(!allowed.join("nested").exists());
    server.close().await
}

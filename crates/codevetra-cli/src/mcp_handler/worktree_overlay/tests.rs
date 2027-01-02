//! A linked worktree's reply uses one generation and the name rules of the called tool.

use super::*;
use std::{path::Path, sync::Arc};

/// An indexed checkout `app`, a linked worktree `topic`, and the handler of the index.
struct Checkouts {
    root: tempfile::TempDir,
    native: Arc<RocksProjectRuntime>,
    handler: Arc<RocksHandler>,
}

fn git(directory: &Path, arguments: &[&str]) -> TestResult {
    let status = std::process::Command::new("git")
        .current_dir(directory)
        .args([
            "-c",
            "user.name=Example",
            "-c",
            "user.email=example@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(arguments)
        .status()?;
    assert!(status.success(), "git {arguments:?}");
    Ok(())
}

impl Checkouts {
    async fn new(sources: &[(&str, &str)]) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let root = tempfile::tempdir()?;
        let main = root.path().join("app");
        std::fs::create_dir(&main)?;
        for (path, text) in sources {
            std::fs::write(main.join(path), text)?;
        }
        git(&main, &["init", "--quiet"])?;
        git(&main, &["add", "."])?;
        git(&main, &["commit", "--quiet", "-m", "fixture"])?;
        git(
            &main,
            &["worktree", "add", "--quiet", "-b", "topic", "../topic"],
        )?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(&main, &request).await?;
        native
            .index(codevetra_agent::RocksIndexOptions::default(), &request)
            .await?;
        let handler = Arc::new(RocksHandler::new(native.clone(), false)?);
        Ok(Self {
            root,
            native,
            handler,
        })
    }

    fn write(&self, checkout: &str, path: &str, text: &str) -> std::io::Result<()> {
        std::fs::write(self.root.path().join(checkout).join(path), text)
    }

    /// Ask about the worktree and return the reply, or the error the client would see.
    async fn ask(
        &self,
        name: &str,
        mut arguments: Value,
    ) -> Result<Result<Value, codevetra_mcp::ToolError>, Box<dyn Error + Send + Sync>> {
        let worktree = self.root.path().canonicalize()?.join("topic");
        arguments["overlayPath"] = json!(worktree);
        let reply = self
            .handler
            .call(
                ToolCall {
                    name: name.to_owned(),
                    arguments: serde_json::from_value(arguments)?,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await;
        Ok(reply
            .map(|reply| Value::Object(reply.structured_content().cloned().unwrap_or_default())))
    }
}

/// Path, name and kind of each worktree declaration in the reply.
fn declarations(reply: &Value) -> Vec<(&str, &str, &str)> {
    reply["worktreeOverlay"]["evidence"]["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row["path"].as_str()?,
                row["name"].as_str()?,
                row["kind"].as_str()?,
            ))
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_status_keeps_the_main_watchers_read_failure() -> TestResult {
    let checkouts = Checkouts::new(&[("lib.rs", "pub fn original() {}\n")]).await?;
    checkouts.write("topic", "lib.rs", "pub fn edited() {}\n")?;
    std::fs::write(
        checkouts.root.path().join("app/lib.rs"),
        b"// unfinished \xe2\x82",
    )?;
    let cache = &checkouts.handler.handler.project_cache;
    cache.enable_auto_sync(true).await?;
    let observed = tokio::time::timeout(Duration::from_secs(20), async {
        let root = checkouts.native.project_root_for_host_operations();
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        while cache.auto_sync_status(root).await.last_error_code != Some("status_failed") {
            poll.tick().await;
        }
    })
    .await;
    let worktree = checkouts.root.path().canonicalize()?.join("topic");
    let routed = health_result(
        &checkouts.handler,
        "codevetra_status",
        json!({"projectPath":worktree}),
    )
    .await;
    let explicit = checkouts.ask("codevetra_status", json!({})).await;
    checkouts.handler.close().await?;
    observed?;
    for status in [routed?, explicit??] {
        assert_eq!(status["worktreeOverlay"]["state"], "live");
        assert_eq!(status["project"]["freshness_state"], "unavailable");
        let failure = status["autoSync"]["recentFailures"]
            .as_array()
            .and_then(|events| events.iter().find(|event| event["code"] == "status_failed"))
            .ok_or("status probe missing from watcher history")?;
        assert_eq!(failure["stage"], "status");
        assert_eq!(failure["path"], "lib.rs");
        assert_eq!(failure["errorClass"], "invalid_snapshot");
        assert_eq!(failure["retrySucceeded"], false);
    }
    assert!(!worktree.join(".codevetra").exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_biomarkers_keep_the_saved_run_separate_from_the_new_publication() -> TestResult {
    let checkouts = Checkouts::new(&[(
        "engine.ts",
        "export function engine(input: string) { return eval(input); }",
    )])
    .await?;
    let database = checkouts.native.database();
    database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
        .await?;
    let mut updates = checkouts.native.biomarker_publications();
    checkouts.write(
        "app",
        ".codevetra/config.json",
        r#"{"biomarkerAutoRefresh":{"publications":2}}"#,
    )?;
    checkouts.write("app", "engine.ts", "export function replaced() {}")?;
    checkouts.write("topic", "added.ts", "export function added() {}")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let publication = checkouts
        .native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    let status = checkouts
        .ask("codevetra_status", json!({"topBiomarkers":5}))
        .await??;
    let worktree = checkouts.root.path().canonicalize()?.join("topic");
    let reply = health_result(
        &checkouts.handler,
        "codevetra_biomarkers",
        json!({
            "projectPath": worktree, "biomarker": "dynamic_eval",
            "minSeverity": "info", "format": "json"
        }),
    )
    .await?;
    checkouts.handler.close().await?;
    let current = publication.revision.generation_id;
    let saved = &status["featureReadiness"]["biomarkers"];
    assert_eq!(
        status["worktreeOverlay"]["index"]["generationId"],
        current.as_str()
    );
    assert_eq!(status["worktreeOverlay"]["differencesComplete"], true);
    assert_eq!(
        status["featureReadiness"]["biomarkerAutoRefresh"]["publications"],
        2
    );
    assert_eq!(saved["stale"], true);
    assert_ne!(saved["generationId"], current.as_str());
    assert_eq!(saved["currentGenerationId"], current.as_str());
    assert_eq!(saved["changedFiles"], json!(["engine.ts"]));
    assert_eq!(
        reply["worktreeOverlay"]["index"]["generationId"],
        current.as_str()
    );
    assert_eq!(reply["freshness"], "stale");
    assert_eq!(reply["evidence"]["generationId"], saved["generationId"]);
    assert_eq!(reply["evidence"]["findings"][0]["finding"], "dynamic_eval");
    assert!(!worktree.join(".codevetra").exists());
    assert!(updates.has_changed()?);
    let event = updates.borrow_and_update();
    let update = event.as_ref().ok_or("missing biomarker publication")?;
    assert_eq!(update.generation, current);
    assert!(
        update
            .policy
            .is_some_and(|policy| policy.due(2, Duration::ZERO))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_during_the_request_is_a_retryable_conflict() -> TestResult {
    let checkouts = Arc::new(Checkouts::new(&[("lib.rs", "pub fn original() {}\n")]).await?);
    checkouts.write("topic", "added.rs", "pub fn added() {}\n")?;
    let find = json!({"by":"name","query":"replacement","allowStale":true});
    let pause = Arc::new(super::super::super::TracePause {
        stage: "find-name-lookup",
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let traced = &checkouts.handler.handler.session_trace.pause;
    *traced.lock().await = Some(pause.clone());
    let (reading, arguments) = (checkouts.clone(), find.clone());
    let work = tokio::spawn(async move { reading.ask("codevetra_find", arguments).await });
    tokio::time::timeout(Duration::from_secs(20), pause.entered.notified()).await?;
    checkouts.write("app", "lib.rs", "pub fn replacement() {}\n")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    checkouts
        .native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    *traced.lock().await = None;
    pause.release.notify_one();
    let error = tokio::time::timeout(Duration::from_secs(20), work)
        .await???
        .err()
        .ok_or("rows of a newer generation were combined with the older comparison")?;
    assert_eq!(error.code(), codevetra_mcp::ToolErrorCode::Conflict);
    assert!(error.wire_message().contains("Repeat the query"));

    let repeated = checkouts.ask("codevetra_find", find).await??;
    assert_eq!(repeated["evidence"]["rows"][0]["name"], "replacement");
    checkouts.handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_never_prefers_a_declaration_that_the_worktree_deleted() -> TestResult {
    let checkouts = Checkouts::new(&[
        ("first.rs", "pub fn twin() {}\n"),
        ("second.rs", "pub fn twin() {}\n"),
    ])
    .await?;
    std::fs::remove_file(checkouts.root.path().join("topic/first.rs"))?;
    let error = checkouts
        .ask("codevetra_node", json!({"symbol":"twin"}))
        .await?
        .err()
        .ok_or("the deleted declaration was preferred")?;
    let message = error.wire_message();
    assert!(
        message.contains("first.rs") && message.contains("second.rs"),
        "{message}"
    );

    // A path that the caller sends still decides.
    let chosen = checkouts
        .ask(
            "codevetra_node",
            json!({"symbol":"twin","scope":{"changedPaths":["second.rs"]}}),
        )
        .await??;
    let chosen = chosen.to_string();
    assert!(
        chosen.contains("second.rs") && !chosen.contains("\"path\":\"first.rs\",\"qualified"),
        "{chosen}"
    );
    checkouts.handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_declarations_follow_the_name_rules_of_node() -> TestResult {
    let checkouts = Checkouts::new(&[("lib.rs", "pub fn indexed() {}\n")]).await?;
    checkouts.write("topic", "a.rs", "pub struct Gate;\npub fn gate() {}\n")?;
    checkouts.write("topic", "b.rs", "pub fn gate() {}\npub fn INDEXED() {}\n")?;
    let node = async |arguments| checkouts.ask("codevetra_node", arguments).await;

    let exact = node(json!({"symbol":"gate"})).await??;
    assert_eq!(
        declarations(&exact),
        [("a.rs", "gate", "function"), ("b.rs", "gate", "function")]
    );
    let kind = node(json!({"symbol":"gate","kind":"struct"})).await??;
    assert_eq!(declarations(&kind), [("a.rs", "Gate", "struct")]);
    let declared = node(json!({"symbol":"gate","scope":{"changedPaths":["b.rs"]}})).await??;
    assert_eq!(declarations(&declared), [("b.rs", "gate", "function")]);
    // The index has the exact spelling, so another case in the worktree is not meant.
    let indexed = node(json!({"symbol":"indexed"})).await??;
    assert!(declarations(&indexed).is_empty(), "{indexed}");
    checkouts.handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_declarations_pass_the_filters_of_a_name_search() -> TestResult {
    let checkouts = Checkouts::new(&[("lib.rs", "pub fn indexed() {}\n")]).await?;
    checkouts.write(
        "topic",
        "gate.rs",
        "pub struct Gate;\npub fn gate(width: u8) {}\n",
    )?;
    checkouts.write("topic", "gate.py", "def gate():\n    pass\n")?;
    for (arguments, expected) in [
        (
            json!({"query":"gate","kind":"function","languageFilter":"rust"}),
            [("gate.rs", "gate", "function")].as_slice(),
        ),
        (
            json!({"query":"gate kind:struct"}),
            &[("gate.rs", "Gate", "struct")],
        ),
        (
            json!({"query":"gate lang:python"}),
            &[("gate.py", "gate", "function")],
        ),
        (
            json!({"query":"gate sig:width"}),
            &[("gate.rs", "gate", "function")],
        ),
        (json!({"query":"gate path:elsewhere"}), &[]),
        (json!({"query":"gate","pathFilter":"src"}), &[]),
    ] {
        let mut find = arguments.clone();
        find["by"] = json!("name");
        let found = checkouts.ask("codevetra_find", find).await??;
        assert_eq!(declarations(&found), expected, "{arguments}");
    }
    checkouts.handler.close().await?;
    Ok(())
}

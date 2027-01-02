//! MCP clients of one owner see a linked worktree's changes as separate live evidence.

use super::{cli, read_only::McpProcess};
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

type TestResult = Result<(), Box<dyn Error>>;

const SERVE: &[&str] = &["serve", "--mcp", "--profile", "full", "--no-auto-sync"];

fn git(directory: &Path, arguments: &[&str]) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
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
        .output()?;
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Create an indexed checkout `app` and its changed linked worktree `topic`.
async fn checkouts(root: &Path) -> Result<(PathBuf, PathBuf), Box<dyn Error>> {
    let root = root.canonicalize()?;
    let (main, worktree) = (root.join("app"), root.join("topic"));
    fs::create_dir_all(main.join("src"))?;
    fs::write(
        main.join("src/lib.rs"),
        "mod engine;\npub fn entry() { engine::start(); } // indexed body\n",
    )?;
    fs::write(
        main.join("src/engine.rs"),
        "pub fn start() {} // indexed body\n",
    )?;
    fs::write(main.join("src/old.rs"), "pub fn removed() {}\n")?;
    git(&main, &["init", "--quiet"])?;
    git(&main, &["add", "."])?;
    git(&main, &["commit", "--quiet", "-m", "fixture"])?;
    cli(&main, &["index", "--format", "json"]).await?;
    let path = worktree.to_str().ok_or("worktree path")?;
    git(
        &main,
        &["worktree", "add", "--quiet", "-b", "topic", path, "HEAD"],
    )?;
    fs::write(
        worktree.join("src/lib.rs"),
        "mod engine; mod facade;\npub fn entry() { engine::start(); facade::open(); } // worktree body\n",
    )?;
    fs::write(
        worktree.join("src/facade.rs"),
        "pub fn open() { crate::engine::start(); } // worktree body\n",
    )?;
    fs::remove_file(worktree.join("src/old.rs"))?;
    Ok((main, worktree))
}

async fn query(client: &mut McpProcess, name: &str, args: Value) -> Result<Value, Box<dyn Error>> {
    let reply = client.call(name, args).await?;
    assert!(
        reply["result"]["structuredContent"].is_object() && reply["result"]["isError"] != true,
        "{reply}"
    );
    Ok(reply["result"]["structuredContent"].clone())
}

fn overlay_symbol<'a>(reply: &'a Value, name: &str) -> Option<&'a Value> {
    reply["worktreeOverlay"]["evidence"]["symbols"]
        .as_array()?
        .iter()
        .find(|symbol| symbol["name"] == name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_project_path_adds_live_evidence_without_mixing_it_into_indexed_rows()
-> TestResult {
    let root = tempfile::tempdir()?;
    let (main, worktree) = checkouts(root.path()).await?;
    let mut owner = McpProcess::open(&main, SERVE).await?;

    let node = query(
        &mut owner,
        "codevetra_node",
        json!({"symbol":"open","code":true,"projectPath":worktree}),
    )
    .await?;
    let symbol = overlay_symbol(&node, "open").ok_or("new function missing")?;
    assert_eq!(symbol["evidence"], "overlay", "{node}");
    assert_eq!(symbol["path"], "src/facade.rs");
    assert!(
        symbol["code"]
            .as_str()
            .is_some_and(|code| code.contains("crate::engine::start()"))
    );
    assert_eq!(node["indexed"]["state"], "not_found", "{node}");

    let edited = query(
        &mut owner,
        "codevetra_node",
        json!({"symbol":"entry","code":true,"projectPath":worktree}),
    )
    .await?;
    assert!(
        overlay_symbol(&edited, "entry").is_some_and(|symbol| {
            symbol["code"]
                .as_str()
                .is_some_and(|code| code.contains("facade::open()"))
        }),
        "{edited}"
    );
    assert_eq!(edited["scope"]["changedPathCount"], 3);
    assert!(edited["scope"]["markedItemCount"].as_u64() > Some(0));

    let callees = query(
        &mut owner,
        "codevetra_graph",
        json!({"start":"open","direction":"callees","projectPath":worktree}),
    )
    .await?;
    assert_eq!(callees["indexed"]["state"], "not_found", "{callees}");
    let reference = callees["worktreeOverlay"]["evidence"]["references"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|row| {
                row["to"]["name"]
                    .as_str()
                    .is_some_and(|name| name.ends_with("start"))
            })
        })
        .ok_or("overlay call missing")?;
    assert_eq!(reference["from"]["name"], "open");
    assert_eq!(reference["to"]["candidates"][0]["origin"], "index");
    assert_eq!(reference["to"]["candidates"][0]["path"], "src/engine.rs");

    let content = query(
        &mut owner,
        "codevetra_find",
        json!({"by":"content","query":"worktree body","projectPath":worktree}),
    )
    .await?;
    assert_eq!(
        content["worktreeOverlay"]["evidence"]["matches"]
            .as_array()
            .map(Vec::len),
        Some(2),
        "{content}"
    );
    let deleted = content["worktreeOverlay"]["files"]
        .as_array()
        .and_then(|files| files.iter().find(|file| file["path"] == "src/old.rs"))
        .ok_or("deleted file missing")?;
    assert_eq!(deleted["state"], "deleted");
    assert!(!worktree.join(".codevetra").exists());
    owner.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_calls_about_a_worktree_report_an_overlay() -> TestResult {
    let root = tempfile::tempdir()?;
    let (main, worktree) = checkouts(root.path()).await?;
    let mut owner = McpProcess::open(&main, SERVE).await?;
    let call = json!({"by":"name","query":"entry"});
    let plain = query(&mut owner, "codevetra_find", call.clone()).await?;
    let mut explicit = call.clone();
    explicit["overlayPath"] = json!(worktree);
    let overlaid = query(&mut owner, "codevetra_find", explicit).await?;
    assert_eq!(overlaid["worktreeOverlay"]["state"], "live");
    assert_eq!(overlaid["evidence"]["rows"][0]["scope"], "changed");
    let mut repeated = query(&mut owner, "codevetra_find", call).await?;
    // Every reply gets its own cursor identity.
    repeated["cursor"]["callId"] = plain["cursor"]["callId"].clone();
    assert_eq!(repeated, plain);
    assert!(plain.get("worktreeOverlay").is_none() && plain.get("scope").is_none());

    let declared = query(
        &mut owner,
        "codevetra_find",
        json!({"by":"name","query":"start","overlayPath":worktree,
            "scope":{"label":"topic","changedPaths":["src/engine.rs"]}}),
    )
    .await?;
    assert_eq!(declared["scope"]["label"], "topic");
    assert_eq!(declared["scope"]["changedPathCount"], 4);
    owner.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_call_is_read_only_and_confined_to_its_repository() -> TestResult {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let (main, worktree) = checkouts(root.path()).await?;
    let (_, foreign) = checkouts(other.path()).await?;
    let mut owner = McpProcess::open(&main, SERVE).await?;
    for (tool, arguments) in [
        (
            "codevetra_admin",
            json!({"action":"index","projectPath":worktree}),
        ),
        (
            "codevetra_note",
            json!({"action":"add","text":"note","projectPath":worktree}),
        ),
        (
            "codevetra_find",
            json!({"by":"name","query":"entry","overlayPath":foreign}),
        ),
        (
            "codevetra_find",
            json!({"by":"name","query":"entry","overlayPath":main}),
        ),
        (
            "codevetra_note",
            json!({"action":"add","text":"note","overlayPath":worktree}),
        ),
    ] {
        let refused = owner.call(tool, arguments.clone()).await?;
        assert_eq!(refused["result"]["isError"], true, "{arguments}: {refused}");
        assert_eq!(
            refused["result"]["_meta"]["code"], "invalid_arguments",
            "{arguments}: {refused}"
        );
    }
    assert!(!worktree.join(".codevetra").exists());
    owner.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_started_in_a_worktree_shares_the_main_checkout_owner() -> TestResult {
    let root = tempfile::tempdir()?;
    let (main, worktree) = checkouts(root.path()).await?;
    // The worktree's server can be the only owner or reuse the main checkout's server.
    for main_is_serving in [false, true] {
        let owner = if main_is_serving {
            Some(McpProcess::open(&main, SERVE).await?)
        } else {
            None
        };
        let mut client = McpProcess::open(&worktree, SERVE).await?;
        let found = query(
            &mut client,
            "codevetra_find",
            json!({"by":"name","query":"open"}),
        )
        .await?;
        assert!(overlay_symbol(&found, "open").is_some(), "{found}");
        let playbook = client.call("codevetra_playbook", json!({})).await?;
        assert!(
            playbook["result"]["content"]
                .to_string()
                .contains("Changes in the linked worktree are not included"),
            "{playbook}"
        );
        let refused = client
            .call("codevetra_admin", json!({"action":"index"}))
            .await?;
        assert_eq!(refused["result"]["isError"], true, "{refused}");
        assert!(refused.to_string().contains("main checkout"), "{refused}");
        client.close().await?;
        if let Some(owner) = owner {
            owner.close().await?;
        }
        assert!(!worktree.join(".codevetra").exists());
    }
    Ok(())
}

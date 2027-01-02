//! A read-only client leaves no trace in the project's storage, whether its
//! server owns the project or forwards to a server that may write.
use super::read_only::McpProcess;
use super::*;
use serde_json::json;
use std::collections::BTreeMap;

const FULL: [&str; 5] = ["serve", "--mcp", "--profile", "full", "--no-auto-sync"];
/// Read-only server arguments, and whether the server lists the session tool.
const READ_ONLY: [(&[&str], bool); 2] = [
    (
        &["serve", "--mcp", "--profile", "read-only", "--no-auto-sync"],
        false,
    ),
    (
        &[
            "serve",
            "--mcp",
            "--profile",
            "full",
            "--no-write-tools",
            "--no-auto-sync",
        ],
        true,
    ),
];

/// A search that finds nothing and names an unsummarized symbol, which makes a
/// writable server queue that symbol.
fn unanswered_search() -> Value {
    json!({"by":"name","mode":"intent","query":"original"})
}

/// Recorded calls of every stored session, by its label or else its ID.
async fn recorded_calls(process: &mut McpProcess) -> Result<BTreeMap<String, u64>, Box<dyn Error>> {
    let listed = process
        .call("codevetra_session", json!({"action":"list"}))
        .await?;
    listed["result"]["structuredContent"]["result"]
        .as_array()
        .ok_or_else(|| format!("sessions missing: {listed}"))?
        .iter()
        .map(|session| {
            let name = session["label"].as_str().or(session["sessionId"].as_str());
            Ok((
                name.ok_or("session name missing")?.to_owned(),
                session["toolCount"].as_u64().ok_or("count missing")?,
            ))
        })
        .collect()
}

/// Every kind of read that used to write: any call was recorded, an unanswered
/// search was queued, and resuming a session attached later calls to it.
async fn read_everything(
    root: &Path,
    (arguments, sessions): (&[&str], bool),
) -> Result<(), Box<dyn Error>> {
    let mut reader = McpProcess::open(root, arguments).await?;
    let mut calls = vec![
        ("codevetra_status", json!({})),
        ("codevetra_find", unanswered_search()),
    ];
    if sessions {
        calls.push((
            "codevetra_session",
            json!({"action":"resume","label":"other"}),
        ));
    }
    calls.push(("codevetra_playbook", json!({})));
    for (tool, arguments) in calls {
        let answer = reader.call(tool, arguments).await?;
        assert!(
            answer["error"].is_null() && answer["result"]["isError"] != true,
            "{tool}: {answer}"
        );
        if tool == "codevetra_find" {
            let priority = &answer["result"]["structuredContent"]["evidence"]["summaryPriority"];
            assert_eq!(priority["state"], "not_queued_read_only", "{answer}");
        }
    }
    reader.close().await
}

async fn writable_project(root: &Path) -> Result<McpProcess, Box<dyn Error>> {
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    let mut full = McpProcess::open(root, &FULL).await?;
    cli(root, &["index", "--format", "json"]).await?;
    for label in ["other", "kept"] {
        full.call(
            "codevetra_session",
            json!({"action":"create","label":label,"objective":"fixture"}),
        )
        .await?;
    }
    Ok(full)
}

/// The queue itself has no listing, but a symbol that was already queued is
/// refreshed instead of enqueued.
async fn assert_nothing_was_queued(full: &mut McpProcess) -> Result<(), Box<dyn Error>> {
    let found = full.call("codevetra_find", unanswered_search()).await?;
    let priority = &found["result"]["structuredContent"]["evidence"]["summaryPriority"];
    assert_eq!(priority["report"]["enqueued"], 1, "{found}");
    assert_eq!(priority["report"]["refreshed"], 0, "{found}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_proxy_stores_nothing_through_a_writable_owner() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let mut full = writable_project(root).await?;
    let mut expected = recorded_calls(&mut full).await?;
    for reader in READ_ONLY {
        read_everything(root, reader).await?;
        // The owner's own listing is the only call recorded since the last one.
        *expected.entry("kept".to_owned()).or_default() += 1;
        assert_eq!(recorded_calls(&mut full).await?, expected, "{reader:?}");
    }
    assert_nothing_was_queued(&mut full).await?;
    full.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_server_stores_nothing_in_its_own_project() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let mut full = writable_project(root).await?;
    let mut expected = recorded_calls(&mut full).await?;
    full.close().await?;
    for reader in READ_ONLY {
        read_everything(root, reader).await?;
    }
    let mut full = McpProcess::open(root, &FULL).await?;
    let mut stored = recorded_calls(&mut full).await?;
    // The writable server opened a session of its own for this listing.
    let opened = stored
        .extract_if(.., |name, _| !expected.contains_key(name))
        .collect::<Vec<_>>();
    assert_eq!(opened.len(), 1, "{opened:?}");
    // The first listing was recorded before its server closed.
    *expected.entry("kept".to_owned()).or_default() += 1;
    assert_eq!(stored, expected);
    assert_nothing_was_queued(&mut full).await?;
    full.close().await
}

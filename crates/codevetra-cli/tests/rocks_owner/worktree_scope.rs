//! Worktree declarations travel through the same process and socket boundaries as real clients.
use super::{cli, command, read_only::McpProcess};
use serde_json::{Value, json};
use std::{error::Error, fs, io::Write as _, path::Path, process::Stdio};
use tokio::io::AsyncWriteExt as _;

type TestResult = Result<(), Box<dyn Error>>;

async fn indexed(root: &Path) -> Result<McpProcess, Box<dyn Error>> {
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='example'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::create_dir_all(root.join("src/codec"))?;
    fs::create_dir_all(root.join("src/codec2"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub mod codec;\nuse crate::codec::target;\npub fn entry() { target(); } // indexed_only_body\n",
    )?;
    fs::write(
        root.join("src/codec/mod.rs"),
        "pub fn target() {} // indexed_only_body\n",
    )?;
    fs::write(
        root.join("src/codec2/old.rs"),
        "pub fn retained() {} // indexed_only_body\n",
    )?;
    let owner = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(root, &["index", "--format", "json"]).await?;
    Ok(owner)
}

async fn query(client: &mut McpProcess, name: &str, args: Value) -> Result<Value, Box<dyn Error>> {
    let reply = client.call(name, args).await?;
    assert!(
        reply["result"]["structuredContent"].is_object() && reply["result"]["isError"] != true,
        "{reply}"
    );
    Ok(reply["result"].clone())
}

#[tokio::test]
async fn worktree_scope_preserves_unscoped_results_and_marks_only_changed_source() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut owner = indexed(dir.path()).await?;
    let changed = json!({"label":"worktree topic/framing","changedPaths":["src/lib.rs","src/codec/","src/codec/"]});
    let mut args = json!({"by":"content","query":"indexed_only_body"});
    let plain = query(&mut owner, "codevetra_find", args.clone()).await?;
    assert!(plain["structuredContent"].get("scope").is_none());
    let hits = plain["structuredContent"]["evidence"]["report"]["hits"]
        .as_array()
        .ok_or("content hits missing")?;
    assert_eq!(hits.len(), 3);
    assert_eq!(
        hits.iter().map(|h| h["path"].as_str()).collect::<Vec<_>>(),
        [
            Some("src/codec/mod.rs"),
            Some("src/codec2/old.rs"),
            Some("src/lib.rs")
        ]
    );
    assert!(hits.iter().all(|hit| {
        hit["snippet"]
            .as_str()
            .is_some_and(|line| line.contains("indexed_only_body"))
    }));
    let file = json!({"format":"read","file":"src/lib.rs"});
    let unscoped_file = query(&mut owner, "codevetra_files", file.clone()).await?;
    assert_eq!(
        unscoped_file["content"][0]["text"],
        "## src/lib.rs — lines 1-3\n\npub mod codec;\nuse crate::codec::target;\npub fn entry() { target(); } // indexed_only_body\n"
    );
    assert!(unscoped_file["structuredContent"].get("scope").is_none());
    args["scope"] = changed.clone();
    let scoped = query(&mut owner, "codevetra_find", args.clone()).await?;
    let fields = &scoped["structuredContent"];
    assert_eq!(fields["scope"]["label"], "worktree topic/framing");
    assert_eq!(fields["scope"]["changedPathCount"], 2);
    assert_eq!(fields["scope"]["markedItemCount"], 2);
    assert!(fields["scope"].get("changedPaths").is_none());
    let scoped_hits = fields["evidence"]["report"]["hits"]
        .as_array()
        .ok_or("scoped hits missing")?;
    assert_eq!(hits.len(), scoped_hits.len());
    for (before, after) in hits.iter().zip(scoped_hits) {
        assert_eq!(before["path"], after["path"]);
        if before["path"] == "src/codec2/old.rs" {
            assert_eq!(before, after);
        } else {
            assert_eq!(after["scope"], "changed");
            assert_eq!(before["line"], after["line"]);
            assert!(after.get("snippet").is_none());
        }
    }
    let mut file = file;
    file["scope"] = changed;
    let mut empty = file.clone();
    empty["scope"] = json!({"changedPaths":[]});
    let mut empty_fields =
        query(&mut owner, "codevetra_files", empty).await?["structuredContent"].clone();
    let summary = empty_fields
        .as_object_mut()
        .ok_or("file result")?
        .remove("scope")
        .ok_or("scope summary")?;
    assert_eq!(summary["changedPathCount"], 0);
    assert_eq!(summary["markedItemCount"], 0);
    assert_eq!(unscoped_file["structuredContent"], empty_fields);
    let marked = query(&mut owner, "codevetra_files", file).await?;
    assert!(!marked.to_string().contains("indexed_only_body"));
    assert!(
        marked["content"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("changed") && t.contains("src/lib.rs"))
    );
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_marks_edges_from_changed_callers_and_qualifies_empty_results() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let mut owner = indexed(dir.path()).await?;
    let scope = json!({"changedPaths":["src/lib.rs"]});
    let graph = query(&mut owner, "codevetra_graph", json!({"start":"entry","direction":"callees","edgeKind":"calls","compact":false,"scope":scope})).await?;
    let nodes = graph["structuredContent"]["evidence"]["graph"]["nodes"]
        .as_array()
        .ok_or("graph nodes missing")?;
    let target = nodes
        .iter()
        .find(|n| n["symbol"]["path"] == "src/codec/mod.rs")
        .ok_or("call target missing")?;
    assert_eq!(target["via"]["scope"], "changed");
    assert!(target["symbol"].get("scope").is_none());
    let result = query(
        &mut owner,
        "codevetra_find",
        json!({"by":"name","query":"caller_only_symbol","scope":{"label":"worktree topic/framing","changedPaths":["src/framing.rs","src/codec/","docs/old-name.md"]}}),
    )
    .await?;
    assert_eq!(result["structuredContent"]["scope"]["changedPathCount"], 3);
    assert_eq!(result["structuredContent"]["scope"]["markedItemCount"], 0);
    eprintln!("Empty find scope {}", result["structuredContent"]["scope"]);
    assert!(
        result["structuredContent"]["scope"]["note"]
            .as_str()
            .is_some_and(|s| s.contains("Absence is not proven"))
    );
    // The search text may look like a changed path without locating any result.
    let missing = query(
        &mut owner,
        "codevetra_find",
        json!({"by":"name","query":"src/no-such-file.rs","scope":{"changedPaths":["src/"]}}),
    )
    .await?;
    assert_eq!(missing["structuredContent"]["scope"]["markedItemCount"], 0);
    owner.close().await
}

fn scope_with_encoded_bytes(bytes: usize) -> Value {
    let mut paths = (0..7).map(|_| "p".repeat(4096)).collect::<Vec<_>>();
    paths.push(String::new());
    let overhead = json!({"changedPaths":paths}).to_string().len();
    paths[7] = "x".repeat(bytes - overhead);
    json!({"changedPaths":paths})
}

#[tokio::test]
async fn worktree_scope_validates_wire_bounds_through_a_secondary_owner_connection() -> TestResult {
    let dir = tempfile::tempdir()?;
    let owner = indexed(dir.path()).await?;
    let mut proxy = McpProcess::open(
        dir.path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    for (scope, count) in [
        (scope_with_encoded_bytes(32 * 1024), 2),
        (
            json!({"changedPaths":(0..2000).map(|i| format!("p{i}")).collect::<Vec<_>>()}),
            2000,
        ),
        (
            json!({"changedPaths":vec!["p";2000],"label":"é".repeat(100)}),
            1,
        ),
        (json!({"changedPaths":[]}), 0),
    ] {
        let reply = query(
            &mut proxy,
            "codevetra_find",
            json!({"by":"name","query":"entry","scope":scope,"projectPath":dir.path()}),
        )
        .await?;
        assert_eq!(
            reply["structuredContent"]["scope"]["changedPathCount"],
            count
        );
    }
    let mut invalid = vec![
        Value::Null,
        json!({}),
        json!({"changedPaths":false}),
        json!({"changedPaths":[3]}),
        json!({"changedPaths":[],"unknown":true}),
        json!({"changedPaths":[],"label":17}),
        json!({"changedPaths":[],"label":"é".repeat(101)}),
        json!({"changedPaths":vec!["p";2001]}),
        json!({"changedPaths":["x".repeat(4097)]}),
        scope_with_encoded_bytes(32 * 1024 + 1),
        json!({"changedPaths":["x".repeat(70_000)]}),
    ];
    for path in [
        "", "/x", "C:x", "d:/x", "x/./y", "./", "x/..", "../y", "a\\b", "x\0y", "x\ny", "a\u{85}b",
        "x//y", "x//",
    ] {
        invalid.push(json!({"changedPaths":[path]}));
    }
    for scope in invalid {
        let reply = proxy
            .call(
                "codevetra_find",
                json!({"by":"name","query":"entry","scope":scope}),
            )
            .await?;
        assert_eq!(reply["result"]["_meta"]["code"], "scope_invalid");
    }
    let combined = proxy.call("codevetra_review", json!({"mode":"context","diff":"x".repeat(33_000),"scope":scope_with_encoded_bytes(32*1024)})).await?;
    assert_eq!(combined["result"]["_meta"]["code"], "scope_invalid");
    let denied = proxy
        .call(
            "codevetra_note",
            json!({"action":"add","text":"sample","scope":{"changedPaths":[]}}),
        )
        .await?;
    assert_eq!(denied["result"]["_meta"]["code"], "scope_invalid");
    for name in [
        "codevetra_status",
        "codevetra_host",
        "codevetra_admin",
        "codevetra_session",
        "codevetra_playbook",
        "codevetra_role",
    ] {
        let denied = proxy
            .call(name, json!({"scope":{"changedPaths":[]}}))
            .await?;
        assert_eq!(
            denied["result"]["_meta"]["code"], "scope_invalid",
            "{name}: {denied}"
        );
    }
    let notes = query(&mut proxy, "codevetra_note", json!({"action":"list"})).await?;
    assert_eq!(notes["structuredContent"]["result"], json!([]));
    proxy.close().await?;
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_cli_file_and_stdin_match_mcp_and_reject_shared_stdin() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut owner = indexed(dir.path()).await?;
    let mut paths = tempfile::NamedTempFile::new()?;
    writeln!(paths, "src/lib.rs")?;
    let expected = query(&mut owner,"codevetra_find",json!({"by":"bm25","query":"entry","scope":{"label":"example","changedPaths":["src/lib.rs"]}})).await?;
    let mut args = [
        "find",
        "entry",
        "--by",
        "bm25",
        "--format",
        "json",
        "--scope-label",
        "example",
        "--scope-changed-paths-file",
        paths.path().to_str().ok_or("path")?,
    ];
    assert_eq!(cli(dir.path(), &args).await?, expected["structuredContent"]);
    args[9] = "-";
    let mut child = command(dir.path(), &args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(b"src/lib.rs\n")
        .await?;
    let result = child.wait_with_output().await?;
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&result.stdout)?,
        expected["structuredContent"]
    );
    args[5] = "text";
    args[9] = paths.path().to_str().ok_or("path")?;
    let text = command(dir.path(), &args).output().await?;
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout)?;
    assert!(
        text.contains("[changed]") && text.contains("Read those files locally"),
        "{text}"
    );
    fs::write(paths.path(), [0xff])?;
    let invalid = command(
        dir.path(),
        &[
            "find",
            "entry",
            "--scope-changed-paths-file",
            paths.path().to_str().ok_or("path")?,
        ],
    )
    .output()
    .await?;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("scope_invalid"));
    let conflict = command(
        dir.path(),
        &["affected", "--stdin", "--scope-changed-paths-file", "-"],
    )
    .output()
    .await?;
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("stdin"));
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_keeps_projected_locations_and_withholds_reusable_source() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut owner = indexed(dir.path()).await?;
    let scope = json!({"changedPaths":["src/lib.rs"]});
    let args = json!({"query":"entry","by":"name","compact":true,"fields":["name","signature"]});
    let before = query(&mut owner, "codevetra_find", args.clone()).await?;
    let row = &before["structuredContent"]["evidence"]["rows"][0];
    assert!(row.get("path").is_none() && row.get("signature").is_some());
    let mut changed = args;
    changed["scope"] = scope.clone();
    let after = query(&mut owner, "codevetra_find", changed).await?;
    let row = &after["structuredContent"]["evidence"]["rows"][0];
    assert_eq!(row["path"], "src/lib.rs");
    assert_eq!(row["scope"], "changed");
    assert!(row.get("signature").is_none());
    let files = query(
        &mut owner,
        "codevetra_files",
        json!({"format":"read","file":"src/lib.rs","sourceReuse":"offer","scope":scope}),
    )
    .await?;
    assert_eq!(
        files["structuredContent"]["sourceReuse"]["handlesOffered"],
        0
    );
    assert!(!files.to_string().contains("indexed_only_body"));
    let offer = query(
        &mut owner,
        "codevetra_files",
        json!({"format":"read","file":"src/lib.rs","sourceReuse":"offer"}),
    )
    .await?;
    let handle = offer["structuredContent"]["evidence"]["source"]["sourceHandle"]
        .as_str()
        .ok_or("source handle missing")?;
    let recovered = query(
        &mut owner,
        "codevetra_files",
        json!({"format":"read","sourceHandle":handle,"scope":scope}),
    )
    .await?;
    let recovered_fields = &recovered["structuredContent"];
    assert_eq!(
        recovered_fields["recovery"]["state"],
        "revalidated_source_withheld_for_scope"
    );
    assert_eq!(recovered_fields["sourceReuse"]["handlesOffered"], 0);
    assert!(!recovered.to_string().contains("indexed_only_body"));
    // The modern transport adds these fields after whole-ToolResult accounting.
    let mut payload = recovered
        .as_object()
        .cloned()
        .ok_or("tool result missing")?;
    payload.remove("resultType");
    payload.remove("_meta");
    let result: codevetra_mcp::ToolResult = serde_json::from_value(Value::Object(payload))?;
    assert_eq!(
        recovered_fields["sourceReuse"]["emittedResultBytes"],
        serde_json::to_vec(&result)?.len()
    );
    let context = query(&mut owner,"codevetra_context",json!({"task":"implement entry","exactName":"entry","retrievalMode":"deterministic","format":"json","workingTree":"off","code":true,"scope":scope})).await?;
    let windows = context["structuredContent"]["evidence"]["sourceWindows"]
        .as_array()
        .ok_or("source windows missing")?;
    let entry = windows
        .iter()
        .find(|w| w["symbol"]["path"] == "src/lib.rs")
        .ok_or("entry window missing")?;
    assert_eq!(entry["scope"], "changed");
    assert!(entry.get("excerpt").is_none());
    assert_eq!(
        entry["omitted_ranges"],
        json!([{"startByte":entry["symbol"]["start_byte"],"endByte":entry["symbol"]["end_byte"]}])
    );
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_marks_affected_tests_review_files_and_nested_trace_previews() -> TestResult
{
    let dir = tempfile::tempdir()?;
    fs::write(
        dir.path().join("engine.ts"),
        "export function renderFrame() { return 314159; }\n",
    )?;
    fs::write(
        dir.path().join("engine.test.ts"),
        "import { renderFrame } from './engine';\nexport function testRenderFrame() { return renderFrame(); }\n",
    )?;
    let mut owner = indexed(dir.path()).await?;
    let affected = query(
        &mut owner,
        "codevetra_affected",
        json!({"files":["engine.ts"],"scope":{"changedPaths":["engine.test.ts"]}}),
    )
    .await?;
    let tests = affected["structuredContent"]["evidence"]["impact"]["tests"]
        .as_array()
        .ok_or("affected list missing")?;
    let test = tests
        .iter()
        .find(|r| r["path"] == "engine.test.ts")
        .ok_or("affected test missing")?;
    assert_eq!(test["scope"], "changed");
    let scope = json!({"changedPaths":["engine.ts"]});
    let diff = "--- a/engine.ts\n+++ b/engine.ts\n@@ -1 +1 @@\n-export function renderFrame() { return 314159; }\n+export function renderFrame() { return 2; }\n";
    let review = query(
        &mut owner,
        "codevetra_review",
        json!({"mode":"context","diff":diff,"scope":scope}),
    )
    .await?;
    let file = &review["structuredContent"]["comparison"]["files"][0];
    assert_eq!(file["path"], "engine.ts");
    assert_eq!(file["scope"], "changed");
    let found = query(
        &mut owner,
        "codevetra_find",
        json!({"by":"name","query":"renderFrame","compact":true,"fields":["id","name"]}),
    )
    .await?;
    let id = found["structuredContent"]["evidence"]["rows"][0]["id"]
        .as_str()
        .ok_or("symbol missing")?;
    let mut args = json!({"operation":"trace","symbolId":id});
    let plain = query(&mut owner, "codevetra_navigate", args.clone()).await?;
    assert!(
        plain["structuredContent"]["functions"][0]["syntax"]["steps"]
            .as_array()
            .is_some_and(|steps| steps.iter().any(|s| s.get("preview").is_some()))
    );
    args["scope"] = scope;
    let trace = query(&mut owner, "codevetra_navigate", args).await?;
    let steps = trace["structuredContent"]["functions"][0]["syntax"]["steps"]
        .as_array()
        .ok_or("trace missing")?;
    assert!(
        steps
            .iter()
            .all(|s| s["scope"] == "changed" && s.get("preview").is_none())
    );
    assert!(!trace.to_string().contains("314159"));
    assert_eq!(
        trace["structuredContent"]["encodedBytes"],
        serde_json::to_vec(&trace["structuredContent"])?.len()
    );
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_marks_drift_buckets_and_compact_reference_targets() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut owner = indexed(dir.path()).await?;
    verify_caller_only_path_is_escaped(&mut owner, dir.path()).await?;
    for low_tokens in [false, true] {
        let response = query(&mut owner,"codevetra_context",json!({"task":"find calls to target","exactReference":"target","format":"json",
            "workingTree":"off","retrievalMode":"deterministic","code":false,"lowTokens":low_tokens,"scope":{"changedPaths":["src/codec/mod.rs"]}})).await?;
        let evidence = &response["structuredContent"]["evidence"];
        let rows = evidence
            .pointer("/packet/evidence")
            .or_else(|| evidence.get("evidence"))
            .and_then(Value::as_array)
            .ok_or("context rows missing")?;
        let site = rows
            .iter()
            .find(|row| {
                row["path"] == "src/lib.rs" && row.get("reference").is_some_and(Value::is_object)
            })
            .ok_or("reference site missing")?;
        assert_eq!(site["reference"]["scope"], "changed");
        assert_eq!(
            site["reference"]["changedEndpointPaths"],
            json!(["src/codec/mod.rs"])
        );
    }
    let paths = tempfile::NamedTempFile::new()?;
    fs::write(paths.path(), "src/codec/mod.rs\n")?;
    let text = command(
        dir.path(),
        &[
            "find",
            "target",
            "--by",
            "reference",
            "--format",
            "text",
            "--scope-changed-paths-file",
            paths.path().to_str().ok_or("path")?,
        ],
    )
    .output()
    .await?;
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout)?;
    assert!(
        text.lines().any(|line| line.contains("src/lib.rs")
            && line.contains("src/codec/mod.rs")
            && line.contains("[changed]")),
        "{text}"
    );
    fs::write(dir.path().join("src/lib.rs"), "pub fn edited() {}\n")?;
    fs::remove_file(dir.path().join("src/codec/mod.rs"))?;
    fs::write(dir.path().join("new.rs"), "pub fn added() {}\n")?;
    let drift = query(
        &mut owner,
        "codevetra_changed_since",
        json!({"scope":{"changedPaths":["src/"]}}),
    )
    .await?;
    let fields = &drift["structuredContent"];
    assert_eq!(fields["added"], json!(["new.rs"]));
    assert_eq!(
        fields["modified"],
        json!([{"path":"src/lib.rs","scope":"changed"}])
    );
    assert_eq!(
        fields["deleted"],
        json!([{"path":"src/codec/mod.rs","scope":"changed"}])
    );
    assert_eq!(fields["scope"]["markedItemCount"], 2);
    owner.close().await
}

async fn verify_caller_only_path_is_escaped(owner: &mut McpProcess, root: &Path) -> TestResult {
    // Verification compares against HEAD even when the caller supplies explicit files.
    for args in [
        &["init", "--quiet"][..],
        &["add", "Cargo.toml", "src"],
        &["commit", "--quiet", "-m", "fixture"],
    ] {
        let output = std::process::Command::new("git")
            .current_dir(root)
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
            .args(args)
            .output()?;
        assert!(output.status.success(), "fixture Git command failed");
    }
    // A caller-only path can contain a control byte under a valid declared prefix.
    let odd = query(
        owner,
        "codevetra_verify",
        json!({"format":"markdown","files":["src/lib.rs","odd/row\nname.rs"],
        "scope":{"changedPaths":["odd/"]}}),
    )
    .await?;
    let text = odd["content"][0]["text"]
        .as_str()
        .ok_or("verification missing")?;
    assert!(
        text.lines()
            .any(|line| line == "[changed] odd/row\\nname.rs")
            && !text.contains("row\nname.rs"),
        "{text:?}"
    );
    assert_eq!(
        odd["structuredContent"]["unmatchedFiles"][0],
        json!({"path":"odd/row\nname.rs","scope":"changed"})
    );
    Ok(())
}

#[tokio::test]
async fn worktree_scope_keeps_unscoped_wire_payloads_byte_identical_to_v4014() -> TestResult {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("src"))?;
    fs::write(
        dir.path().join("src/engine.ts"),
        "export function entry() { return 7; }\n",
    )?;
    let mut owner = McpProcess::open(
        dir.path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(dir.path(), &["index", "--format", "json"]).await?;
    let mut cases = Vec::new();
    for (tool, args) in [
        ("codevetra_coverage", json!({"mode":"sources"})),
        (
            "codevetra_files",
            json!({"format":"flat","metadata":false,"lowTokens":true}),
        ),
        (
            "codevetra_at_range",
            json!({"file":"src/engine.ts","startLine":1,"endLine":1,"lowTokens":true,"fields":["name","line"]}),
        ),
    ] {
        let reply = query(&mut owner, tool, args).await?;
        cases.push(
            json!({"structuredContent":reply["structuredContent"],"content":reply["content"]}),
        );
    }
    let actual = serde_json::to_string_pretty(&cases)?;
    // These complete payloads were captured with the v4.0.14 release executable.
    assert_eq!(
        actual,
        include_str!("fixtures/v4014_unscoped.json").trim_end()
    );
    owner.close().await
}

#[tokio::test]
async fn worktree_scope_bounds_a_maximum_files_page_through_the_owner_frame() -> TestResult {
    const PAGE: usize = 500;
    const OWNER_BYTES: usize = 2 * 1024 * 1024 + 4096;
    let dir = tempfile::tempdir()?;
    // Long legal components make JSON escaping significant on the owner wire.
    let mut files = dir.path().join("src");
    for _ in 0..3 {
        files = files.join(format!("d{}", "\"".repeat(180)));
    }
    fs::create_dir_all(&files)?;
    for i in 0..PAGE {
        fs::write(
            files.join(format!("file{i:03}{}.ts", "e".repeat(120))),
            "export const frame = 1;\n",
        )?;
    }
    let mut primary = McpProcess::open(
        dir.path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    cli(dir.path(), &["index", "--format", "json"]).await?;
    let mut proxy = McpProcess::open(
        dir.path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    for limit in [400, PAGE] {
        let args = json!({"format":"flat","limit":limit,"scope":{"changedPaths":["src/"]}});
        let direct = query(&mut primary, "codevetra_files", args.clone()).await?;
        let rows = direct["structuredContent"]["evidence"]["inventory"]["files"]
            .as_array()
            .ok_or("file inventory missing")?;
        assert_eq!(rows.len(), limit);
        assert!(rows.iter().all(|r| r["scope"] == "changed"));
        let mut payload = direct.as_object().cloned().ok_or("missing tool result")?;
        payload.remove("_meta");
        payload.remove("resultType");
        let bytes = serde_json::to_vec(
            &json!({"status":"ok","owner_instance":"0".repeat(32),"result":payload}),
        )?
        .len();
        assert!(
            bytes > OWNER_BYTES * 9 / 10,
            "fixture owner frame is only {bytes} bytes"
        );
        let proxied = proxy.call("codevetra_files", args).await?;
        assert_eq!(bytes > OWNER_BYTES, limit == PAGE);
        if bytes > OWNER_BYTES {
            assert_eq!(
                proxied["result"]["_meta"]["code"], "unavailable",
                "{proxied}"
            );
            assert!(
                proxied["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("native_owner_output_too_large")
                        && msg.contains("limit"))
            );
        } else {
            assert_eq!(proxied["result"], direct);
        }
        eprintln!("Scoped {limit}-file owner reply: {bytes} bytes against {OWNER_BYTES}");
    }
    proxy.close().await?;
    primary.close().await
}

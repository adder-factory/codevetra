//! Exercise real result shapes. The oracle knows the fixture files, never the projector's keys.
use super::read_only::McpProcess;
use codevetra_agent::{IndexOptions, ProjectRuntime};
use codevetra_llm::{ProjectLlmTier, ProjectLlmTierInput, write_project_llm_tiers};
use serde_json::{Value, json};
use std::{collections::BTreeSet, error::Error, fs, path::Path, process::Command, time::Duration};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

type TestResult = Result<(), Box<dyn Error>>;
pub(super) const ENGINE: &str = "src/engine.ts";
const MARKER: &str = "ScopeCanary";
const ENGINE_SOURCE: &str = "/** renderFrame ScopeCanaryEngine */\nexport function renderFrame() { return 'ScopeCanaryEngine'; } // ScopeCanaryEngine\n";
const FILES: &[(&str, &str)] = &[
    (ENGINE, ENGINE_SOURCE),
    (
        "package.json",
        r#"{"name":"example","private":true,"workspaces":["src"],"description":"ScopeCanaryRootManifest"}"#,
    ),
    (
        "src/package.json",
        r#"{"name":"engine","description":"ScopeCanaryWorkspace","dependencies":{"frame-helper":"1.0.0"}}"#,
    ),
    (
        "src/engine.test.ts",
        "/** renderFrame ScopeCanaryTest */\nimport { renderFrame } from './engine';\nexport function testFrame() { return renderFrame() + 'ScopeCanaryTest'; } // ScopeCanaryTest\n",
    ),
    (
        "src/number.rs",
        "fn dormant() -> u32 { 7 } // ScopeCanaryNumber\n/// renderFrame ScopeCanaryNumber\npub fn ratio(x: f64) -> f64 { let _ = \"ScopeCanaryNumber\"; x / 3.0 } // ScopeCanaryNumber\n",
    ),
    (
        "src/guide.md",
        "# Frame guide\n\nrenderFrame ScopeCanaryGuide\n\n```js\nrenderFrame('ScopeCanaryGuide'); // ScopeCanaryGuide\n```\n",
    ),
    (
        "src/usage.ts",
        "/** renderFrame ScopeCanaryUsage */\nimport { renderFrame } from './engine';\nexport function frameUsage() { return process.env.FRAME_MODE + renderFrame() + 'ScopeCanaryUsage'; } // ScopeCanaryUsage\n",
    ),
    (
        "src/schema.sql",
        "-- renderFrame ScopeCanarySql\nCREATE TABLE frames (description TEXT DEFAULT 'ScopeCanarySql');\n",
    ),
    (
        "src/Cargo.toml",
        "# renderFrame ScopeCanaryManifest\n[package]\nname='engine'\nversion='0.1.0'\ndescription='ScopeCanaryManifest'\n",
    ),
];

fn git(root: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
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
    assert!(
        output.status.success(),
        "{args:?} {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn fixture(root: &Path) -> Result<McpProcess, Box<dyn Error>> {
    indexed_fixture(root).await?;
    McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await
}

pub(super) async fn indexed_fixture(root: &Path) -> TestResult {
    fs::create_dir(root.join("src"))?;
    for (path, source) in FILES {
        fs::write(root.join(path), source)?;
    }
    git(root, &["init", "--quiet"])?;
    git(root, &["add", "src", "package.json"])?;
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "Set up engine ScopeCanaryHistory (#11)",
        ],
    )?;
    fs::write(
        root.join(ENGINE),
        ENGINE_SOURCE.replace("return '", "Math.floor(7); return 'updated "),
    )?;
    git(root, &["add", ENGINE])?;
    git(
        root,
        &[
            "commit",
            "--quiet",
            "-m",
            "Update engine ScopeCanaryHistory (#12)",
        ],
    )?;
    let runtime = ProjectRuntime::open(root.canonicalize()?).await?;
    runtime.index(IndexOptions::default()).await?;
    seed_summaries(runtime.database()).await?;
    seed_vectors(runtime.database()).await?;
    runtime.close().await?;
    Ok(())
}

async fn seed_summaries(db: &codevetra_db::NativeDatabase) -> TestResult {
    use codevetra_db::{
        AgentArtifactContent, AgentArtifactKind, AgentArtifactScope, AgentArtifactState,
        NewAgentArtifact,
    };
    let project = db.project_id();
    let current = db
        .current_generation_record(project)
        .await?
        .ok_or("no generation")?;
    for (kind, path, text) in [
        (AgentArtifactScope::Module, "src", "ScopeCanaryModule"),
        (AgentArtifactScope::File, ENGINE, "ScopeCanaryFileSummary"),
    ] {
        let artifact = NewAgentArtifact::new(
            AgentArtifactKind::Summary,
            kind,
            AgentArtifactContent::new(path, text),
        )?
        .with_source_digest(codevetra_domain::ContentDigest::from_bytes([8; 32]))
        .with_generation(current.generation_id().clone())
        .with_state(AgentArtifactState::Complete)?;
        db.create_agent_artifact(project, &artifact).await?;
    }
    Ok(())
}

async fn seed_vectors(db: &codevetra_db::NativeDatabase) -> TestResult {
    use codevetra_db::{
        EmbeddingBatchUpsertInput, EmbeddingBatchUpsertRequest, EmbeddingModelRegistration,
        EmbeddingModelRegistrationInput, EmbeddingNormalization, EmbeddingUpsertRow,
        PendingEmbeddingPageInput, PendingEmbeddingPageRequest,
    };
    let timeout = Duration::from_secs(10);
    let model = db
        .register_embedding_model(
            EmbeddingModelRegistration::new(EmbeddingModelRegistrationInput {
                model_id: codevetra_domain::ModelId::from_uuid_v8([1; 16]),
                fingerprint: codevetra_domain::ContentDigest::from_bytes([8; 32]),
                provider: "fixture".into(),
                model_name: "frames".into(),
                dimension: 2,
                normalization: EmbeddingNormalization::None,
            })?,
            timeout,
        )
        .await?
        .selector()
        .clone();
    let page = db
        .pending_current_embedding_documents(PendingEmbeddingPageRequest::new(
            PendingEmbeddingPageInput {
                project_id: db.project_id().clone(),
                model: model.clone(),
                maximum_documents: 100,
                maximum_source_bytes: 1_048_576,
                statement_timeout: timeout,
            },
        )?)
        .await?;
    assert!(!page.documents().is_empty() && page.next_cursor().is_none());
    let rows = page
        .documents()
        .iter()
        .map(|row| {
            EmbeddingUpsertRow::new(
                row.document_id().clone(),
                row.source_digest().clone(),
                vec![1.0, 0.0],
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    db.upsert_current_document_embeddings(EmbeddingBatchUpsertRequest::new(
        EmbeddingBatchUpsertInput {
            project_id: db.project_id().clone(),
            generation_id: page.generation_id().clone(),
            model,
            rows,
            statement_timeout: timeout,
        },
    )?)
    .await?;
    Ok(())
}

// The test drives this future alongside the sweep. Dropping it closes the listener.
pub(super) async fn serve_fixture_answers(listener: TcpListener) -> TestResult {
    loop {
        let (socket, _) = listener.accept().await?;
        let mut input = BufReader::new(socket);
        let mut header = String::new();
        let mut length = None;
        loop {
            header.clear();
            if input.read_line(&mut header).await? == 0 {
                return Err("fixture request truncated".into());
            }
            if header == "\r\n" {
                break;
            }
            if let Some((key, value)) = header.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>()?);
            }
        }
        let length = length.ok_or("missing request size")?;
        assert!(length < 1_048_576);
        let mut body = vec![0; length];
        input.read_exact(&mut body).await?;
        let content = json!({"results":[{"i":0,"verdict":"uncertain","confidence":0.5,"reason":"ScopeCanaryModel"}]}).to_string();
        let response = json!({"model":"fixture","choices":[{"message":{"content":content},"finish_reason":"stop"}]}).to_string();
        input.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).as_bytes()).await?;
    }
}

fn individual_queries(id: &Value) -> Vec<(&'static str, Value)> {
    vec![
        (
            "node",
            json!({"symbol":"renderFrame","code":true,"detail":"full","deep":true}),
        ),
        ("at_range", json!({"file":ENGINE,"startLine":2,"endLine":2})),
        (
            "ask",
            json!({"question":"How does renderFrame work?","retrievalMode":"deterministic"}),
        ),
        ("digest", json!({})),
        ("imports", json!({"source":"all","excludeFixtures":false})),
        ("hotspots", json!({"category":"all","minCommits":0})),
        ("blame", json!({"file":ENGINE,"startLine":1,"endLine":2})),
        ("blame", json!({"symbol":"renderFrame"})),
        (
            "propose_rename",
            json!({"symbol":"renderFrame","newName":"renderPacket"}),
        ),
        ("files", json!({"format":"module"})),
        ("entry_points", json!({})),
        (
            "trace_to_culprits",
            json!({"trace":"at renderFrame (src/engine.ts:2:13)"}),
        ),
        ("changed_since", json!({})),
        ("changed_since", json!({"since":"2020-01-01T00:00:00Z"})),
        ("changed_since", json!({"since":0})),
        ("summaries", json!({"action":"pending"})),
        ("tests_for", json!({"symbol":"renderFrame"})),
        ("tests_for", json!({"files":[ENGINE]})),
        ("affected", json!({"symbolId":id})),
        ("affected", json!({"files":[ENGINE],"includeCommands":true})),
        ("verify", json!({"files":[ENGINE],"format":"json"})),
        ("verify", json!({"files":[ENGINE],"format":"markdown"})),
        ("navigate", json!({"operation":"trace","symbolId":id})),
        (
            "graph",
            json!({"direction":"path","start":"testFrame","to":"renderFrame"}),
        ),
        ("review", json!({"mode":"context","baseRef":"HEAD~1"})),
        (
            "review",
            json!({"mode":"neighbors","symbols":["renderFrame"]}),
        ),
    ]
}

fn add_find_modes(calls: &mut Vec<(&'static str, Value)>) {
    for by in [
        "name",
        "content",
        "env",
        "sql",
        "build",
        "path",
        "reference",
        "bm25",
        "hybrid",
        "auto",
    ] {
        let args = match by {
            "env" => json!({"by":by,"key":"FRAME_MODE"}),
            "sql" => json!({"by":by,"key":"frames"}),
            "build" => json!({"by":by}),
            "path" => json!({"by":by,"query":ENGINE}),
            _ => json!({"by":by,"query":"renderFrame"}),
        };
        calls.push(("find", args));
    }
    for mode in ["fuzzy", "intent", "semantic"] {
        calls.push((
            "find",
            json!({"by":"name","mode":mode,"query":"renderFrame"}),
        ));
    }
}

fn add_query_variants(calls: &mut Vec<(&'static str, Value)>) {
    for bucket in [
        "routes",
        "cli",
        "cli_commands",
        "mcp_tools",
        "cli_files",
        "public_exports",
    ] {
        calls.push(("entry_points", json!({"bucket":bucket})));
    }
    for category in ["risk", "maintenance", "brittle"] {
        calls.push(("hotspots", json!({"category":category,"minCommits":0})));
    }
    for source in ["static", "literal"] {
        calls.push(("imports", json!({"source":source,"excludeFixtures":false})));
    }
    for mode in ["auto", "deterministic", "hybrid"] {
        calls.push((
            "explore",
            json!({"query":"renderFrame","mode":mode,"decision":"auto","summary":true}),
        ));
    }
    calls.extend([
        ("node",json!({"symbols":["renderFrame","frameUsage"],"detail":"preview","code":true,"includeCallers":true,"includeCallees":true})),
        ("at_range",json!({"ranges":[{"file":ENGINE,"startLine":2,"endLine":2}],"lowTokens":true})),
        ("at_range",json!({"diff":"--- a/src/engine.ts\n+++ b/src/engine.ts\n@@ -2 +2 @@\n-renderFrame();\n+renderFrame(7);\n"})),
        ("context",json!({"task":"renderFrame","workingTree":"indexed","retrievalMode":"hybrid","lowTokens":true})),
        ("history",json!({"mode":"cochanges","symbol":"renderFrame"})),
    ]);
}

pub(super) fn query_cases(id: &Value) -> Vec<(&'static str, Value)> {
    let mut calls = individual_queries(id);
    add_find_modes(&mut calls);
    add_query_variants(&mut calls);
    add_report_modes(&mut calls);
    add_analysis_modes(&mut calls);
    add_file_and_context_formats(&mut calls);
    calls
}

fn add_report_modes(calls: &mut Vec<(&'static str, Value)>) {
    for mode in ["sites", "coverage", "explain", "plan"] {
        let mut args = json!({"mode":mode});
        if mode != "coverage" {
            args["path"] = json!("src/number.rs");
        }
        calls.push(("numerical", args));
    }
    for mode in ["ranked", "stats", "sources", "structural", "symbol"] {
        let mut args = json!({"mode":mode});
        if mode == "symbol" {
            args["symbol"] = json!("renderFrame");
        }
        calls.push(("coverage", args));
    }
    for mode in ["ranked", "stats", "coverage", "symbol"] {
        let mut args = json!({"mode":mode});
        if mode == "symbol" {
            args["symbol"] = json!("renderFrame");
        }
        calls.push(("biomarkers", args));
    }
    for mode in ["commits", "cochanges", "files"] {
        let mut args = json!({"mode":mode});
        if mode != "files" {
            args["file"] = json!(ENGINE);
        }
        calls.push(("history", args));
    }
}

fn add_analysis_modes(calls: &mut Vec<(&'static str, Value)>) {
    for mode in ["static", "judge"] {
        calls.push(("dead_code", json!({"mode":mode,"limit":1})));
    }
    for mode in ["unused", "coverage"] {
        calls.push(("deps", json!({"mode":mode})));
    }
    for mode in ["risk", "agent-audit", "numerical", "trust"] {
        calls.push(("review", json!({"mode":mode})));
    }
    for operation in ["definition", "references", "implementation"] {
        calls.push((
            "navigate",
            json!({"operation":operation,"file":ENGINE,"line":2,"column":18}),
        ));
    }
    for direction in ["callers", "callees", "both", "impact", "similar"] {
        calls.push((
            "graph",
            json!({"direction":direction,"start":"renderFrame"}),
        ));
    }
}

fn add_file_and_context_formats(calls: &mut Vec<(&'static str, Value)>) {
    for format in [
        "tree", "flat", "grouped", "summary", "symbols", "deps", "module", "read",
    ] {
        let mut args = json!({"format":format});
        match format {
            "symbols" | "deps" | "read" => args["file"] = json!(ENGINE),
            "module" => args["dirPath"] = json!("src"),
            _ => (),
        }
        calls.push(("files", args));
    }
    for format in ["json", "plan", "handoff", "markdown"] {
        calls.push(("context",json!({"task":"implement renderFrame","exactName":"renderFrame","workingTree":"off","retrievalMode":"deterministic","format":format})));
    }
    for low in [false, true] {
        calls.push((
            "compare_to_ref",
            json!({"ref":"HEAD~1","includeEdges":true,"lowTokens":low}),
        ));
        calls.push((
            "explore",
            json!({"query":"How does renderFrame work?","decision":"native","lowTokens":low}),
        ));
    }
}

fn inspect(value: &Value, at: &str, issues: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                if child
                    .as_str()
                    .is_some_and(|s| FILES.iter().any(|(p, _)| *p == s))
                    && fields.get("scope") != Some(&json!("changed"))
                {
                    issues.insert(format!("unmarked {at}/{key}"));
                }
                inspect(child, &format!("{at}/{key}"), issues);
            }
        }
        Value::Array(rows) => {
            for row in rows {
                if row
                    .as_str()
                    .is_some_and(|s| FILES.iter().any(|(p, _)| *p == s))
                    && !at.ends_with("/changedEndpointPaths")
                {
                    issues.insert(format!("bare path {at}"));
                }
                inspect(row, &format!("{at}[]"), issues);
            }
        }
        Value::String(text) if text.contains(MARKER) => {
            issues.insert(format!("source in {at}"));
        }
        _ => (),
    }
}

// Compare against the unscoped reply as well: dropping a whole file or a path
// would otherwise make a test that inspected only the scoped rows pass.
fn check_edge_deltas(before: &Value, after: &Value, issues: &mut BTreeSet<String>) {
    let mut count = 0;
    walk_edge_deltas(before, after, &mut count, issues);
    if count == 0 {
        issues.insert("fixture emitted no edge delta".into());
    }
}

fn walk_edge_deltas(
    before: &Value,
    after: &Value,
    count: &mut usize,
    issues: &mut BTreeSet<String>,
) {
    if let Some(fields) = before.as_object() {
        check_edge_delta(before, after, count, issues);
        for (key, v) in fields {
            walk_edge_deltas(v, &after[key], count, issues);
        }
    } else if let Some(items) = before.as_array() {
        for (i, v) in items.iter().enumerate() {
            walk_edge_deltas(v, &after[i], count, issues);
        }
    }
}

fn check_edge_delta(
    before: &Value,
    after: &Value,
    count: &mut usize,
    issues: &mut BTreeSet<String>,
) {
    if ["edgeKind", "source", "target"]
        .iter()
        .any(|key| before.get(key).is_none())
    {
        return;
    }
    *count += 1;
    if before["source"] != after["source"]
        || before["target"] != after["target"]
        || after["scope"] != "changed"
    {
        issues.insert("changed source-local edge lost an endpoint or its mark".into());
    }
}

fn check_locations(before: &Value, after: &Value, at: &str, issues: &mut BTreeSet<String>) {
    let after = if after["scope"].is_object()
        && after["result"]["scope"] == "changed"
        && before.get("result").is_none()
    {
        &after["result"]
    } else {
        after
    };
    match before {
        Value::Object(fields) => {
            for (key, child) in fields {
                check_location_field(key, child, after, at, issues);
                check_locations(child, &after[key], &format!("{at}/{key}"), issues);
            }
        }
        Value::Array(rows) => {
            for (i, row) in rows.iter().enumerate() {
                check_location_row(row, &after[i], at, issues);
                check_locations(row, &after[i], &format!("{at}[]"), issues);
            }
        }
        _ => (),
    }
}

fn check_location_row(row: &Value, after: &Value, at: &str, issues: &mut BTreeSet<String>) {
    if row
        .as_str()
        .is_some_and(|s| FILES.iter().any(|(p, _)| *p == s))
        && (after["path"] != *row || after["scope"] != "changed")
    {
        issues.insert(format!("lost or unmarked path list {at}"));
    }
}

fn check_location_field(
    key: &str,
    child: &Value,
    after: &Value,
    at: &str,
    issues: &mut BTreeSet<String>,
) {
    let path = child.as_str().filter(|s| FILES.iter().any(|(p, _)| p == s));
    if path.is_some() && (after.get(key) != Some(child) || after["scope"] != "changed") {
        issues.insert(format!("lost or unmarked location {at}/{key}"));
    }
    if matches!(
        key,
        "definition" | "candidate" | "symbol" | "location" | "document" | "file"
    ) && child
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| FILES.iter().any(|(p, _)| *p == path))
        && after["scope"] != "changed"
    {
        issues.insert(format!("unmarked containing item {at}/{key}"));
    }
    if FILES.iter().any(|(p, _)| *p == key) && after[key]["scope"] != "changed" {
        issues.insert(format!("unmarked file-keyed value {at}/{key}"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_sweeps_every_advertised_query_for_changed_file_evidence() -> TestResult {
    let dir = tempfile::tempdir()?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    write_project_llm_tiers(
        dir.path(),
        &[
            ProjectLlmTierInput::new(ProjectLlmTier::Ask, &endpoint, "fixture")?
                .without_credentials(),
        ],
    )?;
    let mut owner = fixture(dir.path()).await?;
    tokio::select! {
        result = sweep(&mut owner) => result?,
        result = serve_fixture_answers(listener) => return result,
    };
    owner.close().await
}

async fn check_module_rollups(owner: &mut McpProcess) -> TestResult {
    for (args, pointer) in [
        (
            json!({"format":"module"}),
            "/evidence/moduleSummaries/summaries/0",
        ),
        (
            json!({"format":"module","dirPath":"src"}),
            "/evidence/moduleSummary/summaries/0",
        ),
    ] {
        let plain = owner.call("codevetra_files", args.clone()).await?;
        let row = plain["result"]["structuredContent"]
            .pointer(pointer)
            .ok_or("cached paragraph missing")?;
        assert_eq!(row["summary"], "ScopeCanaryModule");
        for (path, affected) in [
            ("src/", true),
            (ENGINE, true),
            ("src/new/", true),
            ("src2/file.ts", false),
        ] {
            let mut scoped = args.clone();
            scoped["scope"] = json!({"changedPaths":[path]});
            let response = owner.call("codevetra_files", scoped).await?;
            let projected = response["result"]["structuredContent"]
                .pointer(pointer)
                .ok_or("module item missing")?;
            if affected {
                assert_eq!(projected["scope"], "changed", "{path} {projected}");
                assert_eq!(projected["directory"], "src");
                assert!(!response.to_string().contains("ScopeCanaryModule"));
                assert!(
                    response["result"]["content"][0]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("[changed]"))
                );
            } else {
                assert_eq!(projected, row);
            }
        }
    }
    Ok(())
}

async fn sweep(owner: &mut McpProcess) -> TestResult {
    let lookup = owner
        .call(
            "codevetra_find",
            json!({"by":"name","query":"renderFrame","compact":true,"fields":["id"]}),
        )
        .await?;
    let id = lookup
        .pointer("/result/structuredContent/evidence/rows/0/id")
        .ok_or("missing symbol")?;
    let cases = query_cases(id);
    let listed = owner.request("tools/list", json!({})).await?;
    let advertised = listed["result"]["tools"]
        .as_array()
        .ok_or("no tools")?
        .iter()
        .filter(|t| t.pointer("/inputSchema/properties/scope").is_some())
        .filter_map(|t| t["name"].as_str()?.strip_prefix("codevetra_"))
        .collect::<BTreeSet<_>>();
    assert_eq!(advertised, cases.iter().map(|(name, _)| *name).collect());
    let mut failures = Vec::new();
    let mut contained_source = BTreeSet::new();
    let case_count = cases.len();
    for (tool, mut args) in cases {
        let label = format!("{tool} {args}");
        let name = format!("codevetra_{tool}");
        let plain = owner.call(&name, args.clone()).await?;
        assert_ne!(plain["result"]["isError"], true, "{label}: {plain}");
        if plain["result"]["structuredContent"]
            .to_string()
            .contains(MARKER)
        {
            contained_source.insert(tool);
        }
        args["scope"] = json!({"changedPaths":["src/","package.json"]});
        let detailed_comparison = tool == "compare_to_ref" && args["lowTokens"] == false;
        let reply = owner.call(&name, args).await?;
        let result = &reply["result"];
        if result["isError"] == true
            || result["structuredContent"]["scope"]["changedPathCount"] != 2
        {
            failures.push(format!("{label}: query failed {}", result["content"]));
            continue;
        }
        let mut issues = BTreeSet::new();
        if detailed_comparison {
            check_edge_deltas(
                &plain["result"]["structuredContent"],
                &result["structuredContent"],
                &mut issues,
            );
        }
        check_locations(
            &plain["result"]["structuredContent"],
            &result["structuredContent"],
            "structured",
            &mut issues,
        );
        inspect(&result["structuredContent"], "structured", &mut issues);
        inspect(&result["content"], "content", &mut issues);
        if !issues.is_empty() {
            failures.push(format!("{label}: {issues:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    check_module_rollups(owner).await?;
    for source_tool in [
        "ask",
        "blame",
        "dead_code",
        "files",
        "find",
        "history",
        "propose_rename",
        "trace_to_culprits",
    ] {
        assert!(
            contained_source.contains(source_tool),
            "{source_tool} did not exercise a source-bearing reply"
        );
    }
    eprintln!(
        "{case_count} scoped/unscoped query pairs across {} tools. Plain fixture text in {contained_source:?}",
        advertised.len()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_preserves_operation_errors_and_redacts_live_overlay_evidence() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let mut owner = fixture(dir.path()).await?;
    fs::write(
        dir.path().join("src/new.ts"),
        "/** ScopeCanaryLive */\nexport function renderFrameLive() { return 'ScopeCanaryLive'; }\n",
    )?;
    let result = owner.call("codevetra_context",json!({"task":"renderFrameLive","workingTree":"live","format":"json","retrievalMode":"deterministic","scope":{"changedPaths":["src/new.ts"]}})).await?;
    assert_ne!(result["result"]["isError"], true, "{result}");
    assert!(
        result["result"]["structuredContent"]
            .to_string()
            .contains("src/new.ts"),
        "{result}"
    );
    assert!(!result.to_string().contains("ScopeCanaryLive"), "{result}");
    let mut args = json!({"by":"invalid"});
    let plain = owner.call("codevetra_find", args.clone()).await?;
    args["scope"] = json!({"changedPaths":["src/","package.json"]});
    let scoped = owner.call("codevetra_find", args).await?;
    assert_eq!(plain["result"]["isError"], true);
    assert_eq!(scoped, plain);
    owner.close().await
}

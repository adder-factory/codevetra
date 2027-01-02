use super::*;
use codevetra_db::rocks::StorageRequest;
use codevetra_mcp::{
    ProtocolRevision, ProtocolServer, ServerConfig, ServerLimits, ServerMetadata, ToolProfile,
};
use serde_json::{Map, Value, json};
use std::{error::Error, fmt::Write as _, time::Duration};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

#[path = "worktree_overlay/tests.rs"]
mod linked_worktree;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explore_retains_large_native_allocations_without_exceeding_navigation_seed_bounds()
-> TestResult {
    let root = tempfile::tempdir()?;
    let mut source = String::new();
    for number in 0..30 {
        writeln!(
            source,
            "pub fn inventory_operation_{number}() -> u32 {{ {number} }}"
        )?;
    }
    std::fs::write(root.path().join("lib.rs"), source)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    for decision in ["native", "auto"] {
        let result = handler.call(ToolCall {
            name: super::super::EXPLORE_TOOL.to_owned(),
            arguments: json!({"query":"inventory operation", "mode":"deterministic", "decision":decision, "maxFiles":1})
                .as_object().cloned().ok_or("missing exploration arguments")?,
        }, ToolCallContext::local(Duration::from_secs(30))).await?;
        let result = result
            .structured_content()
            .ok_or("missing exploration result")?;
        assert_eq!(result["freshness"], "current");
        let evidence = &result["evidence"];
        assert!(
            evidence["sourceWindows"]
                .as_array()
                .is_some_and(|windows| windows.len() > 20)
        );
        assert_eq!(
            evidence["navigation"]["stop"],
            if decision == "native" {
                "native_requested"
            } else {
                "not_configured"
            }
        );
        assert_eq!(evidence["navigation"]["nativeSourceWindows"], 0);
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codevetra_name_migration_reopens_the_original_database_and_preserves_policy() -> TestResult
{
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join(".codevetra"))?;
    std::fs::create_dir(root.path().join("private"))?;
    std::fs::write(
        root.path().join("main.ts"),
        "export function visible() { return 1; }\n",
    )?;
    std::fs::write(
        root.path().join("private/secret.ts"),
        "export function excluded() {}\n",
    )?;
    std::fs::write(root.path().join(".codevetraignore"), "private/**\n")?;
    let config = br#"{"maxFileSize":1048576,"llm":{"provider":"external","apiKeyEnv":"PROVIDER_OWNED_KEY"}}"#;
    std::fs::write(root.path().join(".codevetra/config.json"), config)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let original = RocksProjectRuntime::open(root.path(), &control).await?;
    let report = original
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    original.shutdown().await?;
    drop(original);
    // Model a legacy installation without modifying any durable database bytes.
    std::fs::rename(
        root.path().join(".codevetra"),
        root.path().join(".cartograph"),
    )?;
    std::fs::rename(
        root.path().join(".codevetraignore"),
        root.path().join(".cartographignore"),
    )?;
    assert!(
        RocksProjectRuntime::open(root.path(), &control)
            .await
            .is_err()
    );
    let migration_root = root.path().to_path_buf();
    tokio::task::spawn_blocking(move || codevetra_config::migrate_project_name(&migration_root))
        .await??;
    assert!(codevetra_config::has_project_storage(root.path()).is_ok_and(|present| present));
    assert_eq!(
        std::fs::read(root.path().join(".codevetra/config.json"))?,
        config
    );
    let migrated = RocksProjectRuntime::open(root.path(), &control).await?;
    let status = migrated.status(&control).await?;
    assert_eq!(
        status
            .current
            .as_ref()
            .map(|revision| &revision.generation_id),
        Some(&report.revision.generation_id)
    );
    assert!(status.fresh);
    assert!(matches!(
        codevetra_config::migrate_project_name(root.path()),
        Err(codevetra_config::NameMigrationError::Busy)
    ));
    let handler = RocksHandler::new(migrated.clone(), false)?;
    let result = handler
        .call(
            ToolCall {
                name: super::super::FIND_TOOL.to_owned(),
                arguments: json!({"by":"name","query":"visible"})
                    .as_object()
                    .cloned()
                    .ok_or("arguments")?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    assert!(serde_json::to_string(&result.structured_content())?.contains("visible"));
    let restricted = RocksHandler::new(migrated.clone(), false)?
        .restrict(ToolProfile::Full, &["cartograph_find".to_owned()]);
    assert!(
        restricted
            .tools()
            .iter()
            .all(|tool| tool.name() != "codevetra_find")
    );
    assert!(
        restricted
            .tools()
            .iter()
            .any(|tool| tool.name() == "codevetra_status")
    );
    assert!(
        restricted
            .call(
                ToolCall {
                    name: "codevetra_find".to_owned(),
                    arguments: serde_json::from_value(json!({"by":"name","query":"visible"}))?,
                },
                ToolCallContext::local(Duration::from_secs(30))
            )
            .await
            .is_err()
    );
    handler.close().await?;
    Ok(())
}

fn trace_fixture_entry_id(value: &Value) -> Option<String> {
    if value.get("qualified_name").and_then(Value::as_str) == Some("endpoint") {
        return value.get("symbol_id")?.as_str().map(str::to_owned);
    }
    match value {
        Value::Object(map) => map.values().find_map(trace_fixture_entry_id),
        Value::Array(rows) => rows.iter().find_map(trace_fixture_entry_id),
        _ => None,
    }
}
async fn boundary_graph(
    handler: &RocksHandler,
    start: &str,
    direction: &str,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let result = handler
        .call(
            ToolCall {
                name: super::super::GRAPH_TOOL.to_owned(),
                arguments: json!({"start":start,"direction":direction,"depth":6,"limit":100})
                    .as_object()
                    .cloned()
                    .ok_or("arguments")?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    Ok(serde_json::to_value(result.structured_content())?)
}
fn graph_contains_name(value: &Value, name: &str) -> bool {
    if value.get("qualified_name").and_then(Value::as_str) == Some(name) {
        return true;
    }
    match value {
        Value::Object(map) => map.values().any(|value| graph_contains_name(value, name)),
        Value::Array(rows) => rows.iter().any(|value| graph_contains_name(value, name)),
        _ => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn application_boundaries_survive_native_publication_and_invalidate_on_registration_edit()
-> TestResult {
    let root = tempfile::tempdir()?;
    let source = "import { EventEmitter } from 'node:events'; import { onEvent } from './worker'; const bus = new EventEmitter(); bus.on('same',onEvent); export function send() { bus.emit('same'); }\n";
    std::fs::write(root.path().join("events.ts"), source)?;
    std::fs::write(
        root.path().join("worker.ts"),
        "export function onEvent() { return 1; }\n",
    )?;
    std::fs::write(
        root.path().join("events.test.ts"),
        "import { send } from './events'; export function test_event_delivery() { send(); }\n",
    )?;
    for arguments in [
        vec!["init", "-b", "main"],
        vec!["add", "."],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "baseline",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(root.path())
                .args(arguments)
                .output()?
                .status
                .success()
        );
    }
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let forward = boundary_graph(&handler, "send", "callees").await?;
    assert!(graph_contains_name(&forward, "onEvent"), "{forward}");
    assert!(serde_json::to_string(&forward)?.contains("possible_scoped_destination"));
    let reverse = boundary_graph(&handler, "onEvent", "impact").await?;
    assert!(graph_contains_name(&reverse, "send"), "{reverse}");
    std::fs::write(
        root.path().join("worker.ts"),
        "export function onEvent() { return 2; }\n",
    )?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    boundary_consumer_evidence(&handler).await?;
    std::fs::write(
        root.path().join("events.ts"),
        source.replace("bus.on('same'", "bus.on('different'"),
    )?;
    let warm = native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let changed = boundary_graph(&handler, "send", "callees").await?;
    assert!(!graph_contains_name(&changed, "onEvent"), "{changed}");
    assert!(serde_json::to_string(&changed)?.contains("no_supported_registration"));
    let rebuilt = native
        .index(
            codevetra_agent::RocksIndexOptions {
                force: true,
                ..Default::default()
            },
            &control,
        )
        .await?;
    assert_eq!(
        warm.revision.content_digest,
        rebuilt.revision.content_digest
    );
    assert!(!graph_contains_name(
        &boundary_graph(&handler, "send", "callees").await?,
        "onEvent"
    ));
    std::fs::write(root.path().join("events.ts"), "export function send() {}\n")?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let deleted = boundary_graph(&handler, "send", "callees").await?;
    assert!(!serde_json::to_string(&deleted)?.contains("boundary-v1"));
    handler.close().await?;
    Ok(())
}

async fn boundary_consumer_evidence(handler: &RocksHandler) -> TestResult {
    for (name, arguments, expected) in [
        (
            super::super::GRAPH_TOOL,
            json!({"start":"send","to":"onEvent","direction":"path","depth":8}),
            "event_dispatch",
        ),
        (
            super::super::AFFECTED_TOOL,
            json!({"files":["worker.ts"],"depth":8}),
            "events.test.ts",
        ),
        (
            super::super::CONTEXT_TOOL,
            json!({"task":"explain how send dispatches to onEvent","exactName":"send","maxNodes":50,"mode":"deterministic","format":"json","code":false,"workingTree":"off"}),
            "boundary-v1",
        ),
        (
            super::super::REVIEW_TOOL,
            json!({"mode":"context","baseRef":"HEAD","maxCallersPerSymbol":20}),
            "boundary-v1",
        ),
    ] {
        let result = handler
            .call(
                ToolCall {
                    name: name.to_owned(),
                    arguments: serde_json::from_value(arguments)?,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await?;
        let value = serde_json::to_value(result.structured_content())?;
        let encoded = serde_json::to_string(&value)?;
        assert!(encoded.contains(expected), "{name}: {encoded}");
        assert!(
            encoded.contains("application-boundaries-v1"),
            "{name}: missing coverage"
        );
        assert!(
            encoded.contains("generation"),
            "{name}: missing generation identity"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_trace_expands_exact_calls_once_and_exposes_recursion_staleness_and_limits()
-> TestResult {
    let root = tempfile::tempdir()?;
    let source = "export function mutate() { return 1; }\nexport async function endpoint(allowed: boolean) { if (!allowed) { throw Error('stop'); } try { await mutate(); endpoint(false); } finally { cleanup(); } }\n";
    std::fs::write(root.path().join("entry.ts"), source)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let call = |name: &str, arguments: Value| ToolCall {
        name: name.to_owned(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
    };
    let found = handler
        .call(
            call(
                super::super::NODE_TOOL,
                json!({"symbol":"endpoint","code":false}),
            ),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    let id = trace_fixture_entry_id(&serde_json::to_value(found.structured_content())?)
        .ok_or("entry id")?;
    let trace = handler
        .call(
            call(
                super::super::NAVIGATE_TOOL,
                json!({"operation":"trace","symbolId":id,"maxSteps":128,"maxDepth":2}),
            ),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    let report = trace.structured_content().ok_or("trace")?;
    let functions = report["functions"].as_array().ok_or("functions")?;
    assert_eq!(functions.len(), 2, "{report:?}");
    let root_trace = &functions[0];
    let calls = root_trace["calls"].as_array().ok_or("calls")?;
    assert!(calls.iter().any(|call| call["target"] == id
        && call["state"] == "definition_reuse_or_recursion_boundary"
        && call["expanded"] == true));
    assert!(
        calls
            .iter()
            .any(|call| call["state"] == "resolved_static_call" && call["expanded"] == true)
    );
    assert!(
        calls
            .iter()
            .any(|call| call["state"] == "unresolved_ambiguous_or_coarse_call")
    );
    assert_eq!(report["encodedBytes"], serde_json::to_vec(report)?.len());
    let limited = handler
        .call(
            call(
                super::super::NAVIGATE_TOOL,
                json!({"operation":"trace","symbolId":id,"maxSteps":2,"maxDepth":0}),
            ),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    assert_eq!(
        limited.structured_content().ok_or("limited")?["partial"],
        true
    );
    std::fs::write(
        root.path().join("entry.ts"),
        format!("// changed\n{source}"),
    )?;
    let stale = handler
        .call(
            call(
                super::super::NAVIGATE_TOOL,
                json!({"operation":"trace","symbolId":id}),
            ),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    let stale = stale.structured_content().ok_or("stale")?;
    assert_eq!(stale["fresh"], false);
    assert_eq!(stale["functions"], json!([]));
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_reuse_recovers_long_line_bytes_and_invalidates_changed_generations() -> TestResult {
    let root = tempfile::tempdir()?;
    let text = format!(
        "export function value() {{ /* {} */ return 1; }}\n",
        "😀a".repeat(60_000)
    );
    std::fs::write(root.path().join("entry.ts"), &text)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let call = |arguments: Value| ToolCall {
        name: super::super::FILES_TOOL.to_owned(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
    };
    let first = handler.call(call(json!({"format":"read","file":"entry.ts","byteOffset":0,"byteLimit":1024,"sourceReuse":"offer"})), ToolCallContext::local(Duration::from_secs(30))).await?;
    let first = first.structured_content().ok_or("first")?;
    let source = &first["evidence"]["source"];
    let token = source["sourceHandle"].as_str().ok_or("handle")?.to_owned();
    let end = source["excerpt"]["endByte"].as_u64().ok_or("end")?;
    let second = handler
        .call(
            call(json!({"format":"read","file":"entry.ts","byteOffset":end,"byteLimit":1024})),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    let second = second.structured_content().ok_or("second")?;
    let rest = &second["evidence"]["source"]["excerpt"];
    assert_eq!(rest["startByte"], end);
    let end2 = usize::try_from(rest["endByte"].as_u64().ok_or("end2")?)?;
    assert_eq!(
        format!(
            "{}{}",
            source["excerpt"]["text"].as_str().ok_or("text")?,
            rest["text"].as_str().ok_or("text")?
        ),
        &text[..end2]
    );
    let recovered = handler
        .call(
            call(json!({"format":"read","sourceHandle":token})),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    assert_eq!(
        recovered.structured_content().ok_or("recovered")?["source"]["excerpt"]["text"],
        source["excerpt"]["text"]
    );
    // Exact source also resolves through a canonical directory alias.
    let alias = root.path().join(".").display().to_string();
    let alias = handler
        .call(
            call(json!({"format":"read","sourceHandle":token,"projectPath":alias})),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    assert_eq!(
        alias.structured_content().ok_or("alias")?["source"]["excerpt"]["text"],
        source["excerpt"]["text"]
    );
    std::fs::write(root.path().join("entry.ts"), format!("// moved\n{text}"))?;
    assert!(
        handler
            .call(
                call(json!({"format":"read","sourceHandle":token})),
                ToolCallContext::local(Duration::from_secs(30))
            )
            .await
            .is_err()
    );
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    assert!(
        handler
            .call(
                call(json!({"format":"read","sourceHandle":token})),
                ToolCallContext::local(Duration::from_secs(30))
            )
            .await
            .is_err()
    );
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_allocation_review_keeps_changed_guards_and_cleanup_or_marks_source_incomplete()
-> TestResult {
    let root = tempfile::tempdir()?;
    let file = root.path().join("entry.ts");
    std::fs::write(
        &file,
        "export function save(allowed: boolean) { if (allowed) throw Error(); try { mutate(); } finally { cleanup(); } }\n",
    )?;
    for arguments in [
        vec!["init", "--quiet"],
        vec!["add", "entry.ts"],
        vec![
            "-c",
            "user.name=Navigation Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(root.path())
            .args(arguments)
            .status()?;
        assert!(status.success());
    }
    std::fs::write(
        &file,
        "export function save(allowed: boolean) { if (!allowed) throw Error(); try { mutate(); } finally { cleanup(); } }\n",
    )?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    for (detail, complete) in [("adaptive", true), ("outline", false)] {
        let result = handler
            .call(
                ToolCall {
                    name: super::super::REVIEW_TOOL.to_owned(),
                    arguments: json!({"mode":"context","baseRef":"HEAD","sourceDetail":detail})
                        .as_object()
                        .cloned()
                        .ok_or("missing review arguments")?,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await?;
        let evidence = result.structured_content().ok_or("missing review result")?;
        let allocation = &evidence["sourceAllocation"];
        assert_eq!(allocation["requiredBodiesComplete"], complete);
        let body = allocation["windows"]
            .as_array()
            .ok_or("missing review windows")?
            .iter()
            .find(|row| row["symbol"]["qualified_name"] == "save")
            .ok_or("missing changed function")?;
        if complete {
            let text = body["excerpt"]["text"]
                .as_str()
                .ok_or("missing required body")?;
            assert!(text.contains("if (!allowed) throw Error()"));
            assert!(text.contains("finally { cleanup(); }"));
        } else {
            assert!(body["excerpt"].is_null());
            assert!(
                allocation["incompletePriority"]
                    .as_array()
                    .is_some_and(|ids| !ids.is_empty())
            );
        }
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_allocation_keeps_selected_bodies_and_labels_same_file_sibling_outlines()
-> TestResult {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("src"))?;
    let mut source = "pub fn chosen() { let _value = 1; }\npub fn orchestrate(allowed: bool) { if !allowed { return; } chosen(); }\n".to_owned();
    for number in 0..12 {
        writeln!(
            source,
            "pub fn sibling_{number}() {{ let _value = {number}; }}"
        )?;
    }
    std::fs::write(root.path().join("src/app.rs"), source)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let response = handler.call(ToolCall {
        name: super::super::CONTEXT_TOOL.to_owned(),
        arguments: json!({"task":"change orchestrate through chosen", "exactName":"orchestrate", "exactPath":"src/app.rs",
            "format":"json", "retrievalMode":"deterministic", "workingTree":"off", "localLearning":"off", "maxNodes":30})
            .as_object().cloned().ok_or("missing context arguments")?,
    }, ToolCallContext::local(Duration::from_secs(30))).await?;
    let evidence = response
        .structured_content()
        .ok_or("missing context evidence")?;
    let windows = evidence["evidence"]["sourceWindows"]
        .as_array()
        .ok_or("missing source windows")?;
    for name in ["orchestrate", "chosen"] {
        let row = windows
            .iter()
            .find(|row| row["symbol"]["qualified_name"] == name)
            .ok_or("missing priority body")?;
        assert_eq!(row["representation"], "full");
        assert!(row["omitted_ranges"].as_array().is_some_and(Vec::is_empty));
    }
    let siblings = windows
        .iter()
        .filter(|row| {
            row["symbol"]["qualified_name"]
                .as_str()
                .is_some_and(|name| name.starts_with("sibling_"))
        })
        .collect::<Vec<_>>();
    assert!(
        !siblings.is_empty(),
        "fixture must include peripheral siblings"
    );
    for row in siblings {
        assert_eq!(row["representation"], "outline");
        assert!(row["excerpt"].is_null());
        assert!(
            row["omitted_ranges"]
                .as_array()
                .is_some_and(|ranges| !ranges.is_empty())
        );
    }
    assert_eq!(
        evidence["evidence"]["sourceWindowStatus"]["requiredBodiesComplete"],
        true
    );
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn source_allocation_accounts_for_json_escaping_and_reports_missing_required_body()
-> TestResult {
    use codevetra_agent::{
        ProjectCancellation, SourceAllocationOptions, SourceSelection, SourceSelectionPolicy,
    };
    use codevetra_db::{CurrentGenerationLookup, ExactTextLookup};
    let root = tempfile::tempdir()?;
    let source = format!("pub fn huge() {{ /* {} */ }}\n", "\\\"λ".repeat(20_000));
    std::fs::write(root.path().join("lib.rs"), source)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let database = native.database();
    let generation = database
        .current_generation_record(database.project_id())
        .await?
        .ok_or("missing generation")?;
    let symbols = database
        .exact_current_symbols_by_name(ExactTextLookup::new(
            CurrentGenerationLookup::new(database.project_id(), generation.generation_id()),
            "huge",
            10,
        ))
        .await?;
    let id = symbols
        .first()
        .ok_or("missing huge symbol")?
        .symbol_id()
        .clone();
    let runtime = ProjectRuntime::from_native(native.clone());
    for (limit, complete) in [(16 * 1024, false), (256 * 1024, true)] {
        let allocation = runtime
            .allocate_source_with_cancellation(
                codevetra_agent::SourceAllocationRequest::new(
                    generation.generation_id(),
                    vec![SourceSelection {
                        symbol_id: id.clone(),
                        prioritized: true,
                    }],
                    SourceAllocationOptions::new(SourceSelectionPolicy::Full, limit)?,
                ),
                ProjectCancellation::new(),
            )
            .await?
            .ok_or("generation changed")?;
        assert_eq!(
            serde_json::to_vec(&allocation)?.len(),
            allocation.encoded_bytes
        );
        assert!(allocation.encoded_bytes <= limit);
        assert_eq!(allocation.required_bodies_complete, complete);
        assert_eq!(allocation.incomplete_priority.is_empty(), complete);
    }
    native.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn position_navigation_preserves_imported_scip_occurrences_and_implementations() -> TestResult
{
    use codevetra_agent::{
        ProjectCancellation, ScipExportRequest, ScipImportLimits, ScipImportRequest,
    };
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("src"))?;
    let source = "export interface Task { execute(): void; }\nexport class Worker implements Task { execute() {} }\nexport function entry() { return new Worker(); }\n";
    std::fs::write(root.path().join("src/task.ts"), source)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let runtime = ProjectRuntime::from_native(native.clone());
    runtime
        .export_scip_with_cancellation(
            ScipExportRequest::new("navigation.scip", 10_000)?,
            ProjectCancellation::new(),
        )
        .await?;
    runtime
        .import_scip_with_cancellation(
            ScipImportRequest::new(
                "navigation.scip",
                ScipImportLimits::new(1_048_576, 10_000, 4)?,
            )?,
            ProjectCancellation::new(),
        )
        .await
        .map_err(|error| format!("SCIP import: {error:?}"))?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let line = source.lines().nth(1).ok_or("missing implementation")?;
    let definition = position_result(&handler, json!({"operation":"definition","file":"src/task.ts","line":2,"column":line.find("Task").ok_or("missing interface reference")?})).await?;
    assert_eq!(definition["state"], "resolved", "{definition}");
    assert!(
        definition["anchorSites"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|site| site["occurrence"]["resolution_provenance"]
                .as_str()
                .is_some_and(|text| text.contains("scip")))
    );
    let target = definition["definitions"][0]["symbol_id"].clone();
    let implementations = position_result(
        &handler,
        json!({"operation":"implementation","symbolId":target}),
    )
    .await?;
    assert_eq!(implementations["state"], "resolved", "{implementations}");
    assert!(
        implementations["implementations"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|symbol| symbol["qualified_name"] == "Worker")
    );
    assert!(
        implementations["relations"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn position_navigation_resolves_aliases_and_keeps_references_on_one_identity() -> TestResult {
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("src"))?;
    std::fs::write(
        root.path().join("src/left.ts"),
        "export function work() { return 1; }\n",
    )?;
    std::fs::write(
        root.path().join("src/right.ts"),
        "export function work() { return 2; }\nexport function unrelated() { return work(); }\n",
    )?;
    let entry = "import { work as run } from './left';\r\nexport function entry() { /* α😀 */ run(); run(); }\r\nexport function shadow(run: () => void) { run(); }\r\n";
    std::fs::write(root.path().join("src/entry.ts"), entry)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let source_line = entry.lines().nth(1).ok_or("missing line")?;
    let column = source_line.find("run()").ok_or("missing call")?;
    let resolved = position_result(
        &handler,
        json!({"operation":"definition","file":"src/entry.ts","line":2,"column":column}),
    )
    .await?;
    assert_eq!(resolved["state"], "resolved", "{resolved}");
    assert_eq!(resolved["definitions"][0]["path"], "src/left.ts");
    assert_eq!(
        resolved["anchorSites"][0]["occurrence"]["span_precision"],
        "exact"
    );
    let symbol = resolved["definitions"][0]["symbol_id"].clone();
    let page = position_result(
        &handler,
        json!({"operation":"references","symbolId":symbol,"limit":1}),
    )
    .await?;
    assert_eq!(page["references"].as_array().map(Vec::len), Some(1));
    assert_eq!(page["truncated"], true);
    let next = page["next"].clone();
    let following = position_result(
        &handler,
        json!({"operation":"references","symbolId":symbol,"limit":100,"after":next}),
    )
    .await?;
    assert_eq!(following["truncated"], false);
    for site in page["references"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(following["references"].as_array().into_iter().flatten())
    {
        assert_eq!(site["file"]["path"], "src/entry.ts");
        assert_eq!(site["occurrence"]["target_symbol_id"], symbol);
    }
    for position in [source_line.find("α").ok_or("missing comment")?, column + 3] {
        let empty = position_result(
            &handler,
            json!({"operation":"definition","file":"src/entry.ts","line":2,"column":position}),
        )
        .await?;
        assert_ne!(empty["state"], "resolved");
        assert!(empty["definitions"].as_array().is_some_and(Vec::is_empty));
    }
    let shadow_line = entry.lines().nth(2).ok_or("missing shadow line")?;
    let shadow = position_result(&handler, json!({"operation":"definition","file":"src/entry.ts","line":3,"column":shadow_line.rfind("run()").ok_or("missing shadow")?})).await?;
    assert!(
        shadow["definitions"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|row| row["symbol_id"] != symbol)
    );
    std::fs::write(root.path().join("src/entry.ts"), format!("\n{entry}"))?;
    let stale = position_result(
        &handler,
        json!({"operation":"definition","file":"src/entry.ts","line":2,"column":column}),
    )
    .await?;
    assert_eq!(stale["state"], "stale");
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    assert!(
        position_result(
            &handler,
            json!({"operation":"references","symbolId":symbol,"after":next})
        )
        .await
        .is_err()
    );
    handler.close().await?;
    Ok(())
}

async fn position_result(
    handler: &RocksHandler,
    arguments: Value,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let result = handler
        .call(
            ToolCall {
                name: super::super::NAVIGATE_TOOL.to_owned(),
                arguments: arguments.as_object().cloned().ok_or("missing arguments")?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    result
        .structured_content()
        .cloned()
        .map(Value::Object)
        .ok_or_else(|| "missing structured navigation result".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detector_coverage_distinguishes_unsupported_excluded_missing_and_evaluated() -> TestResult
{
    let root = tempfile::tempdir()?;
    std::fs::create_dir(root.path().join("src"))?;
    std::fs::create_dir(root.path().join("tests"))?;
    std::fs::write(
        root.path().join("src/lib.rs"),
        "pub fn rust_entry() -> u32 { 1 }\n",
    )?;
    std::fs::write(
        root.path().join("src/api.ts"),
        "export function danger(input: string) { return eval(input); }\nexport function safe(input: string) { return input; }\n",
    )?;
    std::fs::write(
        root.path().join("tests/api.test.ts"),
        "export function fixture(input: string) { return eval(input); }\n",
    )?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    let pending = coverage_result(&handler).await?;
    assert_eq!(pending["evidence"]["state"], "not_computed");
    assert_eq!(
        pending["evidence"]["catalog"].as_array().map(Vec::len),
        Some(35)
    );
    native
        .database()
        .refresh_current_structural_findings(
            native.database().project_id(),
            Duration::from_secs(30),
        )
        .await?;
    let ready = coverage_result(&handler).await?;
    let rows = ready["evidence"]["nativeSymbolPopulation"]
        .as_array()
        .ok_or("missing coverage")?;
    let find = |language, detector| {
        rows.iter()
            .find(|row| row["language"] == language && row["detector"] == detector)
            .ok_or("missing detector population")
    };
    let unsupported = find("rust", "dynamic_eval")?;
    assert_eq!(unsupported["state"], "unsupported");
    assert_eq!(unsupported["evaluatedSymbols"], 0);
    assert!(
        unsupported["unsupportedSymbols"]
            .as_u64()
            .ok_or("missing count")?
            > 0
    );
    let evaluated = find("typescript", "dynamic_eval")?;
    assert_eq!(evaluated["state"], "evaluated");
    assert_eq!(evaluated["findingCount"], 1);
    assert_eq!(evaluated["evaluatedSymbols"], 2);
    assert!(
        evaluated["excludedSymbols"]
            .as_u64()
            .ok_or("missing exclusions")?
            > 0
    );
    let missing = find("rust", "low_coverage")?;
    assert_eq!(missing["state"], "unavailable");
    assert_eq!(missing["evaluatedSymbols"], 0);
    assert_eq!(
        ready["evidence"]["projectLayerAnalysis"]["state"],
        "not_configured"
    );
    handler.close().await?;
    Ok(())
}

async fn coverage_result(handler: &RocksHandler) -> Result<Value, Box<dyn Error + Send + Sync>> {
    health_result(
        handler,
        "codevetra_biomarkers",
        json!({"mode":"coverage","format":"json"}),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseded_biomarkers_keep_their_findings_and_change_list_after_retention() -> TestResult {
    let root = tempfile::tempdir()?;
    let file = root.path().join("engine.ts");
    let removed = root.path().join("removed.rs");
    std::fs::write(
        &file,
        "export function engine(input: string) { return eval(input); }",
    )?;
    std::fs::write(&removed, "pub fn removed() {}")?;
    std::fs::write(root.path().join("same.rs"), "pub fn stable() {}")?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    let first = native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let database = native.database();
    database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
        .await?;
    let handler = RocksHandler::new(native.clone(), false)?;
    std::fs::remove_file(removed)?;
    std::fs::write(root.path().join("added.rs"), "pub fn added() {}")?;
    for n in 0..4 {
        std::fs::write(&file, format!("export function edited() {{ return {n}; }}"))?;
        native
            .index(codevetra_agent::RocksIndexOptions::default(), &control)
            .await?;
    }
    let current = native
        .status(&control)
        .await?
        .current
        .ok_or("missing generation")?;
    assert_ne!(current.generation_id, first.revision.generation_id);
    assert!(
        database
            .cached_current_structural_finding_stats(database.project_id())
            .await?
            .is_none()
    );
    let status = health_result(&handler, "codevetra_status", json!({"topBiomarkers":5})).await?;
    let historical = &status["featureReadiness"]["biomarkers"];
    assert_eq!(historical["state"], "stale");
    assert_eq!(historical["reason"], "generation_changed");
    assert_eq!(historical["stale"], true);
    assert_eq!(
        historical["generationId"],
        first.revision.generation_id.as_str()
    );
    assert_eq!(
        historical["currentGenerationId"],
        current.generation_id.as_str()
    );
    assert_eq!(
        historical["changedFiles"],
        json!(["added.rs", "engine.ts", "removed.rs"])
    );
    assert_eq!(historical["changedFilesTruncated"], false);
    assert_eq!(status["rollups"]["biomarkerRollupState"], "stale");
    assert_eq!(
        status["rollups"]["biomarkerProvenance"]["source"]["generationId"],
        historical["generationId"]
    );
    assert_eq!(historical["projectLayerAnalysis"]["state"], "not_included");
    assert_eq!(
        status["featureReadiness"]["readinessCountsAreCurrentGenerationFenced"],
        false
    );
    let ranked = health_result(
        &handler,
        "codevetra_biomarkers",
        json!({"mode":"ranked","biomarker":"dynamic_eval","minSeverity":"info","format":"json"}),
    )
    .await?;
    assert_eq!(ranked["freshness"], "stale");
    let evidence = &ranked["evidence"];
    assert_eq!(evidence["generationId"], historical["generationId"]);
    assert_eq!(evidence["changedFiles"], historical["changedFiles"]);
    assert_eq!(evidence["reason"], "generation_changed");
    assert_eq!(evidence["stale"], true);
    assert_eq!(evidence["total"], 1);
    assert_eq!(evidence["findings"][0]["path"], "engine.ts");
    assert_eq!(evidence["findings"][0]["finding"], "dynamic_eval");
    let coverage = coverage_result(&handler).await?;
    assert_eq!(coverage["evidence"]["stale"], true);
    database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
        .await?;
    let latest = coverage_result(&handler).await?;
    assert_eq!(latest["freshness"], "current");
    assert_eq!(latest["evidence"]["state"], "ready");
    handler.close().await?;
    Ok(())
}

async fn health_result(
    handler: &RocksHandler,
    name: &str,
    arguments: Value,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let result = handler
        .call(
            ToolCall {
                name: name.to_owned(),
                arguments: serde_json::from_value(arguments)?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    result
        .structured_content()
        .cloned()
        .map(Value::Object)
        .ok_or_else(|| "missing structured coverage".into())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_name_limit_prefers_definitions_over_parameters() -> TestResult {
    let root = tempfile::tempdir()?;
    let mut source = String::new();
    for number in 0..30 {
        writeln!(
            source,
            "pub fn consumer_{number}(shared: usize) -> usize {{ shared }}"
        )?;
    }
    std::fs::write(root.path().join("a.rs"), source)?;
    std::fs::write(root.path().join("z.rs"), "pub mod shared {}\n")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    let handler = RocksHandler::new(native, false)?;
    for (filter, kind) in [(None, "module"), (Some("parameter"), "parameter")] {
        let mut arguments = serde_json::from_value::<Map<String, Value>>(
            json!({"by":"name", "query":"shared", "limit":1}),
        )?;
        if let Some(filter) = filter {
            arguments.insert("kind".to_owned(), json!(filter));
        }
        let result = handler
            .call(
                ToolCall {
                    name: "codevetra_find".to_owned(),
                    arguments,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await?;
        let content = result.structured_content().ok_or("missing evidence")?;
        assert_eq!(content["evidence"]["rows"][0]["kind"], kind);
        assert!(content["evidence"]["truncated"].as_bool().unwrap_or(false));
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structural_role_sweep_reports_truncation_and_completes_across_cached_pages() -> TestResult
{
    use super::super::{
        ProjectCancellation, ProjectRuntime, RoleClassificationSweepRequest, RoleClassifier,
        STRUCTURAL_ROLE_MODEL, run_role_classification_sweep,
    };
    let root = tempfile::tempdir()?;
    let mut source = String::new();
    for number in 0..600 {
        writeln!(source, "pub fn worker_{number}() -> u32 {{ {number} }}")?;
    }
    std::fs::write(root.path().join("lib.rs"), source)?;
    let native =
        RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    native
        .index(
            codevetra_agent::RocksIndexOptions::default(),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
    let runtime = Arc::new(ProjectRuntime::from_native(native.clone()));
    for (limit, candidates, truncated) in [(1, 1, true), (1000, 599, false), (1, 0, false)] {
        let report = tokio::time::timeout(
            Duration::from_secs(10),
            run_role_classification_sweep(RoleClassificationSweepRequest {
                runtime: runtime.clone(),
                classifier: RoleClassifier::Structural,
                model: STRUCTURAL_ROLE_MODEL.to_owned(),
                cancellation: ProjectCancellation::new(),
                limit,
                concurrency: 2,
            }),
        )
        .await??;
        assert_eq!(report["candidates"], candidates);
        assert_eq!(report["classified"], candidates);
        assert_eq!(report["truncated"], truncated);
        assert_eq!(report["backendRequests"], 0);
    }
    native.shutdown().await?;
    Ok(())
}

/// Decision-tier settings whose credential helper always fails, so no request
/// can leave the machine.
#[cfg(unix)]
fn write_role_settings(root: &std::path::Path, features: &[&str]) -> TestResult {
    let settings = json!({"llm": {"enabled": true, "decisionLlm": {
        "provider": "typesafe",
        "model": "jev-1.16.0",
        "features": features,
        "apiKeyCommand": ["/bin/sh", "-c", "exit 1", "mid-sweep"],
    }}});
    std::fs::write(root.join(".codevetra/config.json"), settings.to_string())?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_change_during_a_sweep_does_not_store_roles_nobody_judged() -> TestResult {
    use super::super::{
        ProjectCancellation, ProjectRuntime, RoleClassificationSweepRequest, role_classifier,
        run_role_classification_sweep,
    };
    let root = tempfile::tempdir()?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    std::fs::write(
        root.path().join("lib.rs"),
        "pub fn settle_invoice(total: u32) -> u32 { total }\n",
    )?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    write_role_settings(root.path(), &["roles"])?;
    let (classifier, model) = role_classifier(root.path())?;
    assert_eq!(
        (classifier.label(), model.as_str()),
        ("jev", "jev-1.16.0+roles-v1")
    );
    write_role_settings(root.path(), &["explore"])?;
    let report = tokio::time::timeout(
        Duration::from_secs(10),
        run_role_classification_sweep(RoleClassificationSweepRequest {
            runtime: Arc::new(ProjectRuntime::from_native(native.clone())),
            classifier,
            model,
            cancellation: ProjectCancellation::new(),
            limit: 10,
            concurrency: 1,
        }),
    )
    .await??;
    assert_eq!(report["jevAbstained"], 0, "{report}");
    assert!(report["jevError"].is_string(), "{report}");
    assert_eq!(
        report["truncated"], true,
        "the symbol stays pending: {report}"
    );
    native.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_after_name_page_read_retries_the_whole_evidence_read() -> TestResult {
    let root = tempfile::tempdir()?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    std::fs::write(root.path().join("lib.rs"), "pub fn original() {}\n")?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    let handler = Arc::new(RocksHandler::new(native.clone(), false)?);
    let pause = Arc::new(super::super::TracePause {
        stage: "find-name-complete",
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *handler.handler.session_trace.pause.lock().await = Some(pause.clone());
    let reading = handler.clone();
    let work = tokio::spawn(async move {
        reading
            .call(
                ToolCall {
                    name: "codevetra_find".to_owned(),
                    arguments: serde_json::from_value(json!({"by":"name","query":"replacement"}))?,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await
            .map_err(|error| -> Box<dyn Error + Send + Sync> { Box::new(error) })
    });
    tokio::time::timeout(Duration::from_secs(3), pause.entered.notified()).await?;
    std::fs::write(root.path().join("lib.rs"), "pub fn replacement() {}\n")?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    *handler.handler.session_trace.pause.lock().await = None;
    pause.release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), work).await???;
    let evidence = result.structured_content().ok_or("evidence missing")?;
    assert_eq!(evidence["freshness"], "current");
    assert_eq!(evidence["evidence"]["rows"][0]["name"], "replacement");
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn name_lookup_retry_checks_the_actual_returned_generations_live_freshness() -> TestResult {
    for allow_stale in [false, true] {
        let root = tempfile::tempdir()?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        std::fs::write(root.path().join("lib.rs"), "pub fn original() {}\n")?;
        let native = RocksProjectRuntime::open(root.path(), &request).await?;
        native
            .index(codevetra_agent::RocksIndexOptions::default(), &request)
            .await?;
        let handler = Arc::new(RocksHandler::new(native.clone(), false)?);
        let pause = Arc::new(super::super::TracePause {
            stage: "find-name-lookup",
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *handler.handler.session_trace.pause.lock().await = Some(pause.clone());
        let reading = handler.clone();
        let work = tokio::spawn(async move {
            reading
                .call(
                    ToolCall {
                        name: "codevetra_find".to_owned(),
                        arguments: serde_json::from_value(
                            json!({"by":"name","query":"replacement","allowStale":allow_stale}),
                        )?,
                    },
                    ToolCallContext::local(Duration::from_secs(30)),
                )
                .await
                .map_err(|error| -> Box<dyn Error + Send + Sync> { Box::new(error) })
        });
        tokio::time::timeout(Duration::from_secs(3), pause.entered.notified()).await?;
        std::fs::write(root.path().join("lib.rs"), "pub fn replacement() {}\n")?;
        native
            .index(codevetra_agent::RocksIndexOptions::default(), &request)
            .await?;
        // The retry can read G1, but these newer bytes are not in that graph.
        std::fs::write(root.path().join("lib.rs"), "pub fn still_newer() {}\n")?;
        *handler.handler.session_trace.pause.lock().await = None;
        pause.release.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), work).await??;
        if allow_stale {
            let result = result?;
            let evidence = result.structured_content().ok_or("evidence missing")?;
            assert_eq!(evidence["freshness"], "stale");
            assert_eq!(evidence["evidence"]["rows"][0]["name"], "replacement");
        } else {
            assert!(
                result.is_err(),
                "stale replacement generation was labeled current"
            );
        }
        handler.close().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_name_retry_observes_edits_after_the_first_source_observation() -> TestResult {
    exact_name_retry_after_edit(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_find_returns_pinned_rows_or_the_release_stale_error_after_membership_drift()
-> TestResult {
    exact_name_retry_after_edit(true).await
}

async fn exact_name_retry_after_edit(membership: bool) -> TestResult {
    for allow_stale in [true, false] {
        let root = tempfile::tempdir()?;
        let file = root.path().join("lib.rs");
        std::fs::write(&file, "pub fn original() {}\n")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &request).await?;
        native
            .index(codevetra_agent::RocksIndexOptions::default(), &request)
            .await?;
        let handler = RocksHandler::new(native.clone(), false)?;
        let pause = |stage| {
            Arc::new(super::super::TracePause {
                stage,
                entered: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
            })
        };
        let before_source = pause("find-name-before-source");
        let retry_lookup = pause("find-name-lookup");
        *handler.handler.session_trace.pause.lock().await = Some(before_source.clone());
        let read = handler.call(
            ToolCall {
                name: "codevetra_find".into(),
                arguments: serde_json::from_value(
                    json!({"by":"name","query":"replacement","allowStale":allow_stale}),
                )?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        );
        let edit = async {
            tokio::time::timeout(Duration::from_secs(5), before_source.entered.notified()).await?;
            std::fs::write(&file, "pub fn replacement() {}\n")?;
            native
                .index(codevetra_agent::RocksIndexOptions::default(), &request)
                .await?;
            *handler.handler.session_trace.pause.lock().await = Some(retry_lookup.clone());
            before_source.release.notify_one();
            tokio::time::timeout(Duration::from_secs(5), retry_lookup.entered.notified()).await?;
            if membership {
                std::fs::write(root.path().join("added.rs"), "pub fn added() {}\n")?;
            } else {
                std::fs::write(&file, "pub fn newer_unpublished_replacement() {}\n")?;
            }
            *handler.handler.session_trace.pause.lock().await = None;
            retry_lookup.release.notify_one();
            TestResult::Ok(())
        };
        let (result, edited) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(read, edit) })
                .await?;
        edited?;
        if allow_stale {
            let result = result?;
            let evidence = result.structured_content().ok_or("missing evidence")?;
            assert_eq!(evidence["evidence"]["rows"][0]["name"], "replacement");
            assert_eq!(evidence["freshness"], "stale");
        } else {
            let error = result.err().ok_or("stale source accepted")?;
            assert_eq!(error.code().as_str(), "not_ready");
            assert!(
                error.diagnostic().is_none(),
                "the release stale error carries no retry hint"
            );
            assert_eq!(
                error.to_string(),
                super::super::stale_index_error().to_string()
            );
        }
        handler.close().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_read_preserves_indexed_metadata_when_membership_changes_after_admission()
-> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("lib.rs");
    let renamed = root.path().join("moved.rs");
    std::fs::write(&path, "pub fn target() {}\n")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    let published = native
        .index(codevetra_agent::RocksIndexOptions::default(), &request)
        .await?;
    let handler = RocksHandler::new(native, false)?;
    for allow_stale in [true, false] {
        let cancellation = codevetra_agent::ProjectCancellation::new().with_query_scope();
        let opening = handler
            .handler
            .runtime
            .freshness_status(cancellation.clone())
            .await?;
        assert!(opening.fresh);
        std::fs::rename(&path, &renamed)?;
        let result = super::super::CoreTools(&handler.handler)
            .dispatch(super::super::DispatchRequest {
                call: ToolCall {
                    name: "codevetra_files".into(),
                    arguments: serde_json::from_value(json!({
                        "format":"read","file":"lib.rs","allowStale":allow_stale
                    }))?,
                },
                context: ToolCallContext::local(Duration::from_secs(30)),
                cancellation,
                macro_stack: Vec::new(),
            })
            .await;
        if allow_stale {
            let result = result?;
            let packet = result
                .structured_content()
                .ok_or("missing indexed evidence")?;
            assert_eq!(packet["freshness"], "stale");
            let source = &packet["evidence"]["source"];
            assert_eq!(source["file"]["path"], "lib.rs");
            assert_eq!(
                source["file"]["generation_id"],
                json!(published.revision.generation_id)
            );
            assert_eq!(source["fresh"], false);
            assert_eq!(source["fileFresh"], false);
            assert_eq!(source.get("liveSourceRevision"), Some(&Value::Null));
            assert!(source["excerpt"].is_null());
        } else {
            let error = result
                .err()
                .ok_or("strict files read admitted stale source")?;
            assert_eq!(error, super::super::stale_index_error());
            assert_eq!(error.code().as_str(), "not_ready");
            assert!(error.diagnostic().is_none());
        }
        std::fs::rename(&renamed, &path)?;
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_source_audits_retain_generation_identity_without_unverified_classifications_or_spans()
-> TestResult {
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("lib.rs"), "pub fn target() {}\n")?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    let indexed = native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native, false)?;
    let cancellation = codevetra_agent::ProjectCancellation::new().with_query_scope();
    assert!(
        handler
            .handler
            .runtime
            .freshness_status(cancellation.clone())
            .await?
            .fresh
    );
    std::fs::write(root.path().join("added.rs"), "pub fn added() {}\n")?;
    for (tool, args) in [
        ("codevetra_imports", json!({"allowStale":true})),
        (
            "codevetra_propose_rename",
            json!({"symbol":"target","newName":"renamed","allowStale":true}),
        ),
    ] {
        let core = super::super::CoreTools(&handler.handler);
        let dispatch = |arguments| {
            core.dispatch(super::super::DispatchRequest {
                call: ToolCall {
                    name: tool.into(),
                    arguments,
                },
                context: ToolCallContext::local(Duration::from_secs(30)),
                cancellation: cancellation.clone(),
                macro_stack: Vec::new(),
            })
        };
        let mut arguments = serde_json::from_value::<Map<String, Value>>(args)?;
        arguments.insert("allowStale".into(), Value::Bool(false));
        let strict = dispatch(arguments.clone())
            .await
            .err()
            .ok_or("strict audit accepted stale source")?;
        assert_eq!(strict.code().as_str(), "not_ready", "{tool}");
        assert_eq!(
            strict.wire_message(),
            "CodeVetra index is stale; synchronize it or explicitly set allowStale to true",
            "{tool}"
        );
        assert!(strict.diagnostic().is_none(), "{tool}");
        arguments.insert("allowStale".into(), Value::Bool(true));
        let result = dispatch(arguments).await?;
        let reply = result
            .structured_content()
            .ok_or("missing audit evidence")?;
        assert_eq!(reply["freshness"], "stale", "{tool}");
        let evidence = &reply["evidence"];
        assert_eq!(
            evidence["generationId"],
            json!(indexed.revision.generation_id),
            "{tool}"
        );
        assert_eq!(
            evidence["sourceRevision"],
            json!(indexed.revision.source_revision),
            "{tool}"
        );
        assert_eq!(evidence["state"], "source_changed", "{tool}");
        assert!(
            evidence["hits"].is_null() && evidence["plan"].is_null(),
            "{tool}"
        );
        if tool == "codevetra_propose_rename" {
            assert_eq!(evidence["definition"]["qualified_name"], "target");
        }
    }
    handler.close().await?;
    Ok(())
}

#[test]
fn strict_import_and_rename_generation_changes_use_the_release_stale_message() {
    use super::super::{import_audit_error, rename_plan_error};
    use codevetra_agent::{ImportAuditError, RenamePlanError};

    for error in [
        import_audit_error(ImportAuditError::GenerationChanged, false),
        rename_plan_error(RenamePlanError::GenerationChanged, false),
    ] {
        assert_eq!(error.code().as_str(), "not_ready");
        assert_eq!(
            error.wire_message(),
            "CodeVetra index is stale; synchronize it or explicitly set allowStale to true"
        );
        assert!(error.diagnostic().is_none());
    }
    assert_eq!(
        import_audit_error(ImportAuditError::EvidenceMismatch, false).wire_message(),
        "Import classification requires a fresh unchanged source generation; synchronize and retry"
    );
    assert_eq!(
        rename_plan_error(RenamePlanError::EvidenceMismatch, false).wire_message(),
        "Rename planning requires a fresh unchanged source generation; synchronize and retry"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restoring_indexed_bytes_cannot_erase_a_source_change_observed_by_an_audit() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = root.path().join("lib.rs");
    let original = "pub fn target() {}\n";
    std::fs::write(&path, original)?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    let published = native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native, false)?;
    for (name, arguments) in [
        ("codevetra_imports", json!({"allowStale":true})),
        (
            "codevetra_propose_rename",
            json!({"symbol":"target","newName":"new_target","allowStale":true}),
        ),
    ] {
        std::fs::write(&path, "pub fn target() { let _ = 1; }\n")?;
        let pause = Arc::new(super::super::TracePause {
            stage: "stale-audit-generation",
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *handler.handler.session_trace.pause.lock().await = Some(pause.clone());
        let read = handler.call(
            ToolCall {
                name: name.into(),
                arguments: serde_json::from_value(arguments)?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        );
        let restore = async {
            tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()).await?;
            std::fs::write(&path, original)?;
            pause.release.notify_one();
            TestResult::Ok(())
        };
        let (result, restored) = tokio::join!(read, restore);
        restored?;
        let result = result?;
        let reply = result
            .structured_content()
            .ok_or("missing pinned audit evidence")?;
        assert_eq!(reply["freshness"], "stale");
        assert_eq!(
            reply["evidence"]["generationId"],
            json!(published.revision.generation_id)
        );
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_wrapper_drains_cancelled_trace_initialization_without_a_late_session()
-> TestResult {
    cancel_trace_stage("initialize").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_wrapper_drains_cancelled_trace_recording_and_keeps_completed_tool_result()
-> TestResult {
    cancel_trace_stage("record").await
}

async fn cancel_trace_stage(stage: &'static str) -> TestResult {
    let root = tempfile::tempdir()?;
    let native =
        RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    let handler = Arc::new(RocksHandler::new(native.clone(), false)?);
    let pause = Arc::new(super::super::TracePause {
        stage,
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    *handler.handler.session_trace.pause.lock().await = Some(pause.clone());
    let protocol = ProtocolServer::from_shared(
        ServerConfig::new(
            ServerMetadata::codevetra(),
            ToolProfile::Full,
            ServerLimits::default(),
        ),
        handler.clone(),
    )?;
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server);
    let server_task = tokio::spawn(async move { protocol.serve(server_read, server_write).await });
    let (client_read, mut writer) = tokio::io::split(client);
    let mut reader = BufReader::new(client_read);
    let meta = json!({"io.modelcontextprotocol/protocolVersion":ProtocolRevision::NEWEST,"io.modelcontextprotocol/clientInfo":{"name":"native-lifecycle","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}});
    writer.write_all(format!("{}\n", json!({"jsonrpc":"2.0","id":"traced","method":"tools/call","params":{"_meta":meta,"name":"codevetra_playbook","arguments":{}}})).as_bytes()).await?;
    tokio::time::timeout(Duration::from_secs(5), pause.entered.notified()).await?;
    writer.write_all(format!("{}\n{}\n",json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"traced","reason":"test cancellation"}}),json!({"jsonrpc":"2.0","id":"barrier","method":"server/discover","params":{"_meta":meta}})).as_bytes()).await?;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line)).await??;
    let barrier: Value = serde_json::from_str(&line)?;
    assert_eq!(
        barrier["id"], "barrier",
        "native call completed before its admitted work was released"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(25),
            reader.read_line(&mut String::new())
        )
        .await
        .is_err()
    );
    pause.release.notify_one();
    if stage == "record" {
        line.clear();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await??;
        let actual: Value = serde_json::from_str(&line)?;
        assert_eq!(actual["id"], "traced");
        assert_ne!(
            actual["result"]["isError"], true,
            "a completed business result was lost: {actual}"
        );
    }
    let sessions = native
        .database()
        .list_mcp_sessions(native.database().project_id(), 10)
        .await?;
    assert_eq!(sessions.len(), usize::from(stage == "record"));
    for session in sessions {
        assert_eq!(session.tool_count(), 0);
    }
    writer.shutdown().await?;
    tokio::time::timeout(Duration::from_secs(5), server_task).await???;
    line.clear();
    reader.read_to_string(&mut line).await?;
    assert_eq!(
        line, "",
        "cancelled trace initialization started new business work"
    );
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn production_wrapper_cancelled_cold_admission_keeps_cached_project_responsive() -> TestResult
{
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    // A read-only call is only routed to a project that already has storage.
    RocksProjectRuntime::open(other.path(), &request)
        .await?
        .shutdown()
        .await?;
    let other_root = other.path().canonicalize()?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    let handler = Arc::new(RocksHandler::new(native, false)?);
    let admitted = async || {
        let state = handler.handler.project_cache.state.lock().await;
        state.runtimes.contains_key(&other_root)
    };
    let opening = handler.handler.project_cache.opening.lock().await;
    let context = ToolCallContext::local(Duration::from_secs(5));
    let cancelled = context.clone();
    let routed = handler.clone();
    let arguments = serde_json::Map::from_iter([(
        "projectPath".to_owned(),
        json!(other.path().to_str().ok_or("other path")?),
    )]);
    let waiter = tokio::spawn(async move {
        routed
            .call(
                ToolCall {
                    name: "codevetra_playbook".to_owned(),
                    arguments,
                },
                cancelled,
            )
            .await
    });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    let cached = tokio::time::timeout(
        Duration::from_secs(1),
        handler.call(
            ToolCall {
                name: "codevetra_playbook".to_owned(),
                arguments: serde_json::Map::new(),
            },
            ToolCallContext::local(Duration::from_secs(5)),
        ),
    )
    .await??;
    assert!(!cached.is_error());
    context.cancellation().cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await??
            .is_err()
    );
    assert!(!admitted().await);
    drop(opening);
    let expired = ToolCallContext::local(Duration::from_nanos(1));
    tokio::time::sleep(Duration::from_millis(1)).await;
    let rejected = handler
        .call(
            ToolCall {
                name: "codevetra_playbook".to_owned(),
                arguments: serde_json::Map::from_iter([(
                    "projectPath".to_owned(),
                    json!(other.path().to_str().ok_or("other path")?),
                )]),
            },
            expired,
        )
        .await;
    assert!(rejected.is_err());
    assert!(!admitted().await);
    handler.close().await?;
    Ok(())
}

/// Admission and opening are two steps, and another process can remove storage in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_removed_after_admission_is_not_created_again_by_a_reader() -> TestResult {
    let root = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    RocksProjectRuntime::open(other.path(), &request)
        .await?
        .shutdown()
        .await?;
    let other_root = other.path().canonicalize()?;
    let native = RocksProjectRuntime::open(root.path(), &request).await?;
    let handler = RocksHandler::new(native, false)?;
    let context = ToolCallContext::local(Duration::from_secs(30));
    let route = handler
        .handler
        .project_cache
        .resolve_route(
            other_root.to_str().ok_or("other path")?,
            crate::mcp_handler::ProjectNeed::Read,
        )
        .await
        .map_err(|error| format!("{error:?}"))?;
    let storage = other_root.join(".codevetra/data");
    std::fs::remove_dir_all(&storage)?;
    let opened = handler
        .handler
        .project_cache
        .runtime_at(&route.root, route.creation, &context)
        .await;
    assert_eq!(
        opened.err(),
        Some(crate::mcp_handler::ProjectRouteError::NotInitialized)
    );
    assert!(!storage.exists(), "a read created storage again");
    handler.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_control_replies_bypass_trace_initialization_and_recording() -> TestResult {
    use super::super::{
        AdminAction, AdminJobRequest, ProjectCancellation, ProjectError, TracePause,
        TraceQueryTools,
    };
    for stage in ["initialize", "record"] {
        let root = tempfile::tempdir()?;
        let native =
            RocksProjectRuntime::open(root.path(), &StorageRequest::new(Duration::from_secs(30))?)
                .await?;
        let handler = Arc::new(RocksHandler::new(native.clone(), false)?);
        if stage == "record" {
            assert!(
                TraceQueryTools(&handler.handler)
                    .ensure_trace_session()
                    .await
                    .is_some()
            );
        }
        let pause = Arc::new(TracePause {
            stage,
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *handler.handler.session_trace.pause.lock().await = Some(pause.clone());
        let cancellation = ProjectCancellation::new();
        let wait = cancellation.clone();
        let started = handler
            .handler
            .admin_jobs
            .start(AdminJobRequest {
                action: AdminAction::Index,
                cancellation,
                operation: async move {
                    wait.cancelled().await;
                    Err::<Value, ProjectError>(ProjectError::RequestCancelled)
                },
            })
            .await?;
        for (action, expected) in [("status", "running"), ("cancel", "cancelling")] {
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                handler.call(
                    ToolCall {
                        name: "codevetra_admin".to_owned(),
                        arguments: serde_json::from_value(
                            json!({"action":action, "jobId":started.job_id}),
                        )?,
                    },
                    ToolCallContext::local(Duration::from_secs(5)),
                ),
            )
            .await??;
            let value: Value =
                serde_json::from_str(result.primary_text().ok_or("control result missing")?)?;
            assert_eq!(value["status"], expected);
        }
        let sessions = native
            .database()
            .list_mcp_sessions(native.database().project_id(), 10)
            .await?;
        assert_eq!(sessions.len(), usize::from(stage == "record"));
        assert!(sessions.iter().all(|session| session.tool_count() == 0));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), pause.entered.notified())
                .await
                .is_err()
        );
        *handler.handler.session_trace.pause.lock().await = None;
        handler.close().await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn mapped_checkout() -> Result<(tempfile::TempDir, RocksHandler), Box<dyn Error + Send + Sync>>
{
    let mirror = tempfile::tempdir()?;
    let project = mirror.path().join("app");
    let server = mirror.path().canonicalize()?;
    std::fs::create_dir_all(project.join(".codevetra"))?;
    let client = "/workspace/example";
    let config = json!({"pathMap":{(server.to_str().ok_or("invalid fixture root")?):client}});
    std::fs::write(
        project.join(".codevetra/config.json"),
        serde_json::to_vec(&config)?,
    )?;
    std::fs::create_dir(project.join("src"))?;
    let source = format!("// {}\npub fn example() {{}}\n", server.display());
    std::fs::write(project.join("src/lib.rs"), &source)?;
    std::fs::write(project.join("src/other.rs"), "pub fn another() {}\n")?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(&project, &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let handler = RocksHandler::new(native, false)?;
    Ok((mirror, handler))
}

#[cfg(unix)]
async fn mapped_tool(
    handler: &RocksHandler,
    name: &str,
    args: Value,
) -> Result<codevetra_mcp::ToolResult, Box<dyn Error + Send + Sync>> {
    Ok(handler
        .call(
            ToolCall {
                name: name.to_owned(),
                arguments: serde_json::from_value(args)?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broken_config_preserves_diagnostics_and_rejects_untranslatable_paths() -> TestResult {
    let project = tempfile::tempdir()?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    std::fs::write(project.path().join("lib.rs"), "pub fn retained() {}")?;
    std::fs::write(project.path().join("1:skipped.py"), "def omitted(): pass\n")?;
    let runtime = RocksProjectRuntime::open(project.path(), &control).await?;
    runtime
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let native = runtime.status(&control).await?;
    assert!(native.fresh);
    assert!(!native.completeness.complete);
    assert_eq!(native.completeness.skipped_item_count, 1);
    let handler = RocksHandler::new(runtime, false)?;
    let config = project.path().join(".codevetra/config.json");
    for (contents, reason, source_available) in [
        (Some(b"{".to_vec()), "invalid", false),
        (Some(vec![b' '; 1024 * 1024 + 1]), "too large", false),
        (None, "unavailable", false),
        (
            Some(br#"{"pathMap":{"relative":"/client"}}"#.to_vec()),
            "invalid",
            true,
        ),
    ] {
        if let Some(contents) = contents {
            std::fs::write(&config, contents)?;
        } else {
            // A directory cannot be read as a config file, including when tests run as root.
            std::fs::create_dir(&config)?;
        }
        for (tool, args) in [
            ("codevetra_status", json!({})),
            ("codevetra_admin", json!({"action":"doctor"})),
        ] {
            let result = mapped_tool(&handler, tool, args).await?;
            let observation = result.structured_content().ok_or("missing diagnostic")?;
            assert_eq!(observation["pathMapping"]["state"], "unavailable");
            assert!(
                observation["pathMapping"]["reason"]
                    .as_str()
                    .is_some_and(|s| s.contains(reason))
            );
            assert!(observation["project"]["snapshot"]["current"]["generation_id"].is_string());
            if !source_available {
                assert_eq!(observation["project"]["freshness_state"], "unavailable");
            }
            assert_eq!(observation["project"]["complete"], false);
            assert_eq!(observation["project"]["skipped_item_count"], 1);
            assert_eq!(observation["project"]["unindexable_file_count"], 1);
            assert_eq!(observation["project"]["failed_parse_count"], 0);
            assert_eq!(observation["project"]["skipped_parse_count"], 0);
            assert_eq!(
                observation["project"]["snapshot"]["current"]["skipped_items"]["items"][0]["path"],
                "1:skipped.py"
            );
        }
        let failed = handler
            .call(
                ToolCall {
                    name: "codevetra_files".to_owned(),
                    arguments: serde_json::from_value(
                        json!({"format":"read","file":"/client/lib.rs"}),
                    )?,
                },
                ToolCallContext::local(Duration::from_secs(30)),
            )
            .await;
        let error = failed.err().ok_or("untranslated path was admitted")?;
        assert_eq!(error.code(), codevetra_mcp::ToolErrorCode::InvalidArguments);
        assert!(error.wire_message().contains("pathMap"));
        assert!(error.wire_message().contains(reason));
        if source_available {
            check_broken_map_outputs(&handler).await?;
        }
        if config.is_dir() {
            std::fs::remove_dir(&config)?;
        } else {
            std::fs::remove_file(&config)?;
        }
    }
    std::fs::write(config, "{}")?;
    let result = mapped_tool(&handler, "codevetra_status", json!({})).await?;
    assert!(
        result
            .structured_content()
            .ok_or("missing recovered status")?
            .get("pathMapping")
            .is_none()
    );
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
fn assert_mapping_warning(wire: &Value) {
    let reason = "Cannot load pathMap: CodeVetra project configuration is invalid";
    assert_eq!(
        wire["structuredContent"]["pathMapping"],
        json!({"state":"unavailable","reason":reason})
    );
    let warning =
        format!("pathMapping unavailable. {reason}. Absolute paths use the server namespace.");
    assert_eq!(wire["content"][1], json!({"type":"text","text":warning}));
    assert!(
        wire["content"]
            .as_array()
            .is_some_and(|blocks| blocks.len() == 2)
    );
}

#[cfg(unix)]
async fn check_broken_map_outputs(handler: &RocksHandler) -> TestResult {
    let discovery = mapped_tool(handler, "codevetra_host", json!({"mode":"discover"})).await?;
    assert_mapping_warning(&serde_json::to_value(discovery)?);
    mapped_tool(handler, "codevetra_session", json!({
        "action":"macro_save","name":"check-map","steps":[{"tool":"codevetra_host","args":{"mode":"discover"}}]
    })).await?;
    let replay = mapped_tool(
        handler,
        "codevetra_session",
        json!({"action":"macro_run","name":"check-map"}),
    )
    .await?;
    let report = replay.structured_content().ok_or("missing macro report")?;
    let step = &report["steps"][0];
    assert_eq!(step["success"], true);
    assert_eq!(step["pathMapping"]["state"], "unavailable");
    assert!(
        step["output"]
            .as_str()
            .is_some_and(|s| s.starts_with("pathMapping unavailable."))
    );
    assert_mapping_warning(&serde_json::to_value(replay)?);
    let relative = mapped_tool(
        handler,
        "codevetra_files",
        json!({"format":"read","file":"lib.rs"}),
    )
    .await?;
    assert!(
        relative
            .primary_text()
            .is_some_and(|text| text.contains("retained"))
    );
    assert!(
        relative
            .structured_content()
            .is_some_and(|fields| !fields.contains_key("pathMapping"))
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_and_unmapped_tool_text_preserve_each_wire_format() -> TestResult {
    use super::super::{
        BiomarkerPresentation, IndexFreshness, ProjectRuntimeCache, biomarker_result, files_result,
        json_result, mapped_paths::Output, render_verification_markdown, text_json_result,
    };
    let project = tempfile::tempdir()?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(project.path(), &control).await?;
    let handler = RocksHandler::new(native, false)?;
    let config = project.path().join(".codevetra/config.json");
    let path = "/srv/app/lib.rs";
    let files = json!({"format":"flat","inventory":{"totalFiles":1,"files":[{"path":path}]}});
    let biomarkers = json!({"mode":"ranked","total":1,"findings":[{
        "finding":"complexity","severity":"warning","metric":7,"path":path,"startLine":2,"qualifiedName":"example"
    }]});
    let verify = json!({"changedFiles":[path]});
    let rows = json!([{"path":path}]);
    let cases = [
        (
            "codevetra_files",
            files_result(IndexFreshness::Current, &files, true)?,
            "## Indexed files — flat (1/1)\n- @path@",
            "/evidence/inventory/files/0/path",
        ),
        (
            "codevetra_biomarkers",
            biomarker_result(
                IndexFreshness::Current,
                &biomarkers,
                BiomarkerPresentation {
                    format: "markdown",
                    low_tokens: true,
                },
            )?,
            "# code-health warning+ shown=1/total=1\nwarning complexity metric=7 centrality=unscored @path@:2 example",
            "/evidence/findings/0/path",
        ),
        (
            "codevetra_verify",
            text_json_result(&verify, render_verification_markdown(&verify))?,
            "## Verification plan\n\n**Status:** ready\n\n_Commands are recommendations only; CodeVetra did not execute repository code._\n\n```json\n{\n  \"changedFiles\": [\n    \"@path@\"\n  ]\n}\n```",
            "/changedFiles/0",
        ),
        (
            "codevetra_blame",
            json_result(&rows)?,
            "[\n  {\n    \"path\": \"@path@\"\n  }\n]",
            "/result/0/path",
        ),
    ];
    for (settings, expected_path, unavailable) in [
        ("{}", path, false),
        (
            r#"{"pathMap":{"/srv/app":"/client"}}"#,
            "/client/lib.rs",
            false,
        ),
        (r#"{"pathMap":{"relative":"/client"}}"#, path, true),
    ] {
        std::fs::write(&config, settings)?;
        let cache = ProjectRuntimeCache::new(&handler.handler.runtime);
        for (tool, original, golden, pointer) in &cases {
            let call = ToolCall {
                name: (*tool).to_owned(),
                arguments: serde_json::from_value(match *tool {
                    "codevetra_files" => json!({"format":"flat","lowTokens":true}),
                    "codevetra_biomarkers" => json!({"mode":"ranked","lowTokens":true}),
                    "codevetra_blame" => json!({"file":"lib.rs","startLine":1}),
                    _ => json!({"format":"markdown"}),
                })?,
            };
            let result = Output::for_call(&call)
                .ok_or("missing presentation")?
                .present(original.clone(), &cache)
                .await?;
            let wire = serde_json::to_value(result)?;
            let structured = &wire["structuredContent"];
            assert_eq!(
                structured.pointer(pointer),
                Some(&json!(expected_path)),
                "{tool}"
            );
            assert_eq!(
                wire["content"][0]["text"],
                golden.replace("@path@", expected_path),
                "{tool}"
            );
            if unavailable {
                assert_mapping_warning(&wire);
            } else {
                assert!(structured.get("pathMapping").is_none());
                assert_eq!(wire["content"].as_array().ok_or("missing text")?.len(), 1);
            }
        }
    }
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn cancelled_socket_path_admission_preserves_project_config() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let root = tempfile::tempdir()?;
        let control = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &control).await?;
        let handler = RocksHandler::new(native, false)?;
        let mut socket = handler.socket_scope(handler.handler.runtime.clone());
        socket.defaults.execution.trace_calls = false;
        let config = root.path().join(".codevetra/config.json");
        std::fs::write(&config, b"{}")?;
        let context = ToolCallContext::local(Duration::from_secs(30));
        let call = ToolCall {
            name: "codevetra_admin".to_owned(),
            arguments: serde_json::from_value(json!({
                "action":"llm-apply","preset":"local-llama-cpp","minimal":true,"dir":"models"
            }))?,
        };

        // Hold the only blocking worker until the socket call has queued its path check.
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = tokio::task::spawn_blocking(move || wait.recv());
        let mut pending = socket.call(call, context.clone());
        assert!(futures_util::poll!(pending.as_mut()).is_pending());
        context.cancellation().cancel();
        release.send(())?;
        worker.await??;

        let error = pending
            .await
            .err()
            .ok_or("cancelled admin call succeeded")?;
        assert_eq!(error.code(), codevetra_mcp::ToolErrorCode::Unavailable);
        assert_eq!(std::fs::read(config)?, b"{}");
        handler.close().await?;
        Ok(())
    })
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_checkout_routes_clients_and_projects_every_discovery_path() -> TestResult {
    let (mirror, handler) = mapped_checkout().await?;
    let server = mirror.path().canonicalize()?;
    let client = "/workspace/example";
    let run = |name, args| mapped_tool(&handler, name, args);
    let discovery = run(
        "codevetra_host",
        json!({"mode":"discover","projectPath":"/workspace/example/app","path":client}),
    )
    .await?;
    let structured = discovery
        .structured_content()
        .ok_or("missing discovery result")?;
    assert_eq!(structured["discovery"]["root"], client);
    assert_eq!(
        structured["discovery"]["projects"][0]["path"],
        "/workspace/example/app"
    );
    let text: Value = serde_json::from_str(discovery.primary_text().ok_or("missing text")?)?;
    assert_eq!(text["discovery"], structured["discovery"]);
    let found = run(
        "codevetra_find",
        json!({"by":"path","query":"/workspace/example/app/src/lib.rs"}),
    )
    .await?;
    let evidence = found.structured_content().ok_or("missing file result")?;
    assert_eq!(evidence["evidence"]["file"]["path"], "src/lib.rs");
    assert!(
        run(
            "codevetra_find",
            json!({"by":"path","query":"/workspace/example/app/../other.rs"})
        )
        .await
        .is_err()
    );
    let files = run(
        "codevetra_files",
        json!({"format":"module","dir":"/workspace/example/app/src"}),
    )
    .await?;
    assert!(
        files
            .structured_content()
            .is_some_and(|content| content["evidence"]["directory"] == "src")
    );
    let read = run(
        "codevetra_files",
        json!({"format":"read","file":"/workspace/example/app/src/lib.rs"}),
    )
    .await?;
    // A mirror path occurring in source code is literal evidence, even when its enclosing file is mapped.
    assert!(
        read.primary_text()
            .is_some_and(|text| text.contains(server.to_string_lossy().as_ref()))
    );
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_clients_name_a_linked_worktree_in_their_own_paths() -> TestResult {
    let (mirror, handler) = mapped_checkout().await?;
    let server = mirror.path().canonicalize()?;
    let project = server.join("app");
    // The worktree checks out the project configuration but has no index of its own.
    for arguments in [
        &["init", "--quiet"][..],
        &["add", "src", ".codevetra/config.json"],
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
        &["worktree", "add", "--quiet", "-b", "topic", "../topic"],
    ] {
        let status = std::process::Command::new("git")
            .current_dir(&project)
            .args(arguments)
            .status()?;
        assert!(status.success(), "git {arguments:?}");
    }
    std::fs::write(server.join("topic/src/added.rs"), "pub fn added() {}\n")?;
    for argument in ["overlayPath", "projectPath"] {
        let mut arguments = json!({"by":"name","query":"added"});
        arguments[argument] = json!("/workspace/example/topic");
        let found = mapped_tool(&handler, "codevetra_find", arguments).await?;
        let reply = found.structured_content().ok_or("missing find result")?;
        let overlay = &reply["worktreeOverlay"];
        assert_eq!(
            overlay["relation"]["worktree"], "/workspace/example/topic",
            "{argument}"
        );
        assert_eq!(
            overlay["relation"]["indexedCheckout"],
            "/workspace/example/app"
        );
        assert_eq!(overlay["evidence"]["symbols"][0]["path"], "src/added.rs");
        assert!(
            !serde_json::to_string(&found)?.contains(server.to_str().ok_or("fixture path")?),
            "{argument}"
        );
    }
    assert!(!server.join("topic/.codevetra/data").exists());
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_admin_paths_reach_disk_and_return_in_the_client_namespace() -> TestResult {
    let (mirror, handler) = mapped_checkout().await?;
    let run = |name, args| mapped_tool(&handler, name, args);
    let result = run(
        "codevetra_admin",
        json!({
            "action":"llm-apply","preset":"local-llama-cpp","minimal":true,
            "dir":"/workspace/example/app/models"
        }),
    )
    .await?;
    let content = result
        .structured_content()
        .ok_or("missing applied configuration")?;
    let model = content["configured"]
        .as_array()
        .ok_or("missing tiers")?
        .iter()
        .find(|tier| {
            tier["model"]
                .as_str()
                .is_some_and(|model| model.contains("jina-embeddings-v2-base-code.Q4_K_M.gguf"))
        })
        .ok_or("missing local model")?;
    assert!(
        model["model"]
            .as_str()
            .is_some_and(|p| p.starts_with("/workspace/example/app/models/"))
    );
    let text: Value = serde_json::from_str(result.primary_text().ok_or("missing text")?)?;
    assert_eq!(text["configured"], content["configured"]);
    let server_models = mirror.path().canonicalize()?.join("app/models");
    assert!(
        std::fs::read_to_string(mirror.path().join("app/.codevetra/config.json"))?
            .contains(server_models.to_str().ok_or("fixture path")?)
    );
    let error = run(
        "codevetra_coverage",
        json!({"mode":"load","reportPath":"/workspace/example/app/missing.info"}),
    )
    .await
    .err()
    .ok_or("missing report was accepted")?;
    let error = error
        .downcast::<codevetra_mcp::ToolError>()
        .map_err(|_| "expected a tool error")?;
    assert_eq!(error.code(), codevetra_mcp::ToolErrorCode::NotFound);
    assert!(
        !error.wire_message().contains(
            mirror
                .path()
                .canonicalize()?
                .to_str()
                .ok_or("fixture path")?
        )
    );
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mapped_coverage_and_scip_use_the_selected_checkout() -> TestResult {
    let (mirror, handler) = mapped_checkout().await?;
    let project = mirror.path().join("app");
    std::fs::write(
        project.join(".codevetra/fixture.info"),
        "TN:\nSF:src/lib.rs\nDA:2,1\nend_of_record\n",
    )?;
    let coverage = mapped_tool(
        &handler,
        "codevetra_coverage",
        json!({"mode":"load","reportPath":"/workspace/example/app/.codevetra/fixture.info"}),
    )
    .await?;
    let report = &coverage.structured_content().ok_or("missing report")?["evidence"]["report"];
    assert_eq!(report["lineObservations"], 1);
    assert!(report["matchedSymbols"].as_u64().is_some_and(|n| n > 0));
    let started = mapped_tool(
        &handler,
        "codevetra_admin",
        json!({"action":"scip-export","out":"/workspace/example/app/export.scip"}),
    )
    .await?;
    let id = started.structured_content().ok_or("missing job")?["jobId"]
        .as_u64()
        .ok_or("missing job id")?;
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let reply = mapped_tool(
                &handler,
                "codevetra_admin",
                json!({"action":"status","jobId":id}),
            )
            .await?;
            let job = reply.structured_content().ok_or("missing job status")?;
            if job["status"] != "running" {
                assert_eq!(job["status"], "succeeded", "{job:?}");
                assert_eq!(job["report"]["output"], "export.scip");
                break Ok::<_, Box<dyn Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    assert!(std::fs::metadata(project.join("export.scip"))?.len() > 0);
    handler.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bounded_ranges_and_directory_roots_accept_client_paths() -> TestResult {
    let (_mirror, handler) = mapped_checkout().await?;
    for (format, key) in [("tree", "dir"), ("module", "dirPath")] {
        let project_root = mapped_tool(
            &handler,
            "codevetra_files",
            json!({"format": format, (key):"/workspace/example/app"}),
        )
        .await?;
        let omitted = mapped_tool(&handler, "codevetra_files", json!({"format":format})).await?;
        assert_eq!(
            project_root.structured_content(),
            omitted.structured_content()
        );
    }
    let ranges = mapped_tool(
        &handler,
        "codevetra_at_range",
        json!({"ranges":[
            {"file":"/workspace/example/app/src/lib.rs","startLine":2,"endLine":2},
            {"file":"src/other.rs","startLine":1,"endLine":1}
        ]}),
    )
    .await?;
    let evidence = &ranges.structured_content().ok_or("missing range results")?["evidence"];
    assert_eq!(evidence["rangeCount"], 2);
    for (index, file) in ["src/lib.rs", "src/other.rs"].into_iter().enumerate() {
        assert_eq!(evidence["ranges"][index]["file"], file);
        assert_eq!(evidence["ranges"][index]["indexed"], true);
    }
    handler.close().await?;
    Ok(())
}

#[tokio::test]
async fn active_and_retained_admin_jobs_are_visible_only_to_the_originating_project() -> TestResult
{
    use super::super::{
        AdminAction, AdminJobRequest, AdminJobStatus, AdminJobs, ProjectCancellation, ProjectError,
        ToolError,
    };
    let first = AdminJobs::new("first");
    let second = first.for_project("second");
    for (owner, other) in [(&first, &second), (&second, &first)] {
        let (release, wait) = tokio::sync::oneshot::channel();
        let cancellation = ProjectCancellation::new();
        let view = owner
            .start(AdminJobRequest {
                action: AdminAction::Index,
                cancellation,
                operation: async move {
                    wait.await.map_err(|_| ProjectError::RequestCancelled)?;
                    Ok::<_, ProjectError>(serde_json::json!({"completed":true}))
                },
            })
            .await?;
        assert!(other.status(Some(view.job_id)).await.is_err());
        assert!(other.cancel(Some(view.job_id)).await.is_err());
        assert_ne!(
            owner.status(Some(view.job_id)).await?.status,
            AdminJobStatus::Cancelling
        );
        release.send(()).map_err(|()| "job ended early")?;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while owner.status(Some(view.job_id)).await?.status == AdminJobStatus::Running {
                tokio::task::yield_now().await;
            }
            Ok::<_, ToolError>(())
        })
        .await??;
        assert!(other.status(Some(view.job_id)).await.is_err());
        assert!(other.cancel(Some(view.job_id)).await.is_err());
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_admits_lookups_and_reports_busy_only_for_a_scan_out_of_time() -> TestResult {
    use crate::rocks_cli::owner::{CachedOwner, OwnerProxy};
    let root = tempfile::tempdir()?;
    std::fs::write(root.path().join("lib.rs"), "pub fn example() {}\n")?;
    let deadline = Duration::from_secs(20);
    let control = StorageRequest::new(deadline)?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    let mut handler = RocksHandler::new(native, false)?;
    Arc::get_mut(&mut handler.handler.project_cache)
        .ok_or("cache already shared")?
        .memory = crate::owner_memory::Budget::default();
    let handler = Arc::new(handler);
    let context = || ToolCallContext::local(deadline);
    let listener = CachedOwner::start(
        root.path(),
        handler.project_socket(),
        handler.watcher_probe().await,
        &context(),
    )
    .await?;
    let proxy = OwnerProxy::new(root.path(), handler.tools(), false);
    let permit = handler
        .handler
        .project_cache
        .memory
        .read(&context())
        .await?;
    let find = |by: &str| -> serde_json::Result<ToolCall> {
        Ok(ToolCall {
            name: "codevetra_find".to_owned(),
            arguments: serde_json::from_value(json!({"by":by, "query":"example"}))?,
        })
    };
    let exact = proxy.call(find("name")?, context()).await;
    let status = proxy
        .call(
            ToolCall {
                name: "codevetra_status".to_owned(),
                arguments: Map::new(),
            },
            context(),
        )
        .await;
    let started = tokio::time::Instant::now();
    let busy = proxy
        .call(
            find("content")?,
            ToolCallContext::local(Duration::from_millis(500)),
        )
        .await;
    eprintln!(
        "queued scan round trip: {} us",
        started.elapsed().as_micros()
    );
    drop(permit);
    let after = proxy.call(find("content")?, context()).await;
    listener.close().await?;
    handler.close().await?;
    assert_eq!(
        exact?.structured_content().ok_or("lookup missing")?["evidence"]["rows"][0]["name"],
        "example"
    );
    let error = busy.err().ok_or("owner admitted a second heavy read")?;
    let diagnostic = error.diagnostic().ok_or("missing retry guidance")?;
    assert_eq!(error.code().as_str(), "unavailable");
    assert_eq!(diagnostic.code, "owner_busy");
    assert!(diagnostic.retryable && diagnostic.next_action.contains("1 second"));
    assert_eq!(
        status?.structured_content().ok_or("status missing")?["project"]["fresh"],
        true
    );
    assert_eq!(
        after?.structured_content().ok_or("scan missing")?["evidence"]["report"]["filesScanned"],
        1
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_suspension_is_visible_on_status_and_stale_search_replies() -> TestResult {
    let root = tempfile::tempdir()?;
    let file = root.path().join("engine.rs");
    std::fs::write(&file, "pub fn sample() {}")?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root.path(), &control).await?;
    native
        .index(codevetra_agent::RocksIndexOptions::default(), &control)
        .await?;
    std::fs::write(file, "pub fn edited() {}")?;
    let revision = native.status(&control).await?.live_source_revision;
    let handler = RocksHandler::new(native.clone(), false)?
        .with_synchronization(false)
        .await?;
    {
        let state = handler.handler.project_cache.state.lock().await;
        let watcher = state
            .runtimes
            .get(native.project_root_for_host_operations())
            .and_then(|entry| entry.auto_sync.as_ref())
            .ok_or("missing watcher")?;
        watcher.exhaust_capacity(&revision);
    }
    let status = health_result(&handler, "codevetra_status", json!({})).await?;
    let result = handler
        .call(
            ToolCall {
                name: "codevetra_find".to_owned(),
                arguments: serde_json::from_value(
                    json!({"by":"name","query":"sample","allowStale":true}),
                )?,
            },
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await?;
    let call = |name: &str| ToolCall {
        name: name.to_owned(),
        arguments: Map::new(),
    };
    let context = || ToolCallContext::local(Duration::from_secs(30));
    let guide = handler.call(call("codevetra_playbook"), context()).await?;
    let strict = handler.call(call("codevetra_imports"), context()).await;
    handler.close().await?;
    let search = result.structured_content().ok_or("no search result")?;
    assert_eq!(search["freshness"], "stale");
    let notice = &status["autoSyncSuspension"];
    assert_eq!(notice["reason"], "parse_generation_capacity_exceeded");
    assert!(notice["since"].is_u64());
    assert_eq!(notice["nextRetryAt"], status["autoSync"]["nextRetryAt"]);
    assert_eq!(search["autoSyncSuspension"], *notice);
    let text: Value = serde_json::from_str(result.primary_text().ok_or("missing search text")?)?;
    assert_eq!(text["autoSyncSuspension"], *notice);
    assert!(
        guide
            .additional_text()
            .any(|line| line.contains("auto-sync suspended"))
    );
    let error = strict.err().ok_or("strict audit accepted stale source")?;
    assert_eq!(error.code().as_str(), "not_ready");
    assert!(error.wire_message().contains("auto-sync suspended"));
    assert!(
        result
            .additional_text()
            .any(|line| line.contains("auto-sync suspended"))
    );
    Ok(())
}

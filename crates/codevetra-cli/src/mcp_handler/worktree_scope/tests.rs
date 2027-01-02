use super::*;
use crate::mcp_handler::{CodeVetraMcpHandler, ToolCallContext, mapped_paths};
use codevetra_agent::{IndexOptions, ProjectRuntime};
use codevetra_domain::GenerationId;
use std::{error::Error, time::Duration};

type TestResult = Result<(), Box<dyn Error>>;

struct Fixture {
    dir: tempfile::TempDir,
    handler: CodeVetraMcpHandler,
    scope: Scope,
    generation: Option<GenerationId>,
    context: ToolCallContext,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("engine.rs"), "pub fn entry() {}\n")?;
        let runtime = Arc::new(ProjectRuntime::open(dir.path().canonicalize()?).await?);
        runtime
            .index(IndexOptions::default().with_history_refresh(false))
            .await?;
        let handler = CodeVetraMcpHandler::new(runtime)?;
        let scope = Scope::parse(json!({"changedPaths":["engine.rs"]}))?;
        let generation = scope.opening_generation(&handler).await?;
        Ok(Self {
            dir,
            handler,
            scope,
            generation,
            context: ToolCallContext::local(Duration::from_secs(20)),
        })
    }

    async fn project(&self, fields: Value) -> Result<Value, ToolError> {
        let input = ToolResult::text("{}").with_structured_content(
            fields
                .as_object()
                .cloned()
                .ok_or_else(ToolError::internal)?,
        );
        let projected = self
            .scope
            .present(
                input,
                &self.handler,
                Some(mapped_paths::Output::Json),
                self.generation.as_ref(),
                &self.context,
            )
            .await?;
        serde_json::to_value(projected).map_err(|_| ToolError::internal())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_withholds_unrecognized_source_fields_and_nested_hunk_lines() -> TestResult {
    let f = Fixture::new().await?;
    let row = json!({"definition":{"path":"engine.rs","name":"entry","kind":"function"},
        "newEditorialField":"scope_canary","description":"scope_canary","summary":"scope_canary",
        "code":"scope_canary","hunks":[{"lines":[{"line":"scope_canary","number":7},"scope_canary"]}],
        "nested":{"newLabels":["scope_canary"],"metadata":{"anotherKey":"scope_canary"}},
        "sibling":{"path":"other.rs","description":"unchanged"}});
    let future = json!({"origin":{"coordinates":{"path":"engine.rs"}},"newDescription":"scope_canary","custom":{"commentary":"scope_canary"}});
    let result = f.project(json!({"rows":[row,future],"metadata":{"items":[{"path":"engine.rs","newLabel":"scope_canary"}]}})).await?;
    assert_eq!(result["structuredContent"]["rows"][1]["scope"], "changed");
    let row = &result["structuredContent"]["rows"][0];
    assert_eq!(row["scope"], "changed");
    assert_eq!(row["definition"]["name"], "entry");
    assert_eq!(row["definition"]["kind"], "function");
    assert_eq!(
        row["sibling"],
        json!({"path":"other.rs","description":"unchanged"})
    );
    assert_eq!(row["hunks"][0]["lines"][0]["number"], 7);
    assert!(!result.to_string().contains("scope_canary"), "{result}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_skips_non_symbol_endpoints_and_conflicts_on_republication() -> TestResult {
    let f = Fixture::new().await?;
    let edge = json!({"edges":[{"fromSymbolId":"00000000-0000-8000-8000-000000000001","path":"engine.rs"}]});
    let result = f.project(edge.clone()).await?;
    assert_eq!(result["structuredContent"]["edges"][0]["scope"], "changed");
    std::fs::write(f.dir.path().join("engine.rs"), "pub fn revised() {}\n")?;
    f.handler
        .runtime
        .index(IndexOptions::default().with_history_refresh(false))
        .await?;
    let Err(error) = f.project(edge).await else {
        return Err("republished generation was accepted".into());
    };
    assert_eq!(error.code(), ToolErrorCode::Conflict);
    assert!(error.wire_message().contains("Repeat the query"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_reports_partial_edge_marking_after_its_lookup_budget() -> TestResult {
    let f = Fixture::new().await?;
    let edges = (1..=2001)
        .map(|i| json!({"targetSymbolId":format!("00000000-0000-8000-8000-{i:012x}")}))
        .collect::<Vec<_>>();
    let result = f.project(json!({"edges":edges})).await?;
    assert_eq!(
        result["structuredContent"]["edges"]
            .as_array()
            .map(Vec::len),
        Some(2001)
    );
    assert_eq!(
        result["structuredContent"]["scope"]["edgeMarkingIncomplete"],
        true
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .is_some_and(|s| s.contains("Edge marking is incomplete"))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_leaves_error_and_text_only_tool_results_untouched() -> TestResult {
    let f = Fixture::new().await?;
    for result in [
        ToolResult::text("text only"),
        serde_json::from_value(
            json!({"isError":true,"content":[{"type":"text","text":"deadline expired"}],"_meta":{"code":"timeout"}}),
        )?,
        serde_json::from_value(
            json!({"isError":true,"content":[{"type":"text","text":"failure"}],"_meta":{"code":"tool_failed"},"structuredContent":{"detail":7}}),
        )?,
    ] {
        let before = serde_json::to_value(&result)?;
        let after = f
            .scope
            .present(result, &f.handler, None, None, &f.context)
            .await?;
        assert_eq!(serde_json::to_value(after)?, before);
    }
    Ok(())
}

#[test]
fn worktree_scope_pins_optional_mcp_schema_command_listing_and_cli_help() -> TestResult {
    let contract: Value = serde_json::from_str(include_str!(
        "../../../tests/rocks_owner/fixtures/v4015_scope_contract.json"
    ))?;
    let supported = contract["tools"]
        .as_array()
        .ok_or("missing tool list")?
        .iter()
        .filter_map(Value::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let definitions = crate::mcp_handler::tool_definitions()?;
    let mut cli = crate::generated_cli::command()?;
    cli.build();
    let mut advertised = std::collections::BTreeSet::new();
    for def in &definitions {
        let name = def
            .name()
            .strip_prefix("codevetra_")
            .ok_or("missing tool prefix")?;
        if let Some(schema) = def.input_schema().pointer("/properties/scope") {
            advertised.insert(name);
            assert_eq!(schema, &contract["input"], "{name}");
            assert!(
                def.input_schema()["required"]
                    .as_array()
                    .is_none_or(|a| !a.contains(&json!("scope")))
            );
        }
        if name == "find" {
            // The only addition to the 4.0.15 output is optional.
            let mut output = contract["output"].clone();
            output["properties"]["markingIncomplete"] = json!({
                "type": "boolean",
                "description": "True when a linked worktree has changed files that are not marked."
            });
            assert_eq!(
                serde_json::to_value(def)?["outputSchema"]["properties"]["scope"],
                output
            );
        }
    }
    assert_eq!(advertised, supported);
    for command in cli.get_subcommands() {
        let flags: Vec<_> = command
            .get_arguments()
            .filter_map(|a| {
                let long = a.get_long()?.strip_prefix("scope-")?;
                Some(json!([
                    format!("scope-{long}"),
                    a.get_value_names()?.first()?.as_str(),
                    a.get_help()?.to_string()
                ]))
            })
            .collect();
        let name = command.get_name().replace('-', "_");
        if supported.contains(name.as_str()) {
            assert_eq!(json!(flags), contract["help"], "{name}");
            let rendered = command.clone().render_long_help().to_string();
            for flag in flags {
                let [long, value, message] =
                    [0, 1, 2].map(|i| flag[i].as_str().unwrap_or_default());
                assert!(
                    rendered.contains(&format!("--{long} <{value}>")) && rendered.contains(message),
                    "{name} help omits --{long}"
                );
            }
        } else {
            assert!(flags.is_empty(), "{name} advertises worktree scope");
        }
    }
    for name in supported {
        assert!(
            cli.find_subcommand(name.replace('_', "-")).is_some(),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn review_does_not_advertise_head_as_its_fixed_default_base() -> TestResult {
    let definitions = crate::mcp_handler::tool_definitions()?;
    let review = definitions
        .iter()
        .find(|definition| definition.name() == crate::mcp_handler::REVIEW_TOOL)
        .ok_or("review is not advertised")?;
    let base = &review.input_schema()["properties"]["baseRef"];
    assert_eq!(base.get("default"), None);
    assert!(
        base["description"]
            .as_str()
            .is_some_and(|text| text.contains("linked worktree")),
        "{base}"
    );
    Ok(())
}

#[tokio::test]
async fn worktree_scope_propagates_operation_failures_with_the_original_code_and_message()
-> TestResult {
    for error in [
        safe_error(
            ToolErrorCode::Unavailable,
            "CodeVetra request was cancelled before execution",
        ),
        safe_error(ToolErrorCode::Timeout, "deadline expired"),
        safe_error(ToolErrorCode::Conflict, "repeat the query"),
        ToolError::internal(),
    ] {
        let scope = Scope::parse(json!({"changedPaths":["engine.rs"]}))?;
        assert_eq!(
            scope.run(std::future::ready(Err(error.clone()))).await,
            Err(error)
        );
    }
    Ok(())
}

#[test]
fn worktree_scope_matches_the_git_spelling_including_case_and_unicode() -> TestResult {
    let scope = Scope::parse(json!({"changedPaths":["src/Café.rs","Doc/Café/"]}))?;
    for path in ["src/Café.rs", "Doc/Café/guide.md"] {
        assert!(scope.paths.matches(path));
    }
    for path in [
        "src/café.rs",
        "src/Cafe\u{301}.rs",
        "doc/Café/guide.md",
        "Doc/Cafe\u{301}/guide.md",
    ] {
        assert!(!scope.paths.matches(path));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_scope_preserves_the_router_identity_of_a_changed_symbol() -> TestResult {
    let f = Fixture::new().await?;
    let digest = "32cf3c7a1b644011a45105716b95022d";
    let boundary = codevetra_domain::BoundarySite {
        channel: "http".into(),
        role: "source".into(),
        scope: digest.into(),
        operation: "get".into(),
        adapter: "fixture".into(),
        destination: "scope_canary".into(),
        resolution: "uncomputed".into(),
    };
    let result = f
        .project(
            json!({"rows":[{"symbol":{"path":"engine.rs","name":"entry","boundary":boundary}}]}),
        )
        .await?;
    let symbol = &result["structuredContent"]["rows"][0]["symbol"];
    assert_eq!(symbol["scope"], "changed");
    assert_eq!(symbol["boundary"]["scope"], digest);
    assert!(!result.to_string().contains("scope_canary"));
    let result = f
        .project(json!({"path":"engine.rs","scope":"file"}))
        .await?;
    assert_eq!(result["structuredContent"]["result"]["scope"], "changed");
    assert_eq!(
        result["structuredContent"]["result"]["indexedScope"],
        "file"
    );
    Ok(())
}

#[test]
fn a_joined_declaration_keeps_every_entry() {
    let declared = ["src/codec/", "src/lib.rs", "docs/a/b/", "README.md"];
    let mut paths = ChangedPaths::default();
    for path in declared {
        paths.insert(path.to_owned());
    }
    assert_eq!(
        paths.entries(),
        declared.into_iter().map(str::to_owned).collect()
    );
}

#[test]
fn entries_over_the_limit_fall_back_to_their_deepest_directories() {
    let deep = (0..MAX_ENTRIES).map(|index| format!("src/deep/file_{index}.rs"));
    let shallow = (0..10).map(|index| format!("docs/page_{index}.md"));
    let entries = deep.chain(shallow).collect::<BTreeSet<_>>();
    let (limited, fits) = within_entry_limit(entries.clone(), MAX_ENTRIES);
    assert!(fits);
    assert_eq!(limited.len(), 11);
    assert!(limited.contains("src/deep/") && limited.contains("docs/page_0.md"));
    let mut paths = ChangedPaths::default();
    for entry in limited {
        paths.insert(entry);
    }
    assert!(entries.iter().all(|path| paths.matches(path)));
}

#[test]
fn root_level_entries_over_the_limit_are_reported_as_incomplete() {
    let entries = (0..=MAX_ENTRIES)
        .map(|index| format!("file_{index}.rs"))
        .collect::<BTreeSet<_>>();
    let (limited, fits) = within_entry_limit(entries, MAX_ENTRIES);
    assert!(!fits);
    assert_eq!(limited.len(), MAX_ENTRIES);
}

#[test]
fn only_paths_from_the_caller_express_a_preference() -> TestResult {
    let scope = Scope::parse(json!({"changedPaths":["src/"]}))?;
    let path = codevetra_domain::NormalizedPath::parse("src/engine.rs")?;
    assert!(scope.declares(&path));
    let derived = Scope {
        declared: Arc::default(),
        ..scope
    };
    assert!(derived.paths.matches(path.as_str()) && !derived.declares(&path));
    Ok(())
}

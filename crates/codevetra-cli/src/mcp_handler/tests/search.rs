use super::*;
use std::fmt::Write as _;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

async fn indexed_handler(root: &Path) -> TestResult<CodeVetraMcpHandler> {
    let runtime = Arc::new(ProjectRuntime::open(root).await?);
    runtime
        .index(IndexOptions::default().with_history_refresh(false))
        .await?;
    Ok(CodeVetraMcpHandler::new(runtime)?)
}

async fn name_fixture(root: &Path) -> TestResult<CodeVetraMcpHandler> {
    std::fs::create_dir(root.join("src"))?;
    std::fs::write(root.join("src/types.rs"), "pub struct Config {}\n")?;
    std::fs::write(root.join("src/main.rs"), "pub fn config() {}\n")?;
    std::fs::write(
        root.join("src/gate.ts"),
        "export type Gate = { kind: 'go' };\nexport function gate() {}\n",
    )?;
    for file in 0..12 {
        std::fs::write(
            root.join(format!("src/part{file:02}.ts")),
            "export function shared() {}\n",
        )?;
    }
    indexed_handler(root).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_exact_case_precedes_changed_paths_in_single_and_batch_requests() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    for (name, changed, expected) in [
        ("Config", "src/main.rs", "src/types.rs"),
        ("config", "src/types.rs", "src/main.rs"),
    ] {
        let scope = json!({"changedPaths":[changed]});
        for arguments in [
            json!({"symbol":name, "scope":scope}),
            json!({"symbols":[name,"gate"], "scope":scope}),
        ] {
            let result = execute_live_tool(&handler, NODE_TOOL, arguments).await;
            let symbol = &result["structuredContent"]["evidence"]["results"][0]["symbol"];
            assert_eq!(symbol["qualified_name"], name, "{result}");
            assert_eq!(symbol["path"], expected);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_symbol_tools_return_the_same_bounded_candidates() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    let mut details = Vec::new();
    for (tool, args) in [
        (GRAPH_TOOL, json!({"start":"shared","direction":"callers"})),
        (BLAME_TOOL, json!({"symbol":"shared"})),
        (TESTS_FOR_TOOL, json!({"symbol":"shared"})),
        (NODE_TOOL, json!({"symbol":"shared"})),
    ] {
        let error = tool_failure(&handler, tool, args).await;
        assert_eq!(error.code(), ToolErrorCode::InvalidArguments);
        let message = error.wire_message();
        assert!(message.len() <= ToolError::MAXIMUM_SAFE_MESSAGE_BYTES);
        let start = message
            .find('{')
            .ok_or_else(|| format!("{tool} {message}"))?;
        let detail: Value = serde_json::from_str(&message[start..])?;
        assert_eq!(detail["truncated"], true);
        let rows = &detail["candidates"];
        assert_eq!(rows[0]["path"], "src/part00.ts");
        assert_eq!(rows[1]["path"], "src/part01.ts");
        assert_eq!(rows[0]["symbolKind"], "function");
        assert_eq!(rows[0]["qualifiedName"], "shared");
        assert_eq!(rows[0]["startLine"], 1);
        assert!(SymbolId::parse(rows[0]["symbolId"].as_str().ok_or("missing ID")?).is_ok());
        details.push(detail);
    }
    assert!(details.windows(2).all(|pair| pair[0] == pair[1]));
    Ok(())
}

async fn tool_failure(handler: &CodeVetraMcpHandler, tool: &str, arguments: Value) -> ToolError {
    CoreTools(handler)
        .execute(
            policy_call(tool, arguments),
            ToolCallContext::local(Duration::from_secs(30)),
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("expected {tool} to fail"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_prefers_unique_exact_case_and_filters_by_kind_before_selecting() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    for (arguments, kind) in [
        (json!({"symbol":"gate"}), "function"),
        (json!({"symbol":"Gate"}), "type_alias"),
        (json!({"symbol":"gate","kind":"type_alias"}), "type_alias"),
    ] {
        let result = execute_live_tool(&handler, NODE_TOOL, arguments).await;
        let symbol = &result["structuredContent"]["evidence"]["results"][0]["symbol"];
        assert_eq!(symbol["symbol_kind"], kind, "{result}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_resolves_scoped_match_beyond_displayed_candidates() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    let result = execute_live_tool(
        &handler,
        NODE_TOOL,
        json!({"symbol":"shared","scope":{"changedPaths":["src/part11.ts"]}}),
    )
    .await;
    let symbol = &result["structuredContent"]["evidence"]["results"][0]["symbol"];
    assert_eq!(symbol["path"], "src/part11.ts", "{result}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_batch_retains_partial_results_with_a_kind_filter() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    let result = execute_live_tool(
        &handler,
        NODE_TOOL,
        json!({"symbols":["GATE","shared","missing"],"kind":"function"}),
    )
    .await;
    let evidence = &result["structuredContent"]["evidence"];
    assert_eq!(evidence["results"][0]["symbol"]["qualified_name"], "gate");
    assert_eq!(evidence["unresolved"][0]["requested"], "missing");
    let ambiguous = &evidence["ambiguous"][0];
    assert_eq!(ambiguous["truncated"], true);
    assert_eq!(ambiguous["candidates"].as_array().map(Vec::len), Some(10));
    let invalid = tool_failure(
        &handler,
        NODE_TOOL,
        json!({"symbol":"gate","kind":"unknown"}),
    )
    .await;
    assert_eq!(invalid.code(), ToolErrorCode::InvalidArguments);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_ambiguous_labels_keep_two_complete_ids_within_the_wire_limit() -> TestResult {
    let root = tempfile::tempdir()?;
    let name = "é".repeat(210);
    for file in ["a.ts", "b.ts"] {
        std::fs::write(
            root.path().join(file),
            format!("export function {name}() {{}}\n"),
        )?;
    }
    let handler = indexed_handler(root.path()).await?;
    let error = tool_failure(&handler, NODE_TOOL, json!({"symbol":name})).await;
    assert!(error.wire_message().len() <= ToolError::MAXIMUM_SAFE_MESSAGE_BYTES);
    let start = error.wire_message().find('{').ok_or("missing candidates")?;
    let detail: Value = serde_json::from_str(&error.wire_message()[start..])?;
    assert_eq!(detail["truncated"], true);
    for row in [0, 1] {
        let id = detail["candidates"][row]["symbolId"]
            .as_str()
            .ok_or("missing ID")?;
        assert!(SymbolId::parse(id).is_ok());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_node_lists_bounded_ordered_candidates_and_usable_ids() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    for (query, truncated) in [("GATE", false), ("shared", true)] {
        let arguments = json!({"symbol":query});
        let error = tool_failure(&handler, NODE_TOOL, arguments.clone()).await;
        assert_eq!(error.code(), ToolErrorCode::InvalidArguments);
        assert!(error.wire_message().len() <= ToolError::MAXIMUM_SAFE_MESSAGE_BYTES);
        assert_eq!(tool_failure(&handler, NODE_TOOL, arguments).await, error);
        let start = error.wire_message().find('{').ok_or("missing candidates")?;
        let detail: Value = serde_json::from_str(&error.wire_message()[start..])?;
        let candidates = detail["candidates"].as_array().ok_or("missing rows")?;
        assert_eq!(detail["truncated"], truncated);
        assert!(candidates.len() >= 2);
        let first = &candidates[0];
        if truncated {
            assert_eq!(first["path"], "src/part00.ts");
            assert_eq!(candidates[1]["path"], "src/part01.ts");
        } else {
            assert_eq!(first["qualifiedName"], "Gate");
            assert_eq!(first["symbolKind"], "type_alias");
            assert_eq!(first["path"], "src/gate.ts");
            assert_eq!(first["startLine"], 1);
            assert_eq!(candidates[1]["qualifiedName"], "gate");
        }
        let by_id = execute_live_tool(
            &handler,
            NODE_TOOL,
            json!({"symbolId":first["symbolId"],"code":false}),
        )
        .await;
        assert_eq!(
            by_id["structuredContent"]["evidence"]["results"][0]["symbol"]["symbol_id"],
            first["symbolId"]
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lexical_limits_name_the_resource_without_echoing_the_query() -> TestResult {
    let root = tempfile::tempdir()?;
    let handler = name_fixture(root.path()).await?;
    let query = (0..33)
        .map(|i| format!("sentinel{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    for arguments in [
        json!({"by":"bm25","query":query}),
        json!({"by":"name","mode":"fuzzy","query":query}),
        json!({"by":"name","mode":"intent","query":query}),
        json!({"by":"auto","query":query}),
        json!({"by":"hybrid","query":query}),
    ] {
        let error = tool_failure(&handler, FIND_TOOL, arguments).await;
        assert!(
            error.wire_message().contains("lexical_query_terms"),
            "{error:?}"
        );
        assert!(error.wire_message().contains("narrow"));
        let encoded = serde_json::to_string(&error)?;
        assert!(!encoded.contains("sentinel"));
        assert!(!encoded.contains("src/"));
    }
    Ok(())
}

#[test]
fn native_limits_keep_their_resource_across_search_and_context() -> TestResult {
    for resource in [
        "read_bytes",
        "read_rows",
        "lexical_workspace_bytes",
        "worker_bytes",
    ] {
        let error = RetrievalError::Storage(StorageError::NativeCapacityExceeded { resource });
        let context = context_assembly_error(&error);
        assert!(context.wire_message().contains(resource));
        let direct = internal_error(error);
        assert_eq!(direct.code(), ToolErrorCode::Unavailable);
        assert_eq!(direct.diagnostic().ok_or("missing limit")?.cause, resource);
        assert!(direct.wire_message().contains(resource));
        let wire = serde_json::to_vec(&direct)?;
        assert_eq!(serde_json::from_slice::<ToolError>(&wire)?, direct);
        let semantic =
            RetrievalError::Semantic(SemanticStorageError::NativeCapacityExceeded { resource });
        assert_eq!(similar_error(&semantic), direct);
        assert_eq!(internal_error(semantic), direct);
    }
    Ok(())
}

#[test]
fn partial_reports_keep_native_limits_separate_from_unavailable_storage() -> TestResult {
    let error = StorageError::NativeCapacityExceeded {
        resource: "read_rows",
    };
    for report in [
        status_biomarker_stats_unavailable(&error),
        risk_storage_lens_failure("findings", 10, &error),
    ] {
        assert_eq!(report["state"], "unavailable");
        assert_eq!(report["resource"], "read_rows");
        assert!(
            report["retryGuidance"]
                .as_str()
                .is_some_and(|text| text.contains("narrow"))
        );
    }
    let phase = status_phase_error("inventory", Instant::now(), &error);
    assert!(phase.wire_message().contains("read_rows"));
    let section = digest_retrieval_section::<Value>(
        "entry_points",
        Err(RetrievalError::Storage(error)),
        Value::Null,
    )?;
    assert_eq!(section.status["resource"], "read_rows");
    assert!(!section.is_ready());
    assert_eq!(section.value, Value::Null);
    Ok(())
}

#[test]
fn search_budget_errors_distinguish_deadlines_and_redact_unknown_failures() {
    let deadline = internal_error(RetrievalError::Storage(StorageError::StatementTimeout {
        operation: "private-label",
    }));
    assert_eq!(deadline.code(), ToolErrorCode::Timeout);
    assert!(!deadline.wire_message().contains("private-label"));
    assert!(deadline.wire_message().contains("deadline"));
    let driver = internal_error(StorageError::DatabaseOperation {
        operation: "private-label",
    });
    assert_eq!(driver, ToolError::internal());
}

#[test]
fn graph_read_limits_suggest_smaller_requests_without_search_terms() -> TestResult {
    for resource in ["read_rows", "read_bytes"] {
        let error = internal_error(RetrievalError::Storage(
            StorageError::NativeCapacityExceeded { resource },
        ));
        let action = &error.diagnostic().ok_or("missing advice")?.next_action;
        assert!(action.contains("narrow"), "{action}");
        assert!(action.contains("depth"), "{action}");
        assert!(!action.contains("terms"), "{action}");
        assert!(!action.contains("name lookup"), "{action}");
        let lexical = budget_error::lexical_error(RetrievalError::Storage(
            StorageError::NativeCapacityExceeded { resource },
        ));
        assert!(lexical.wire_message().contains("fewer or rarer terms"));
    }
    Ok(())
}

#[test]
fn concurrent_finding_computation_is_retryable_without_doctor() -> TestResult {
    let resource = "finding_computation";
    let failure = StorageError::NativeCapacityExceeded { resource };
    let section = risk_storage_lens_failure("findings", 10, &failure);
    let error = internal_error(failure);
    let diagnostic = error.diagnostic().ok_or("missing diagnostic")?;
    assert!(diagnostic.retryable);
    assert_eq!(diagnostic.cause, resource);
    assert!(diagnostic.next_action.to_lowercase().contains("retry"));
    assert!(!error.wire_message().contains("doctor"));
    assert_eq!(section["retryGuidance"], diagnostic.next_action);
    let refresh =
        biomarker_refresh_storage_error(StorageError::NativeCapacityExceeded { resource });
    assert!(
        refresh
            .diagnostic()
            .ok_or("missing refresh diagnostic")?
            .retryable
    );
    assert!(refresh.wire_message().contains(resource));
    let context = context_failure_error(
        RetrievalFailureStage::Retrieval,
        RetrievalFailureCause::NativeCapacityExceeded { resource },
    );
    assert!(
        context
            .diagnostic()
            .ok_or("missing context diagnostic")?
            .retryable
    );
    assert!(!context.wire_message().contains("doctor"));
    Ok(())
}

fn read_limit() -> StorageError {
    StorageError::NativeCapacityExceeded {
        resource: "read_bytes",
    }
}

fn assert_read_limit(error: &ToolError) {
    assert_eq!(error.code(), ToolErrorCode::Unavailable, "{error:?}");
    assert!(error.wire_message().contains("read_bytes"));
    assert_eq!(
        error.diagnostic().map(|info| info.cause.as_str()),
        Some("read_bytes")
    );
}

#[test]
fn review_preserves_retrieval_read_limits() {
    assert_read_limit(&review_error(RetrievalError::Storage(read_limit()).into()));
}

#[test]
fn diff_review_preserves_read_limits_for_graph_and_coordinates() {
    assert_read_limit(&diff_review_error(
        RetrievalError::Storage(read_limit()).into(),
    ));
    assert_read_limit(&diff_review_error(read_limit().into()));
}

#[test]
fn rename_preserves_read_limits_and_generation_conflicts() {
    assert_read_limit(&rename_plan_error(read_limit().into(), false));
    assert_eq!(
        rename_plan_error(StorageError::CurrentGenerationChanged.into(), false),
        stale_index_error()
    );
}

#[test]
fn coverage_preserves_read_limits_and_redacts_driver_errors() {
    assert_read_limit(&coverage_error(read_limit().into()));
    let driver = StorageError::DatabaseOperation {
        operation: "private-label",
    };
    assert_eq!(coverage_error(driver.into()), ToolError::internal());
}

#[test]
fn import_audit_preserves_read_limits_through_layer_analysis() -> TestResult {
    let error = ImportAuditError::from(read_limit());
    assert_read_limit(&import_audit_error(error, false));
    let layer = LayerAnalysisError::from(error);
    assert_read_limit(&internal_error(layer));
    let partial = risk_layer_findings(RiskLayerFindingsInput {
        layers: Err(layer),
        top_n: 5,
        minimum_centrality: None,
        path_prefix: None,
    })?;
    assert_eq!(partial.status["resource"], "read_bytes");
    Ok(())
}

#[test]
fn dependency_audit_preserves_import_read_limits() {
    assert_read_limit(&dependency_audit_error(read_limit().into()));
}

#[test]
fn drift_preserves_read_limits_and_deadlines() {
    assert_read_limit(&file_drift_error(read_limit().into()));
    let timeout = StorageError::StatementTimeout {
        operation: "read_deadline",
    };
    assert_eq!(
        file_drift_error(timeout.into()).code(),
        ToolErrorCode::Timeout
    );
}

#[test]
fn test_evidence_preserves_read_limits() {
    assert_read_limit(&test_evidence_error(read_limit().into()));
}

#[test]
fn symbol_issue_history_preserves_native_read_limits() {
    let error = codevetra_db::IssueHistoryError::from(read_limit());
    assert_read_limit(&internal_error(error));
}

#[test]
fn project_snapshot_preserves_audit_read_limits() {
    let error = || ProjectError::RetrievalFailed {
        stage: RetrievalFailureStage::Retrieval,
        cause: RetrievalFailureCause::NativeCapacityExceeded {
            resource: "read_bytes",
        },
    };
    assert_read_limit(&review_error(error().into()));
    assert_read_limit(&diff_review_error(error().into()));
    assert_read_limit(&import_audit_error(error().into(), false));
    assert_read_limit(&rename_plan_error(error().into(), false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "publishes 1,500 Python files with 100 functions each"]
async fn fuzzy_and_common_word_search_exceeding_document_read_budget() -> TestResult {
    let files = 1_500_u32;
    let root = tempfile::tempdir()?;
    let src = root.path().join("src");
    std::fs::create_dir(&src)?;
    for file in 0..files {
        let mut body = String::new();
        for function in 0..100 {
            writeln!(
                &mut body,
                "def handler_{file}_{function}():\n    return {function}\n"
            )?;
        }
        std::fs::write(src.join(format!("module_{file}.py")), body)?;
    }
    let handler = indexed_handler(root.path()).await?;
    let current = handler
        .runtime
        .status()
        .await?
        .snapshot
        .and_then(|s| s.current)
        .ok_or("no index")?;
    let documents = current.counts.documents;
    assert!(documents >= i64::from(files) * 100);
    let database = handler.runtime.database();
    let generation = CurrentGenerationLookup::new(database.project_id(), &current.generation_id);
    let mut counts = Vec::new();
    for (text, fuzzy) in [("zzqqxx", true), ("handler_1_1", true), ("handler", false)] {
        let query = codevetra_db::SearchQuery::new(generation, text, 100);
        let start = Instant::now();
        let hits = if fuzzy {
            database.search_current_names_fuzzy(query, 2).await
        } else {
            database.search_current_code(query).await
        };
        eprintln!(
            "{documents} documents, {text} in {:?}, rows {:?}",
            start.elapsed(),
            hits.as_ref().map(Vec::len)
        );
        counts.push(hits.map(|rows| rows.len()));
    }
    assert_eq!(counts, [Ok(0), Ok(100), Ok(100)]);
    Ok(())
}

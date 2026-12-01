//! Detector results follow source and auxiliary revisions without stale caches.

use super::*;
use codevetra_db::{
    NativeDatabase, ReferenceInput, ReferenceSpanPrecision, SearchDocumentInput,
    StructuralFindingQuery, StructuralFindingRefresh, StructuralFindingSeverity,
    rocks::{AsyncProjectStore, StorageRuntime, WorkerPolicy},
};
use codevetra_domain::{DocumentId, DocumentKind};
use serde_json::json;

struct Fixture {
    _root: tempfile::TempDir,
    runtime: StorageRuntime,
    store: AsyncProjectStore,
    database: NativeDatabase,
}
impl Fixture {
    async fn new(mut facts: GenerationFacts) -> TestResult<Self> {
        for document in &mut facts.documents {
            if let Some(health) = document
                .metadata
                .get_mut("health")
                .and_then(serde_json::Value::as_object_mut)
            {
                health.insert("analyzed_language".into(), json!(document.language));
            }
        }
        Self::from_canonical(canonical(facts)?).await
    }

    async fn from_canonical(facts: CanonicalGenerationFacts) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let runtime = StorageRuntime::new(WorkerPolicy::default())?;
        let store = AsyncProjectStore::open(
            &runtime,
            codevetra_db::rocks::ProjectOpening::new(
                root.path().to_owned(),
                digest(1),
                StorePolicy::default(),
            ),
            &request()?,
        )
        .await?;
        {
            let request_bound_input = input(1, facts)?;
            store
                .with_request(&request()?)
                .publish_graph(request_bound_input)
                .await
        }?;
        let database = NativeDatabase::new(store.clone(), &digest(1));
        Ok(Self {
            _root: root,
            runtime,
            store,
            database,
        })
    }
}
fn searchable(nodes: u8) -> GenerationFacts {
    let mut facts = raw_facts(u64::from(nodes), Vec::new());
    facts.files[0].byte_size = 1000;
    for (index, symbol) in facts.symbols.iter_mut().enumerate() {
        symbol.end_line = 20;
        symbol.end_byte = 1000;
        symbol.structural_digest = digest(u8::try_from(index + 1).unwrap_or(0));
    }
    facts.documents = (1..=nodes)
        .map(|id| SearchDocumentInput {
            document_id: DocumentId::from_uuid_v8([id; 16]),
            file_id: Some(facts.files[0].file_id.clone()),
            symbol_id: Some(symbol(u64::from(id))),
            path: "src/lib.rs".into(),
            language: "rust".into(),
            kind: DocumentKind::Symbol,
            qualified_name: format!("function_{id}"),
            code: format!("fn function_{id}() {{}}"),
            natural_text: String::new(),
            metadata: json!({}),
        })
        .collect();
    facts
}
fn detector_facts() -> GenerationFacts {
    let mut facts = searchable(4);
    facts.symbols[0].end_line = 250;
    facts.symbols[1].structural_digest = digest(2);
    facts.symbols[2].structural_digest = digest(2);
    facts.documents[0].metadata = json!({"health":{"code_lines":200,"cyclomatic":25,"max_nesting":7,"max_conditional_operands":8,"parameter_count":7}});
    facts.documents[3].kind = DocumentKind::Test;
    facts.documents[3].metadata =
        json!({"health":{"code_lines":900,"cyclomatic":90,"empty_catches":90}});
    facts
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_metric_inventory_refreshes_without_retaining_every_document() -> TestResult {
    let health = json!({
        "code_lines": 0, "parameter_count": 0, "cyclomatic": 0, "max_nesting": 0,
        "max_conditional_operands": 0, "magic_numbers": 0, "hardcoded_urls": 0,
        "hardcoded_url_requests": 0, "hardcoded_url_configuration": 0,
        "hardcoded_url_presentation_abstentions": 0, "secrets_score": 0,
        "stale_doc_numbers": 0, "accidental_quadratic": 0, "empty_catches": 0,
        "sync_io_in_async": 0, "sequential_await_loops": 0,
        "serial_await_dependency_loops": 0, "serial_await_control_flow_loops": 0,
        "serial_await_intent_loops": 0, "facade_factory_delegates": 0,
        "ts_any_casts": 0, "ts_suppressions": 0, "debug_logs": 0,
        "incomplete_markers": 0, "dynamic_eval": 0, "insecure_hash": 0,
        "insecure_random": 0, "http_without_timeout": 0,
        "sql_string_concatenation": 0, "unsafe_json_parse": 0,
        "unvalidated_env": 0, "empty_body": 0, "literal_bytes": 0
    });
    assert_inventory_refresh(20_000, health, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_symbol_and_reference_inventory_refreshes_within_existing_workspace_bounds()
-> TestResult {
    assert_inventory_refresh(100_000, json!({"code_lines": 0, "cyclomatic": 0}), false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_distinct_clone_inventory_keeps_the_existing_workspace_bound() -> TestResult {
    assert_inventory_refresh(60_000, json!({"code_lines": 0, "cyclomatic": 0}), true).await
}

static INVENTORY_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn assert_inventory_refresh(
    symbol_count: u64,
    health: serde_json::Value,
    all_functions: bool,
) -> TestResult {
    // These regressions exercise detector bounds, not concurrent fixture building.
    let _fixture_admission = INVENTORY_FIXTURE.lock().await;
    let mut facts = raw_facts(symbol_count, Vec::new());
    for (index, symbol) in facts.symbols.iter_mut().enumerate() {
        if index > 0 && !all_functions {
            symbol.symbol_kind = "parameter".into();
        }
        if all_functions {
            symbol.end_line = 6;
            symbol.structural_digest =
                ContentDigest::from_bytes(*blake3::hash(&index.to_be_bytes()).as_bytes());
        }
        let mut metadata = json!({"health": health});
        if index == 0 {
            symbol.end_line = 250;
            metadata["health"]["code_lines"] = json!(200);
        }
        facts.documents.push(SearchDocumentInput {
            document_id: DocumentId::parse(symbol.symbol_id.as_str())?,
            file_id: Some(symbol.file_id.clone()),
            symbol_id: Some(symbol.symbol_id.clone()),
            path: "src/lib.rs".into(),
            language: "rust".into(),
            kind: DocumentKind::Symbol,
            qualified_name: symbol.qualified_name.clone(),
            code: "x".into(),
            natural_text: String::new(),
            metadata,
        });
    }
    if symbol_count == 100_000 {
        facts.references = facts
            .symbols
            .iter()
            .map(|symbol| ReferenceInput {
                file_id: symbol.file_id.clone(),
                owner_symbol_id: Some(symbol.symbol_id.clone()),
                target_symbol_id: None,
                reference_name: "missing".into(),
                reference_kind: "calls".into(),
                start_byte: 0,
                end_byte: 1,
                confidence: 0.0,
                resolution_provenance: "unresolved".into(),
                site_count: 7,
                span_precision: ReferenceSpanPrecision::Exact,
            })
            .collect();
    }
    // Admit the larger input fixture independently of the unchanged detector workspace bound.
    for document in &mut facts.documents {
        document.metadata["health"]["analyzed_language"] = json!("rust");
    }
    let canonical = validate_generation_facts(
        facts,
        GenerationValidationLimits::new(256 * 1_048_576, 1024 * 1_048_576)?,
        || false,
    )?
    .0;
    let fixture = Fixture::from_canonical(canonical).await?;
    let database = &fixture.database;
    let project = database.project_id();
    assert_eq!(
        database
            .refresh_current_structural_findings(project, Duration::from_secs(90))
            .await?,
        StructuralFindingRefresh::Recomputed
    );
    let stats = database.current_structural_finding_stats(project).await?;
    assert_eq!(
        stats.analyzed_symbols(),
        if all_functions { symbol_count } else { 1 }
    );
    assert_eq!(stats.total_findings(), 1);
    let findings = database.current_structural_findings(project, 10).await?;
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].symbol_id(), symbol(1).as_str());
    assert_eq!(findings[0].finding(), "large_method");
    assert_eq!(
        serde_json::to_value(&findings[0])?["unresolvedReferences"],
        if symbol_count == 100_000 { 7 } else { 0 }
    );
    assert_ne!(stats.detector_coverage(), []);
    assert!(
        stats
            .detector_coverage()
            .iter()
            .all(|row| row.considered_symbols == symbol_count)
    );
    assert_eq!(
        database
            .refresh_current_structural_findings(project, Duration::from_secs(90))
            .await?,
        StructuralFindingRefresh::Current
    );
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flat_mapping_coverage_is_excluded_and_missing_evidence_stays_actionable() -> TestResult {
    let mut facts = searchable(3);
    for document in &mut facts.documents {
        document.metadata = json!({"health": {
            "code_lines": 200, "cyclomatic": 50, "magic_numbers": 8
        }});
    }
    facts.documents[0].metadata["health"]["flat_value_mapping"] = json!(true);
    facts.documents[1].metadata["health"]["flat_value_mapping"] = json!(false);
    let fixture = Fixture::new(facts).await?;
    let stats = fixture
        .database
        .current_structural_finding_stats_bounded(
            fixture.database.project_id(),
            Duration::from_secs(30),
        )
        .await?;
    for detector in ["complex_method", "brain_method"] {
        let row = stats
            .detector_coverage()
            .iter()
            .find(|row| row.detector == detector)
            .ok_or("missing mapping detector coverage")?;
        assert_eq!(row.considered_symbols, 3);
        assert_eq!(row.excluded_symbols, 1);
        assert_eq!(row.evaluated_symbols, 2);
        assert_eq!(row.finding_count, 2);
    }
    for detector in ["large_method", "magic_number"] {
        let row = stats
            .detector_coverage()
            .iter()
            .find(|row| row.detector == detector)
            .ok_or("missing retained detector coverage")?;
        assert_eq!(row.excluded_symbols, 0);
        assert_eq!(row.finding_count, 3);
    }
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_findings_exclude_test_documents_and_invalidate_on_publication() -> TestResult {
    let fixture = Fixture::new(detector_facts()).await?;
    let database = &fixture.database;
    let project = database.project_id();
    assert!(
        database
            .cached_current_structural_finding_stats(project)
            .await?
            .is_none()
    );
    let stats = database
        .current_structural_finding_stats_bounded(project, Duration::from_secs(30))
        .await?;
    assert_eq!(stats.analyzed_symbols(), 3);
    assert_eq!(stats.total_findings(), 7);
    assert_eq!(stats.error_findings(), 6);
    assert!(
        database
            .cached_current_structural_finding_stats(project)
            .await?
            .is_none()
    );
    assert_eq!(
        database
            .refresh_current_structural_findings(project, Duration::from_secs(30))
            .await?,
        StructuralFindingRefresh::Recomputed
    );
    assert_eq!(
        database
            .refresh_current_structural_findings(project, Duration::from_secs(30))
            .await?,
        StructuralFindingRefresh::Current
    );
    let query =
        StructuralFindingQuery::new(2)?.with_minimum_severity(StructuralFindingSeverity::Info);
    let (complete, page) = database
        .cached_structural_finding_page(project, &query)
        .await?
        .ok_or("missing complete relation")?;
    assert_eq!(complete.total_findings(), 7);
    assert_eq!(page.len(), 2);
    assert_eq!(
        database
            .query_current_structural_findings(project, &query)
            .await?
            .len(),
        2
    );
    assert_eq!(
        database
            .count_current_structural_findings(project, &query)
            .await?,
        7
    );
    let clones = database
        .query_current_structural_findings(project, &query.with_finding(Some("duplicate_code"))?)
        .await?;
    assert_eq!(clones.len(), 1);
    assert_eq!(clones[0].symbol_id(), symbol(2).as_str());
    let detail = serde_json::to_value(&clones[0])?;
    assert_eq!(detail["detail"]["classSize"], 2);
    assert_eq!(
        detail["detail"]["members"][0]["symbolId"],
        symbol(3).as_str()
    );
    let mut changed = detector_facts();
    changed.symbols[0].end_line = 2;
    changed.symbols[0].structural_digest = digest(9);
    changed.documents[0].metadata = json!({});
    changed.documents[0].code = "fn edited() {}".into();
    {
        let request_bound_input = input(2, canonical(changed)?)?;
        fixture
            .store
            .with_request(&request()?)
            .publish_graph(request_bound_input)
            .await
    }?;
    assert!(
        database
            .cached_current_structural_finding_stats(project)
            .await?
            .is_none()
    );
    assert_eq!(database.current_structural_findings(project, 10).await?, []);
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    assert_eq!(
        database
            .current_structural_finding_stats(project)
            .await?
            .total_findings(),
        1
    );
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detector_group_keeps_computation_provenance_across_refresh_and_publication() -> TestResult
{
    use codevetra_db::StructuralFindingGroupQuery;
    let fixture = Fixture::new(detector_facts()).await?;
    let database = &fixture.database;
    let project = database.project_id();
    let query = StructuralFindingGroupQuery::new(vec!["duplicate_code".into()], 1)?
        .with_minimum_severity(StructuralFindingSeverity::Info);
    let pending = database
        .query_current_structural_findings_per_detector(project, &query)
        .await?;
    assert!(pending.computation().is_none());
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    // A refresh between the group read and a later stats read cannot relabel
    // the retained uncomputed group as a ready zero-result audit.
    assert!(
        database
            .current_structural_finding_stats(project)
            .await?
            .total_findings()
            > 0
    );
    assert!(pending.computation().is_none());
    let ready = database
        .query_current_structural_findings_per_detector(project, &query)
        .await?;
    let computation = ready
        .computation()
        .cloned()
        .ok_or("missing complete computation")?;
    assert_eq!(computation.generation_id(), &generation(1));
    assert!(computation.stats().total_findings() > 0);
    assert_ne!(ready.clone().into_findings(), []);
    {
        let request_bound_input = input(2, canonical(searchable(1))?)?;
        fixture
            .store
            .with_request(&request()?)
            .publish_graph(request_bound_input)
            .await
    }?;
    let invalidated = database
        .query_current_structural_findings_per_detector(project, &query)
        .await?;
    assert!(invalidated.computation().is_none());
    assert_eq!(ready.computation(), Some(&computation));
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    let empty = database
        .query_current_structural_findings_per_detector(project, &query)
        .await?;
    let new_computation = empty.computation().ok_or("missing completed empty query")?;
    assert_eq!(new_computation.generation_id(), &generation(2));
    assert_ne!(
        new_computation.input_fingerprint(),
        computation.input_fingerprint()
    );
    assert_eq!(empty.counts().get("duplicate_code"), Some(&0));
    assert_eq!(empty.into_findings(), []);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn detector_group_path_filter_applies_before_counts_and_limits() -> TestResult {
    use codevetra_db::StructuralFindingGroupQuery;
    let fixture = Fixture::new(detector_facts()).await?;
    let database = &fixture.database;
    database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
        .await?;
    let query = StructuralFindingGroupQuery::new(vec!["duplicate_code".into()], 1)?
        .with_minimum_severity(StructuralFindingSeverity::Info);
    let all = database
        .query_current_structural_findings_per_detector(database.project_id(), &query)
        .await?;
    assert_ne!(all.clone().into_findings(), []);
    let included = database
        .query_current_structural_findings_per_detector(
            database.project_id(),
            &query.clone().with_path_prefix(Some("src/"))?,
        )
        .await?;
    assert_eq!(all, included);
    for prefix in ["src-other", "src/li", "other"] {
        let excluded = database
            .query_current_structural_findings_per_detector(
                database.project_id(),
                &query.clone().with_path_prefix(Some(prefix))?,
            )
            .await?;
        assert_eq!(excluded.counts().get("duplicate_code"), Some(&0));
        assert_eq!(excluded.into_findings(), []);
    }
    assert!(query.with_path_prefix(Some("../src")).is_err());
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_limited_test_impact_retains_admitted_tests() -> TestResult {
    use codevetra_db::FileTestImpactQuery;
    use codevetra_domain::NormalizedPath;
    let mut facts = searchable(4);
    for id in 2_u8..=4 {
        let mut file = facts.files[0].clone();
        file.file_id = FileId::from_uuid_v8([id; 16]);
        file.normalized_path = format!("tests/test_{id}.rs");
        let ordinal = usize::from(id - 1);
        facts.symbols[ordinal].file_id = file.file_id.clone();
        facts.documents[ordinal].file_id = Some(file.file_id.clone());
        facts.documents[ordinal]
            .path
            .clone_from(&file.normalized_path);
        facts.documents[ordinal].kind = DocumentKind::Test;
        facts.files.push(file);
        facts.edges.push(edge(u64::from(id), 1, "native"));
    }
    let fixture = Fixture::new(facts).await?;
    let paths = [NormalizedPath::parse("src/lib.rs")?];
    let partial = fixture
        .database
        .current_file_test_impact(FileTestImpactQuery {
            project_id: fixture.database.project_id(),
            paths: &paths,
            max_depth: 2,
            max_nodes: 2,
            limit: 10,
            test_path_regex: None,
        })
        .await?
        .ok_or("missing generation")?;
    assert!(partial.nodes_truncated());
    assert_eq!(partial.affected_test_file_count(), 1);
    assert_eq!(partial.tests().len(), 1);
    assert_eq!(partial.tests()[0].path(), "tests/test_2.rs");
    let wire = serde_json::to_value(&partial)?;
    assert!(!partial.counts_complete());
    assert_eq!(wire["testsTruncated"], true);
    let complete = fixture
        .database
        .current_file_test_impact(FileTestImpactQuery {
            project_id: fixture.database.project_id(),
            paths: &paths,
            max_depth: 2,
            max_nodes: 8,
            limit: 10,
            test_path_regex: None,
        })
        .await?
        .ok_or("missing generation")?;
    assert!(!complete.nodes_truncated());
    assert!(complete.counts_complete());
    assert_eq!(complete.affected_test_file_count(), 3);
    assert_eq!(complete.tests().len(), 3);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_clone_cache_follows_vector_epochs_and_canonicalizes_components() -> TestResult {
    use codevetra_db::{
        EmbeddingBatchUpsertInput, EmbeddingBatchUpsertRequest, EmbeddingUpsertRow,
        PendingEmbeddingPageInput, PendingEmbeddingPageRequest, SimilarityMaterializationPolicy,
    };
    let fixture = Fixture::new(searchable(2)).await?;
    let database = &fixture.database;
    let project = database.project_id();
    let (model, _, source) = super::features::initialize_vectors(database).await?;
    let policy = SimilarityMaterializationPolicy::new(2, 0.0, Duration::from_secs(30))?;
    let built = database
        .rebuild_current_similarity_edges(project, policy)
        .await?;
    assert_eq!(
        (
            built.models,
            built.source_symbols,
            built.model_symbol_pairs,
            built.edges_written
        ),
        (1, 2, 2, 2)
    );
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    assert_eq!(
        database
            .current_structural_finding_stats(project)
            .await?
            .total_findings(),
        0
    );
    // Replace complete vectors with parallel directions; source digests remain exact.
    // pending is empty for already embedded documents, so use the saved model source digests.
    let pending = PendingEmbeddingPageRequest::new(PendingEmbeddingPageInput {
        project_id: project.clone(),
        model: model.clone(),
        maximum_documents: 2,
        maximum_source_bytes: 1_048_576,
        statement_timeout: Duration::from_secs(30),
    })?;
    assert_eq!(
        database
            .pending_current_embedding_documents(pending)
            .await?
            .documents(),
        []
    );
    database
        .upsert_current_document_embeddings(EmbeddingBatchUpsertRequest::new(
            EmbeddingBatchUpsertInput {
                project_id: project.clone(),
                generation_id: generation(1),
                model,
                rows: vec![EmbeddingUpsertRow::new(
                    DocumentId::from_uuid_v8([2; 16]),
                    source,
                    vec![1.0, 0.0],
                )?],
                statement_timeout: Duration::from_secs(30),
            },
        )?)
        .await?;
    assert!(
        database
            .cached_current_structural_finding_stats(project)
            .await?
            .is_none()
    );
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    assert_eq!(
        database
            .current_structural_finding_stats(project)
            .await?
            .total_findings(),
        0
    );
    database
        .rebuild_current_similarity_edges(project, policy)
        .await?;
    assert!(
        database
            .cached_current_structural_finding_stats(project)
            .await?
            .is_none()
    );
    database
        .refresh_current_structural_findings(project, Duration::from_secs(30))
        .await?;
    let clones = database.current_structural_findings(project, 10).await?;
    assert_eq!(clones.len(), 1);
    assert_eq!(clones[0].symbol_id(), symbol(1).as_str());
    let detail = serde_json::to_value(&clones[0])?;
    assert_eq!(detail["detail"]["cloneType"], "semantic");
    assert_eq!(detail["detail"]["classSize"], 2);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_script_metrics_keep_host_locations_and_dialect_coverage() -> TestResult {
    for host in ["svelte", "vue", "astro"] {
        for dialect in ["javascript", "typescript", "tsx"] {
            let mut facts = searchable(1);
            let path = format!("src/Component.{host}");
            facts.files[0].normalized_path = path.clone();
            facts.files[0].language = host.into();
            facts.symbols[0].end_line = 250;
            facts.documents[0].path = path.clone();
            facts.documents[0].language = host.into();
            facts.documents[0].metadata = json!({"health": {
                "analyzed_language": dialect, "code_lines": 200, "ts_any_casts": 3
            }});
            let fixture = Fixture::from_canonical(canonical(facts)?).await?;
            let database = &fixture.database;
            database
                .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
                .await?;
            let findings = database
                .current_structural_findings(database.project_id(), 10)
                .await?;
            assert!(findings.iter().any(|row| row.finding() == "large_method"));
            assert_eq!(
                findings.iter().any(|row| row.finding() == "ts_any_cast"),
                dialect != "javascript"
            );
            assert!(findings.iter().all(|row| row.path() == path));
            let stats = database
                .current_structural_finding_stats(database.project_id())
                .await?;
            assert_eq!(stats.analyzed_symbols(), 1);
            let coverage = stats
                .detector_coverage()
                .iter()
                .find(|row| row.detector == "ts_any_cast")
                .ok_or("missing TypeScript coverage")?;
            assert_eq!(coverage.language, host);
            assert_eq!(
                coverage.evaluated_symbols,
                u64::from(dialect != "javascript")
            );
            assert_eq!(
                coverage.unsupported_symbols,
                u64::from(dialect == "javascript")
            );
            fixture.runtime.shutdown(&request()?).await?;
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_metric_language_mismatch_never_publishes_findings() -> TestResult {
    for (host, dialect) in [
        ("rust", "typescript"),
        ("svelte", "rust"),
        ("html", "typescript"),
    ] {
        let mut facts = searchable(1);
        facts.files[0].language = host.into();
        facts.documents[0].language = host.into();
        facts.documents[0].metadata =
            json!({"health": {"analyzed_language": dialect, "code_lines": 200}});
        let fixture = Fixture::from_canonical(canonical(facts)?).await?;
        let database = &fixture.database;
        assert!(matches!(
            database
                .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
                .await,
            Err(codevetra_db::StorageError::CorruptStoredValue { .. })
        ));
        assert!(
            database
                .cached_current_structural_finding_stats(database.project_id())
                .await?
                .is_none()
        );
        fixture.runtime.shutdown(&request()?).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiple_symbol_documents_preserve_test_and_last_production_precedence() -> TestResult {
    for has_test in [false, true] {
        let mut facts = searchable(1);
        facts.symbols[0].end_line = 250;
        let original = facts.documents[0].clone();
        facts.documents.clear();
        for id in 1..=3 {
            let mut document = original.clone();
            document.document_id = DocumentId::from_uuid_v8([id; 16]);
            if id == 2 && has_test {
                document.kind = DocumentKind::Test;
            }
            document.metadata = json!({"health": {"analyzed_language": "rust", "code_lines": if id == 3 { 200 } else { 10 }}});
            facts.documents.push(document);
        }
        let fixture = Fixture::from_canonical(canonical(facts)?).await?;
        let database = &fixture.database;
        database
            .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
            .await?;
        let stats = database
            .current_structural_finding_stats(database.project_id())
            .await?;
        assert_eq!(stats.analyzed_symbols(), u64::from(!has_test));
        assert_eq!(stats.total_findings(), u64::from(!has_test));
        fixture.runtime.shutdown(&request()?).await?;
    }
    Ok(())
}

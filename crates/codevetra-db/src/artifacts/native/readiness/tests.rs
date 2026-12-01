use super::*;
use crate::{
    FileInput, GenerationFacts, GenerationValidationLimits, SearchDocumentInput, SymbolInput,
    SymbolRoleSaveInput, SymbolSummarySaveInput,
    rocks::{
        AsyncProjectStore, GraphBase, GraphPolicy, GraphRevision, StorageRequest, StorageRuntime,
        StorePolicy, WorkerPolicy,
    },
    validate_generation_facts,
};
use codevetra_domain::{
    DocumentId, DocumentKind, FileId, FileParseStatus, SymbolExecutionFlags, SymbolExportFlags,
};
use std::time::Duration;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn digest(value: u8) -> ContentDigest {
    ContentDigest::from_bytes([value; 32])
}
fn symbol(value: u64) -> SymbolId {
    let mut bytes = [0; 16];
    bytes[8..].copy_from_slice(&value.to_be_bytes());
    SymbolId::from_uuid_v8(bytes)
}
fn request() -> TestResult<StorageRequest> {
    Ok(StorageRequest::new(Duration::from_secs(30))?)
}

fn facts() -> GenerationFacts {
    let file = FileInput {
        file_id: FileId::from_uuid_v8([1; 16]),
        normalized_path: "src/lib.rs".into(),
        language: "rust".into(),
        content_hash: digest(2),
        byte_size: 1,
        parse_status: FileParseStatus::Parsed,
    };
    let symbols: Vec<_> = (1..=257)
        .map(|id| SymbolInput {
            symbol_id: symbol(id),
            file_id: file.file_id.clone(),
            symbol_kind: "function".into(),
            qualified_name: format!("function_{id}"),
            signature: "fn function()".into(),
            start_byte: 0,
            end_byte: 1,
            start_line: 1,
            end_line: 5,
            structural_digest: digest(2),
            visibility: None,
            export: SymbolExportFlags::default(),
            execution: SymbolExecutionFlags::default(),
            implementation: codevetra_domain::SymbolImplementationFlags::default(),
            betweenness_ppb: None,
            pagerank_ppb: None,
        })
        .collect();
    let documents = symbols
        .iter()
        .zip(1_u64..)
        .map(|(symbol, index)| SearchDocumentInput {
            document_id: {
                let mut bytes = [0; 16];
                bytes[8..].copy_from_slice(&index.to_be_bytes());
                DocumentId::from_uuid_v8(bytes)
            },
            file_id: Some(file.file_id.clone()),
            symbol_id: Some(symbol.symbol_id.clone()),
            path: file.normalized_path.clone(),
            language: "rust".into(),
            kind: DocumentKind::Symbol,
            qualified_name: symbol.qualified_name.clone(),
            code: "fn function() {}".into(),
            natural_text: if index == 257 {
                "Documented behavior that requires no generated summary.".into()
            } else {
                String::new()
            },
            metadata: serde_json::json!({}),
        })
        .collect();
    GenerationFacts {
        files: vec![file],
        symbols,
        documents,
        ..GenerationFacts::default()
    }
}

async fn publish(store: &AsyncProjectStore, number: u8, mut facts: GenerationFacts) -> TestResult {
    if number == 2 {
        facts.symbols[0].structural_digest = digest(3);
    }
    let (facts, _) = validate_generation_facts(
        facts,
        GenerationValidationLimits::new(16 * 1_048_576, 64 * 1_048_576)?,
        || false,
    )?;
    {
        let request_bound_input = crate::rocks::GraphPreparation::new(
            GraphRevision {
                generation_id: GenerationId::from_uuid_v8([number; 16]),
                source_revision: digest(9),
                base: if number == 1 {
                    GraphBase::Empty
                } else {
                    GraphBase::Current(GenerationId::from_uuid_v8([1; 16]))
                },
            },
            GraphPolicy::default(),
            &request()?,
        )
        .resident(facts)?;
        store
            .with_request(&request()?)
            .publish_graph(request_bound_input)
            .await
    }?;
    Ok(())
}

async fn populate(db: &NativeDatabase) -> TestResult {
    for id in 1..=257 {
        if id <= 200 {
            db.save_symbol_role(
                SymbolRoleSaveInput::new(
                    db.project_id(),
                    &symbol(id),
                    if id % 2 == 0 {
                        "test_helper"
                    } else {
                        "business_logic"
                    },
                )
                .with_metadata(serde_json::json!({"model":"fixture-judge"})),
            )
            .await?;
        }
        if id <= 129 {
            db.save_symbol_summary(
                SymbolSummarySaveInput::new(db.project_id(), &symbol(id), &digest(2))
                    .with_summary("Exact stored behavior.")
                    .with_model("fixture-judge"),
            )
            .await?;
        }
    }
    Ok(())
}

async fn database(
    root: &std::path::Path,
) -> TestResult<(StorageRuntime, AsyncProjectStore, NativeDatabase)> {
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let store = AsyncProjectStore::open(
        &runtime,
        crate::rocks::ProjectOpening::new(root.to_owned(), digest(1), StorePolicy::default()),
        &request()?,
    )
    .await?;
    let db = NativeDatabase::new(store.clone(), &digest(1));
    Ok((runtime, store, db))
}

// Publish both fixtures normally, then stage the first fixture's graph records
// again. The keys and search documents are identical in both fixtures. Only
// the small final commit has to overlap the reader under the default budget.
async fn seal_replacement(
    store: &AsyncProjectStore,
    control: &StorageRequest,
) -> TestResult<crate::rocks::AsyncRevisionWriter> {
    use crate::rocks::{Collection, RecordChange};

    let mut before = facts();
    before.documents[256].natural_text.clear();
    let mut after = before.clone();
    after.symbols[256].end_line = 1;
    publish(store, 1, after).await?;
    let (content, version, records) = store
        .with_request(control)
        .read(
            Some(GenerationId::from_uuid_v8([1; 16])),
            ReadBudget::new(4096, 2 * 1_048_576, Duration::from_secs(10))?,
            |snapshot, budget| {
                let page = snapshot
                    .scan_prefix(Collection::Graph, b"")
                    .page(None, 4096, budget)?;
                assert!(
                    page.next_after.is_none(),
                    "fixture must fit in one graph page"
                );
                let records = page
                    .rows
                    .into_iter()
                    .map(|(key, value)| RecordChange::put(Collection::Graph, key, value))
                    .collect();
                let revision = snapshot.revision();
                Ok((
                    revision.content_digest.clone().ok_or(RocksError::Format)?,
                    revision.digest_version.ok_or(RocksError::Format)?,
                    records,
                ))
            },
        )
        .await?;
    publish(store, 2, before).await?;
    let writer = store
        .with_request(control)
        .begin_revision(
            GenerationId::from_uuid_v8([3; 16]),
            digest(9),
            Duration::from_secs(30),
        )
        .await?;
    store.with_request(control).stage(&writer, records).await?;
    store
        .with_request(control)
        .seal(&writer, content, version)
        .await?;
    Ok(writer)
}

async fn publish_between_pages<T, E>(
    store: &AsyncProjectStore,
    expected: &GenerationId,
    read: impl Future<Output = Result<T, E>>,
) -> TestResult<Result<T, E>> {
    let control = request()?;
    let writer = seal_replacement(store, &control).await?;
    let (entered, first_page) = tokio::sync::oneshot::channel();
    let (release, published) = std::sync::mpsc::sync_channel(1);
    store
        .with_request(&control)
        .read(
            Some(expected.clone()),
            ReadBudget::new(8, 4096, Duration::from_secs(10))?,
            move |snapshot, _| snapshot.pause_after_next_continued_page(entered, published),
        )
        .await?;
    let replace = async {
        tokio::time::timeout(Duration::from_secs(10), first_page).await??;
        store.with_request(&control).publish(&writer).await?;
        release.send(())?;
        TestResult::Ok(())
    };
    let (result, replaced) = tokio::join!(read, replace);
    replaced?;
    Ok(result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symbol_lookup_finishes_on_its_snapshot_when_publication_lands_between_pages() -> TestResult
{
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    let expected = GenerationId::from_uuid_v8([2; 16]);
    let file = FileId::from_uuid_v8([1; 16]);
    let updated = GenerationId::from_uuid_v8([3; 16]);
    let lookup = |generation| {
        crate::CurrentFileSymbolsLookup::new(
            crate::CurrentGenerationLookup::new(db.project_id(), generation),
            &file,
            257,
        )
    };
    let rows = publish_between_pages(
        &store,
        &expected,
        db.current_symbols_by_file(lookup(&expected)),
    )
    .await??;
    assert!(rows.iter().all(|row| row.generation_id() == &expected));
    let ids: std::collections::BTreeSet<_> = rows
        .iter()
        .map(crate::CurrentSymbolRecord::symbol_id)
        .cloned()
        .collect();
    let last_symbol = symbol(257);
    let last_line = |rows: &[crate::CurrentSymbolRecord]| {
        rows.iter()
            .find(|row| row.symbol_id() == &last_symbol)
            .map(crate::CurrentSymbolRecord::end_line)
    };
    assert_eq!(last_line(&rows), Some(5));
    let fresh = db.current_symbols_by_file(lookup(&updated)).await?;
    assert!(fresh.iter().all(|row| row.generation_id() == &updated));
    assert_eq!(last_line(&fresh), Some(1));
    assert_eq!(rows.len(), 257);
    assert_eq!(ids, (1..=257).map(symbol).collect());
    assert!(matches!(
        db.current_symbols_by_file(lookup(&expected)).await,
        Err(StorageError::CurrentGenerationChanged)
    ));
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn combined_status_rejects_publication_between_pages() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    let expected = GenerationId::from_uuid_v8([2; 16]);
    let policy = SummaryCandidatePolicy::default();
    let result = publish_between_pages(
        &store,
        &expected,
        Box::pin(db.current_status_inventory_and_readiness(db.project_id(), &expected, &policy)),
    )
    .await?;
    runtime.shutdown(&request()?).await?;
    assert!(matches!(
        result,
        Err(
            StatusInventoryReadinessError::Inventory(StorageError::CurrentGenerationChanged)
                | StatusInventoryReadinessError::Readiness(StorageError::CurrentGenerationChanged)
        )
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_readiness_finishes_on_its_snapshot_when_publication_lands_between_pages()
-> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    let expected = GenerationId::from_uuid_v8([2; 16]);
    let policy = SummaryCandidatePolicy::default();
    let (coverage, roles) = publish_between_pages(
        &store,
        &expected,
        db.current_agent_readiness(db.project_id(), &expected, &policy),
    )
    .await??;
    assert_eq!(coverage.eligible_symbols, 257);
    assert_eq!(coverage.pending_symbols, 257);
    assert_eq!(roles, Vec::<AgentRoleCount>::new());
    let (fresh, _) = db
        .current_agent_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([3; 16]),
            &policy,
        )
        .await?;
    assert_eq!(fresh.eligible_symbols, 256);
    assert_eq!(fresh.pending_symbols, 256);
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn populated_status_readiness_is_exact_bounded_and_generation_fenced() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    publish(&store, 1, facts()).await?;
    populate(&db).await?;
    let policy = SummaryCandidatePolicy::default();
    let (coverage, roles) = db
        .state(crate::rocks::StateAccess::read_only(None), move |tx, _| {
            // Shared physical accounting fits fewer than seven reads per symbol.
            let mut budget = ReadBudget::new(1800, 4 * 1_048_576, Duration::from_secs(5))?;
            let snapshot = tx.graph_snapshot()?;
            let graph = snapshot.graph(&mut budget)?;
            ReadinessReader { tx, graph: &graph }
                .counts(&policy, &mut budget, |_, _| Ok(()))
                .map(|(counts, _)| counts)
        })
        .await?;
    assert_base_counts(&coverage, &roles);
    assert_eq!(
        coverage,
        db.current_summary_coverage(db.project_id()).await?
    );
    assert_eq!(roles, db.agent_role_distribution(db.project_id()).await?);
    let inventory = db
        .current_status_inventory(db.project_id(), &GenerationId::from_uuid_v8([1; 16]))
        .await?;
    assert_eq!(inventory.0.total_files(), 1);
    assert_eq!(inventory.0.total_symbols(), 257);
    assert_eq!(serde_json::to_value(&inventory.1)?[0]["symbols"], 257);
    let combined = db
        .current_status_inventory_and_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([1; 16]),
            &SummaryCandidatePolicy::default(),
        )
        .await?;
    assert_eq!(combined.inventory, inventory.0);
    assert_eq!(combined.languages, inventory.1);
    assert_eq!(combined.summaries, coverage);
    assert_eq!(combined.roles, roles);
    publish(&store, 2, facts()).await?;
    assert!(matches!(
        db.current_agent_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([1; 16]),
            &SummaryCandidatePolicy::default()
        )
        .await,
        Err(StorageError::CurrentGenerationChanged)
    ));
    let (coverage, roles) = db
        .current_agent_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([2; 16]),
            &SummaryCandidatePolicy::default(),
        )
        .await?;
    assert_eq!(coverage.summarized_symbols, 128);
    assert_eq!(roles[0].role, "test_helper");
    assert_eq!(roles[0].symbols, 100);
    assert_eq!(roles[1].symbols, 99);
    assert!(matches!(
        db.current_status_inventory(db.project_id(), &GenerationId::from_uuid_v8([1; 16]))
            .await,
        Err(StorageError::CurrentGenerationChanged)
    ));
    reject_broken_scope(&db).await?;
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_artifact_scope_index_needs_no_per_symbol_lookups() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    publish(&store, 1, facts()).await?;
    let (coverage, roles) = db
        .state(
            StateAccess::read_only(Some(GenerationId::from_uuid_v8([1; 16]))),
            |tx, _| {
                // 257 documents, 257 declarations, manifest and publication fence.
                // The empty scope index fits without hitting every missing symbol key.
                let mut budget = ReadBudget::new(516, 4 * 1_048_576, Duration::from_secs(10))?;
                counts_with_declarations(
                    tx,
                    &SummaryCandidatePolicy::default(),
                    &mut budget,
                    |_, _| Ok(()),
                )
                .map(|(counts, _)| counts)
            },
        )
        .await?;
    assert_eq!(coverage.eligible_symbols, 256);
    assert_eq!(coverage.pending_symbols, 256);
    assert_eq!(roles, Vec::<AgentRoleCount>::new());
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_status_inventory_preserves_file_and_language_symbol_counts() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    let mut data = facts();
    data.documents.clear();
    data.symbols.truncate(4);
    data.symbols[0].symbol_kind = "file".into();
    for (id, path, language) in [(2, "a.py", "python"), (3, "empty.rs", "rust")] {
        data.files.push(FileInput {
            file_id: FileId::from_uuid_v8([id; 16]),
            normalized_path: path.into(),
            language: language.into(),
            ..data.files[0].clone()
        });
    }
    for symbol in &mut data.symbols[2..] {
        symbol.file_id = data.files[1].file_id.clone();
    }
    publish(&store, 1, data).await?;
    let report = db
        .current_status_inventory_and_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([1; 16]),
            &SummaryCandidatePolicy::default(),
        )
        .await?;
    assert_eq!(report.inventory.total_files(), 3);
    assert_eq!(report.inventory.total_symbols(), 3);
    assert_eq!(report.inventory.files()[0].path(), "a.py");
    assert_eq!(report.inventory.files()[0].symbol_count(), 2);
    assert_eq!(
        serde_json::to_value(report.languages)?,
        serde_json::json!([
            {"language": "rust", "files": 2, "symbols": 1, "bytes": 2},
            {"language": "python", "files": 1, "symbols": 2, "bytes": 1}
        ])
    );
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_and_standalone_numerical_reads_agree_on_file_coverage() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    let mut data = facts();
    for (id, language, parse_status) in [
        (2, "rust", FileParseStatus::Partial),
        (3, "rust", FileParseStatus::Failed),
        (4, "rust", FileParseStatus::Skipped),
        (5, "python", FileParseStatus::Parsed),
    ] {
        data.files.push(FileInput {
            file_id: FileId::from_uuid_v8([id; 16]),
            normalized_path: format!("src/{id}"),
            language: language.into(),
            parse_status,
            ..data.files[0].clone()
        });
    }
    publish(&store, 1, data).await?;
    let generation = GenerationId::from_uuid_v8([1; 16]);
    let lookup = || crate::CurrentGenerationLookup::new(db.project_id(), &generation);
    let standalone = db.current_numerical_site_stats(lookup()).await?;
    assert_eq!(
        (
            standalone.supported_files(),
            standalone.analyzed_files(),
            standalone.unanalyzed_files()
        ),
        (4, 2, 2)
    );
    db.project_snapshot_by_root(&codevetra_domain::project_root_identity(&digest(1)))
        .await?
        .ok_or("missing snapshot")?;
    assert!(
        db.generation_file_totals
            .numerical_coverage(&generation)
            .is_some()
    );
    assert_eq!(db.current_numerical_site_stats(lookup()).await?, standalone);
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_declarations_keep_the_inventory_row_and_byte_allowances() -> TestResult {
    use crate::retrieval::native::{visit_declarations, visit_files};

    const BYTES: usize = 1_048_576;
    let root = tempfile::tempdir()?;
    let (runtime, store, db) = database(root.path()).await?;
    publish(&store, 1, facts()).await?;
    let mut updated = facts();
    updated.symbols.pop();
    updated.documents.pop();
    publish(&store, 2, updated).await?;

    db.state(
        StateAccess::read_only(Some(GenerationId::from_uuid_v8([2; 16]))),
        |tx, admission| {
            let snapshot = tx.graph_snapshot()?;
            let graph = snapshot.graph(admission)?;
            let allowance = |rows, bytes| ReadBudget::new(rows, bytes, Duration::from_secs(10));
            // The original inventory charged one file, 256 visible declarations
            // and a tombstoned declaration. Measure serialized bytes independently
            // using its ordinary page reads.
            let mut original = allowance(258, BYTES)?;
            visit_declarations(&graph, &mut original, |_, _| Ok(()))?;
            let declaration_bytes = BYTES - original.remaining_bytes();
            visit_files(&graph, &mut original, |_, _| Ok(()))?;
            let all_bytes = BYTES - original.remaining_bytes();
            for (rows, bytes, expected) in [
                (
                    257,
                    BYTES,
                    Err(RocksError::Limit {
                        resource: "read_rows",
                    }),
                ),
                (
                    258,
                    declaration_bytes,
                    Err(RocksError::Limit {
                        resource: "read_bytes",
                    }),
                ),
                (258, all_bytes, Ok(256)),
            ] {
                let (_, declarations) =
                    CountedDeclarations::read(tx, &SummaryCandidatePolicy::default(), admission)?;
                let mut limited = allowance(rows, bytes)?;
                let files = StatusFiles::read(&graph, &mut limited)?;
                let mut joined = allowance(1024, BYTES)?;
                limited.take_remaining().apply_to(&mut joined)?;
                assert_eq!(
                    declarations
                        .inventory(files, &mut joined)
                        .map(|(inventory, _)| inventory.total_symbols()),
                    expected
                );
            }
            Ok(())
        },
    )
    .await?;
    runtime.shutdown(&request()?).await?;
    Ok(())
}

fn assert_base_counts(coverage: &SummaryCoverageStats, roles: &[AgentRoleCount]) {
    assert_eq!(coverage.eligible_symbols, 256);
    assert_eq!(coverage.summarized_symbols, 129);
    assert_eq!(coverage.pending_symbols, 127);
    assert_eq!(
        coverage.by_model,
        BTreeMap::from([("fixture-judge".into(), 129)])
    );
    assert_eq!(
        roles,
        [
            AgentRoleCount {
                role: "business_logic".into(),
                symbols: 100
            },
            AgentRoleCount {
                role: "test_helper".into(),
                symbols: 100
            }
        ]
    );
}

async fn reject_broken_scope(db: &NativeDatabase) -> TestResult {
    db.state(crate::rocks::StateAccess::write(None, 1024, 1), |tx, _| {
        tx.put(
            NAMESPACE,
            scope_key(Kind::Role, Scope::Symbol, symbol(1).as_str()).as_bytes(),
            u64::MAX.to_be_bytes().to_vec(),
        )
    })
    .await?;
    assert!(matches!(
        db.current_agent_readiness(
            db.project_id(),
            &GenerationId::from_uuid_v8([2; 16]),
            &SummaryCandidatePolicy::default()
        )
        .await,
        Err(StorageError::CorruptStoredValue { .. })
    ));
    Ok(())
}

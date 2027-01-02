//! Cold native cache per sample, identical compacted SSTs for both read policies.

use super::*;
use crate::{
    EdgeInput, SearchDocumentInput, SymbolInput,
    artifacts::native::summaries::documentation_lengths,
    retrieval::native::{visit_declarations, visit_files},
    rocks::GraphSnapshot,
};
use codevetra_domain::{
    DocumentId, DocumentKind, EdgeKind, SymbolExecutionFlags, SymbolExportFlags, SymbolId,
    SymbolImplementationFlags,
};
use rocksdb::{BottommostLevelCompaction, CompactOptions, perf};

const FILES: u32 = 12_288;

#[test]
#[ignore = "paired native reads of generated graph records and state batches"]
fn measure_snapshot_point_and_batch_reads() -> TestResult {
    use crate::rocks::StateAccess;

    let root = tempfile::tempdir()?;
    let (store, stats, _) = open_counted(root.path(), false)?;
    let expected = files(4_096);
    publish(
        &store,
        GenerationFacts {
            files: expected.clone(),
            ..GenerationFacts::default()
        },
    )?;
    let keys = (0_u32..4096)
        .map(|id| id.to_be_bytes().to_vec())
        .collect::<Vec<_>>();
    let mut budget = ReadBudget::new(1_000_000, 256 * 1_048_576, Duration::from_secs(30))?;
    let namespace = StateNamespace::Artifacts;
    store.state(
        &StateAccess::write(None, 2_000_000, 4096),
        &mut budget,
        |tx, _| {
            for key in &keys {
                tx.put(namespace, key, key.repeat(32))?;
            }
            Ok(())
        },
    )?;
    let snapshot = store.current_snapshot(None)?;
    for _ in 0..5 {
        let graph = snapshot.graph(&mut budget)?;
        let before = stats.get_ticker_count(Ticker::NumberKeysRead);
        let start = Instant::now();
        for file in &expected {
            assert_eq!(graph.file(&file.file_id, &mut budget)?.as_ref(), Some(file));
        }
        println!(
            "POINT_READS elapsed={:?} markerGets={}",
            start.elapsed(),
            stats.get_ticker_count(Ticker::NumberKeysRead) - before
        );
        let before = stats.get_ticker_count(Ticker::NumberMultigetCalls);
        let start = Instant::now();
        store.state(&StateAccess::read_only(None), &mut budget, |tx, budget| {
            for page in keys.chunks(128).cycle().take(256) {
                let rows = tx.get_many(namespace, page, budget)?;
                assert_eq!(rows.len(), page.len());
                for (row, key) in rows.iter().zip(page) {
                    assert_eq!(row.as_ref(), Some(&key.repeat(32)));
                }
            }
            Ok(())
        })?;
        println!(
            "BATCH_READS elapsed={:?} calls={}",
            start.elapsed(),
            stats.get_ticker_count(Ticker::NumberMultigetCalls) - before
        );
    }
    Ok(())
}

pub(in super::super) fn facts(file_count: u32) -> GenerationFacts {
    let mut facts = GenerationFacts {
        files: files(file_count),
        ..GenerationFacts::default()
    };
    let mut previous = None;
    for (ordinal, file) in (0..file_count).zip(&facts.files) {
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&blake3::hash(&ordinal.to_be_bytes()).as_bytes()[..16]);
        let id = SymbolId::from_uuid_v8(bytes);
        let name = format!("module_{ordinal}::inspect");
        facts.symbols.push(SymbolInput {
            symbol_id: id.clone(),
            file_id: file.file_id.clone(),
            symbol_kind: "function".into(),
            qualified_name: name.clone(),
            signature: "fn inspect(value: u64)".into(),
            start_byte: 0,
            end_byte: 64,
            start_line: 1,
            end_line: 5,
            structural_digest: identity(2),
            visibility: None,
            export: SymbolExportFlags::default(),
            execution: SymbolExecutionFlags::default(),
            implementation: SymbolImplementationFlags::default(),
            pagerank_ppb: Some(1000),
            betweenness_ppb: None,
        });
        facts.documents.push(SearchDocumentInput {
            document_id: DocumentId::from_uuid_v8(bytes),
            file_id: Some(file.file_id.clone()),
            symbol_id: Some(id.clone()),
            path: file.normalized_path.clone(),
            language: "rust".into(),
            kind: DocumentKind::Symbol,
            qualified_name: name,
            code: "fn inspect(value: u64)".into(),
            natural_text: "Inspect the current value.".into(),
            metadata: serde_json::json!({}),
        });
        if let Some(source) = previous.replace(id.clone()) {
            facts.edges.push(EdgeInput {
                source_symbol_id: source,
                target_symbol_id: id,
                kind: EdgeKind::Calls,
                confidence: 1.0,
                provenance: "native".into(),
                site_count: 1,
            });
        }
    }
    facts
}

#[test]
fn rebinding_multi_block_adjacency_pages_reuses_the_graph_readers() -> TestResult {
    let root = tempfile::tempdir()?;
    let (store, stats, _) = open_counted(root.path(), false)?;
    let mut data = facts(513);
    let source = data.symbols[0].symbol_id.clone();
    for edge in &mut data.edges {
        edge.source_symbol_id = source.clone();
    }
    publish(&store, data)?;
    let snapshot = store.current_snapshot(None)?;
    let mut budget = ReadBudget::new(10_000, 8 * 1_048_576, Duration::from_secs(10))?;
    let graph = snapshot.graph(&mut budget)?;
    let opened = stats.get_ticker_count(Ticker::NoIteratorCreated);
    let mut targets = std::collections::BTreeSet::new();
    let mut after = None;
    loop {
        let page = graph
            .adjacency(&source, crate::GraphDirection::Outgoing)
            .page(after.as_ref(), 17, &mut budget)?;
        for link in page.links {
            assert!(targets.insert(link.target_symbol_id().clone()));
        }
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(targets.len(), 512);
    // One range iterator over the blocks and one point iterator to resume
    // inside a block. The production caller may bind the vertex on each page.
    let created = stats.get_ticker_count(Ticker::NoIteratorCreated) - opened;
    assert!(created <= 2, "adjacency paging opened {created} iterators");
    Ok(())
}

fn seed(root: &Path) -> TestResult {
    let store = ProjectStore::open(root, &identity(7), StorePolicy::default())?;
    let db = &store.inner.database;
    let families = [
        store.family(Collection::Graph)?,
        store.family(Collection::Search)?,
    ];
    for cf in &families {
        db.set_options_cf(cf, &[("target_file_size_base", "131072")])?;
    }
    publish(&store, facts(FILES))?;
    let mut compaction = CompactOptions::default();
    compaction.set_bottommost_level_compaction(BottommostLevelCompaction::Force);
    for cf in &families {
        db.flush_cf(cf)?;
        db.compact_range_cf_opt(cf, None::<&[u8]>, None::<&[u8]>, &compaction);
    }
    let live = db.live_files()?;
    for name in ["graph", "search"] {
        let files = live
            .iter()
            .filter(|file| file.column_family_name == name && file.level > 0)
            .count();
        assert!(
            files > 1,
            "{name} needs multiple compacted SSTs, got {files}"
        );
        println!("compacted {name} SSTs={files}");
    }
    Ok(())
}

fn count_pages<T>(
    mut page: impl FnMut(Option<&RecordKey>) -> Result<(Vec<T>, Option<RecordKey>)>,
) -> Result<usize> {
    let mut count = 0;
    let mut after = None;
    loop {
        let (rows, next) = page(after.as_ref())?;
        count += rows.len();
        after = next;
        if after.is_none() {
            return Ok(count);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Shape {
    Status,
    Review,
}

impl Shape {
    fn read(self, graph: &GraphSnapshot<'_, '_>, budget: &mut ReadBudget) -> TestResult {
        let files = usize::try_from(FILES)?;
        match self {
            Self::Status => {
                let mut inventory = 0;
                visit_files(graph, budget, |_, _| {
                    inventory += 1;
                    Ok(())
                })?;
                assert_eq!(inventory, files);
                assert_eq!(documentation_lengths(graph, budget)?.len(), files);
                let mut symbols = 0;
                visit_declarations(graph, budget, |_, _| {
                    symbols += 1;
                    Ok(())
                })?;
                assert_eq!(symbols, files);
            }
            Self::Review => {
                assert_eq!(
                    count_pages(|cursor| graph.files(cursor, 4096, budget))?,
                    files
                );
                assert_eq!(
                    count_pages(|cursor| graph.symbols(cursor, 4096, budget))?,
                    files
                );
                assert_eq!(
                    count_pages(|cursor| graph.edge_sites(cursor, 4096, budget))?,
                    files - 1
                );
                assert_eq!(
                    count_pages(|cursor| graph.reference_records(cursor, 4096, budget))?,
                    0
                );
            }
        }
        Ok(())
    }
}

fn sample(root: &Path, pin: bool, shape: Shape, reuse: bool) -> TestResult {
    let (store, statistics, cache) = open_counted(root, pin)?;
    let snapshot = store.current_snapshot(None)?;
    let mut budget = ReadBudget::new(2_000_000, 1024 * 1_048_576, Duration::from_secs(30))?;
    let mut graph = snapshot.graph(&mut budget)?;
    if !reuse {
        graph.reopen_scans_per_page();
    }
    let initial = statistics.get_ticker_count(Ticker::NoIteratorCreated);
    perf::set_perf_stats(perf::PerfStatsLevel::EnableCount);
    let mut context = perf::PerfContext::default();
    context.reset();
    let start = Instant::now();
    shape.read(&graph, &mut budget)?;
    let elapsed = start.elapsed();
    let index_bytes = context.metric(perf::PerfMetric::IndexBlockReadByte);
    perf::set_perf_stats(perf::PerfStatsLevel::Disable);
    let opened = statistics.get_ticker_count(Ticker::NoIteratorCreated) - initial;
    drop(graph);
    println!(
        "{shape:?} reuse={reuse} pin={pin} elapsed={elapsed:?} iterators={opened} index_bytes={index_bytes} pinned_bytes={}",
        cache.get_pinned_usage()
    );
    assert_eq!(cache.get_capacity(), StorePolicy::default().cache_bytes);
    assert!(cache.get_usage() <= cache.get_capacity());
    Ok(())
}

async fn status_services(root: &Path, shared: bool) -> TestResult {
    use crate::{
        NativeDatabase, SummaryCandidatePolicy,
        rocks::{AsyncProjectStore, StorageRuntime, WorkerPolicy},
    };

    let runtime = StorageRuntime::new(WorkerPolicy {
        pending_bytes: 512 * 1_048_576,
        ..WorkerPolicy::default()
    })?;
    let control = StorageRequest::new(Duration::from_secs(30))?;
    let store = AsyncProjectStore::open(
        &runtime,
        ProjectOpening::new(root.to_owned(), identity(7), StorePolicy::default()),
        &control,
    )
    .await?;
    let db = NativeDatabase::new(store, &identity(7));
    let project = db.project_id();
    let generation = GenerationId::from_uuid_v8([1; 16]);
    let policy = SummaryCandidatePolicy::default();
    let start = Instant::now();
    let (inventory, coverage) = if shared {
        let report = db
            .current_status_inventory_and_readiness(project, &generation, &policy)
            .await?;
        (report.inventory, report.summaries)
    } else {
        let (inventory, readiness) = tokio::join!(
            db.current_status_inventory(project, &generation),
            db.current_agent_readiness(project, &generation, &policy),
        );
        (inventory?.0, readiness?.0)
    };
    println!(
        "status services shared={shared} elapsed={:?}",
        start.elapsed()
    );
    assert_eq!(inventory.total_symbols(), u64::from(FILES));
    assert_eq!(inventory.total_files(), u64::from(FILES));
    assert_eq!(serde_json::to_value(coverage)?["summarizedSymbols"], 0);
    runtime.shutdown(&control).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "paired timing of status and review scans on thousands of files with multiple compacted SSTs"]
async fn measure_compacted_status_and_review_scans() -> TestResult {
    let root = tempfile::tempdir()?;
    seed(root.path())?;
    for order in [[false, true], [true, false], [false, true]] {
        for pin in order {
            for shape in [Shape::Status, Shape::Review] {
                for reuse in order {
                    sample(root.path(), pin, shape, reuse)?;
                }
            }
        }
        for shared in order {
            status_services(root.path(), shared).await?;
        }
    }
    Ok(())
}

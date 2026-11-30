//! Hotspot lenses share one generation-fenced structural inventory.

use super::{TestResult, canonical, digest, input, request, symbol};
use codevetra_db::{
    EdgeInput, FileHistoryFact, FileHistoryMetrics, FileInput, GenerationFacts,
    HistoryRefreshInput, HistoryRefreshMetadata, HistoryRefreshRequest, NativeDatabase,
    ReferenceInput, ReferenceSpanPrecision, StructuralHotspot, StructuralHotspotQuery, SymbolInput,
    rocks::{AsyncProjectStore, StorageRuntime, StorePolicy, WorkerPolicy},
};
use codevetra_domain::{
    EdgeKind, FileId, FileParseStatus, NormalizedPath, SymbolExecutionFlags, SymbolExportFlags,
};

const FIRST: &str = "src/a.rs";
const SECOND: &str = "src/b.rs";

fn file(id: u8, path: &str) -> FileInput {
    FileInput {
        file_id: FileId::from_uuid_v8([id; 16]),
        normalized_path: path.into(),
        language: "rust".into(),
        content_hash: digest(id),
        byte_size: 64,
        parse_status: FileParseStatus::Parsed,
    }
}

fn declaration(index: u64, file: u8, kind: &str, pagerank: Option<u32>) -> SymbolInput {
    SymbolInput {
        symbol_id: symbol(index),
        file_id: FileId::from_uuid_v8([file; 16]),
        symbol_kind: kind.into(),
        qualified_name: format!("item_{index}"),
        signature: "fn item()".into(),
        start_byte: index * 4,
        end_byte: index * 4 + 1,
        start_line: 1,
        end_line: 1,
        structural_digest: digest(2),
        visibility: None,
        export: SymbolExportFlags::default(),
        execution: SymbolExecutionFlags::default(),
        implementation: codevetra_domain::SymbolImplementationFlags::default(),
        betweenness_ppb: None,
        pagerank_ppb: pagerank,
    }
}

fn relation(source: u64, target: u64, kind: EdgeKind, sites: u32) -> EdgeInput {
    EdgeInput {
        source_symbol_id: symbol(source),
        target_symbol_id: symbol(target),
        kind,
        confidence: 1.0,
        provenance: "fixture".into(),
        site_count: sites,
    }
}

fn reference(file: u8, start: u64, target: Option<u64>, sites: u32) -> ReferenceInput {
    ReferenceInput {
        file_id: FileId::from_uuid_v8([file; 16]),
        owner_symbol_id: None,
        target_symbol_id: target.map(symbol),
        reference_name: "name".into(),
        reference_kind: "calls".into(),
        start_byte: start,
        end_byte: start + 1,
        confidence: if target.is_some() { 1.0 } else { 0.0 },
        resolution_provenance: if target.is_some() {
            "native".into()
        } else {
            "unresolved".into()
        },
        site_count: sites,
        span_precision: ReferenceSpanPrecision::Exact,
    }
}

fn hotspot_facts(extra: Option<EdgeInput>) -> GenerationFacts {
    let mut edges = vec![
        relation(1, 3, EdgeKind::Calls, 3),
        relation(2, 3, EdgeKind::Calls, 2),
        relation(3, 1, EdgeKind::Calls, 4),
        relation(1, 2, EdgeKind::Calls, 1),
        relation(1, 2, EdgeKind::Contains, 9),
    ];
    edges.extend(extra);
    GenerationFacts {
        files: vec![file(1, FIRST), file(2, SECOND)],
        symbols: vec![
            declaration(1, 1, "function", Some(600_000_000)),
            declaration(2, 1, "route", None),
            declaration(3, 2, "function", Some(900_000_000)),
        ],
        edges,
        references: vec![
            reference(1, 0, None, 7),
            reference(1, 8, Some(3), 2),
            reference(2, 0, None, 5),
        ],
        ..GenerationFacts::default()
    }
}

fn row<'a>(rows: &'a [StructuralHotspot], path: &str) -> TestResult<&'a StructuralHotspot> {
    Ok(rows
        .iter()
        .find(|row| row.path() == path)
        .ok_or("hotspot row missing")?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hotspot_lenses_share_an_exact_generation_inventory_and_name_missing_history() -> TestResult
{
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
    store
        .with_request(&request()?)
        .publish_graph(input(1, canonical(hotspot_facts(None))?)?)
        .await?;
    let database = NativeDatabase::new(store.clone(), &digest(1));
    let project = database.project_id().clone();
    let structural = StructuralHotspotQuery::new(10)?;
    let churned = StructuralHotspotQuery::new(10)?.with_minimum_commits(3)?;
    assert!(!structural.requires_history());
    assert!(churned.requires_history());

    // Without churn a commit filter can match nothing; the report says why.
    let report = database
        .structural_hotspot_report(&project, &[churned, structural])
        .await?;
    assert!(!report.history_available());
    let lenses = report.into_lenses();
    assert_eq!(lenses[0], Vec::<StructuralHotspot>::new());
    let rows = &lenses[1];
    assert_eq!(rows.len(), 2);
    // Calls 1->3 (3), 2->3 (2), 3->1 (4) and 1->2 (1); containment is excluded.
    let first = row(rows, FIRST)?;
    assert_eq!(first.incoming_edges(), 5);
    // incoming 5*3 + outgoing 6*2 + unresolved 7 + one route * 4.
    assert_eq!(first.structural_risk(), 38);
    assert_eq!(first.external_dependents(), 1);
    assert!((first.centrality() - 0.6).abs() < 1e-9);
    let second = row(rows, SECOND)?;
    assert_eq!(second.incoming_edges(), 5);
    // incoming 5*3 + outgoing 4*2 + unresolved 5; the resolved reference is not counted.
    assert_eq!(second.structural_risk(), 28);
    assert_eq!(second.external_dependents(), 1);
    let serialized = serde_json::to_value(row(rows, FIRST)?)?;
    assert_eq!(serialized["outgoingEdges"], 6);
    assert_eq!(serialized["unresolvedReferences"], 7);
    assert_eq!(serialized["symbols"], 2);
    assert_eq!(serialized["routes"], 1);
    assert_eq!(serialized["historyAvailable"], false);

    // Churn is joined on every request against the retained inventory.
    let history = HistoryRefreshRequest::new(
        project.clone(),
        "0123456789abcdef0123456789abcdef01234567",
        HistoryRefreshInput {
            metadata: HistoryRefreshMetadata {
                shallow_history: false,
                commits_scanned: 5,
                truncated: false,
                oversized_commits_skipped: 0,
            },
            files: vec![FileHistoryFact::new(
                NormalizedPath::parse(FIRST)?,
                FileHistoryMetrics {
                    commit_count: 5,
                    author_count: 1,
                    insertions: 10,
                    deletions: 2,
                    last_touched_at: Some(1_700_000_000),
                },
            )?],
            cochanges: Vec::new(),
        },
    )?;
    database.replace_file_history(history).await?;
    let churned_rows = database
        .query_structural_hotspots(&project, churned)
        .await?;
    assert_eq!(churned_rows.len(), 1);
    assert_eq!(churned_rows[0].path(), FIRST);
    assert_eq!(churned_rows[0].commit_count(), 5);
    assert!(
        database
            .structural_hotspot_report(&project, &[churned])
            .await?
            .history_available()
    );

    // A new generation never reuses the previous generation's inventory.
    store
        .with_request(&request()?)
        .publish_graph(input(
            2,
            canonical(hotspot_facts(Some(relation(3, 2, EdgeKind::Calls, 10))))?,
        )?)
        .await?;
    let rows = database
        .query_structural_hotspots(&project, structural)
        .await?;
    assert_eq!(row(&rows, FIRST)?.incoming_edges(), 15);
    assert_eq!(row(&rows, SECOND)?.structural_risk(), 28 + 20);
    runtime.shutdown(&request()?).await?;
    Ok(())
}

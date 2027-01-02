//! A store written by an earlier engine opens, reads and publishes with this one.
//!
//! `tests/fixtures/rocksdb_11_12_store` holds the files `write_sample` left behind when this
//! crate was built with rust-rocksdb 0.54.1 (`RocksDB` 11.12.0). Its README explains how to
//! produce a store for a later engine.

use super::*;
use crate::{
    EdgeInput, FileInput, GenerationFacts, GenerationValidationLimits, GraphDirection, SymbolInput,
    rocks::{GraphBase, GraphPolicy, GraphPreparation, GraphRevision},
    validate_generation_facts,
};
use codevetra_domain::{
    EdgeKind, FileId, FileParseStatus, SymbolExecutionFlags, SymbolExportFlags, SymbolId,
    SymbolImplementationFlags,
};
use rocksdb::{BottommostLevelCompaction, CompactOptions};
use std::{fs, path::PathBuf};

/// More callers than one adjacency block holds, so the hub spans two blocks.
const SYMBOLS: u64 = 140;
const PAGE: u16 = 100;
const SAMPLE_HOST: &str = "fixture";

fn generation(sequence: u8) -> GenerationId {
    GenerationId::from_uuid_v8([sequence; 16])
}

fn symbol(ordinal: u64) -> SymbolId {
    let mut bytes = [0; 16];
    bytes[8..].copy_from_slice(&ordinal.to_be_bytes());
    SymbolId::from_uuid_v8(bytes)
}

/// Every generation has one hub that all other symbols call. The generation number changes
/// every signature and score, so a mixed read cannot pass.
fn sample_facts(sequence: u8) -> GenerationFacts {
    let file_id = FileId::from_uuid_v8([1; 16]);
    GenerationFacts {
        files: vec![FileInput {
            file_id: file_id.clone(),
            normalized_path: "src/lib.rs".into(),
            language: "rust".into(),
            content_hash: identity(sequence),
            byte_size: 1,
            parse_status: FileParseStatus::Parsed,
        }],
        symbols: (1..=SYMBOLS)
            .map(|ordinal| SymbolInput {
                symbol_id: symbol(ordinal),
                file_id: file_id.clone(),
                symbol_kind: "function".into(),
                qualified_name: format!("sample::function_{ordinal}"),
                signature: format!("fn function_{ordinal}() -> Generation{sequence}"),
                start_byte: 0,
                end_byte: 1,
                start_line: 1,
                end_line: 1,
                structural_digest: identity(sequence),
                visibility: None,
                export: SymbolExportFlags::default(),
                execution: SymbolExecutionFlags::default(),
                implementation: SymbolImplementationFlags::default(),
                betweenness_ppb: None,
                pagerank_ppb: Some(u32::from(sequence)),
            })
            .collect(),
        edges: (2..=SYMBOLS)
            .map(|source| EdgeInput {
                source_symbol_id: symbol(source),
                target_symbol_id: symbol(1),
                kind: EdgeKind::Calls,
                confidence: 0.875,
                provenance: "native".into(),
                site_count: u32::from(sequence),
            })
            .collect(),
        ..GenerationFacts::default()
    }
}

fn publish_sample(store: &ProjectStore, sequence: u8) -> TestResult {
    let (facts, _) = validate_generation_facts(
        sample_facts(sequence),
        GenerationValidationLimits::new(64 * 1_048_576, 256 * 1_048_576)?,
        || false,
    )?;
    let request = StorageRequest::new(Duration::from_secs(60))?;
    let input = GraphPreparation::new(
        GraphRevision {
            generation_id: generation(sequence),
            source_revision: identity(sequence),
            base: if sequence == 1 {
                GraphBase::Empty
            } else {
                GraphBase::Current(generation(sequence - 1))
            },
        },
        GraphPolicy::default(),
        &request,
    )
    .resident(facts)?;
    store.publish_graph(input, &request)?;
    Ok(())
}

fn assert_sample(snapshot: &RevisionSnapshot<'_>, sequence: u8) -> TestResult {
    let expected = sample_facts(sequence);
    let mut budget = ReadBudget::new(100_000, 32 * 1_048_576, Duration::from_secs(30))?;
    let graph = snapshot.graph(&mut budget)?;
    assert_eq!(graph.files(None, 10, &mut budget)?.0, expected.files);
    let (symbols, next) = graph.symbols(None, PAGE, &mut budget)?;
    let (rest, end) = graph.symbols(next.as_ref(), PAGE, &mut budget)?;
    assert_eq!([symbols, rest].concat(), expected.symbols);
    assert!(end.is_none());
    let hub = symbol(1);
    let callers = graph
        .adjacency(&hub, GraphDirection::Incoming)
        .page(None, 256, &mut budget)?;
    assert_eq!(callers.links.len(), expected.edges.len());
    for (link, edge) in callers.links.iter().zip(&expected.edges) {
        assert_eq!(&graph.edge(link, &mut budget)?, edge);
    }
    Ok(())
}

/// Leave every on-disk form behind: Zstd tables at the bottom level, LZ4 tables above them,
/// and a generation that exists only in the write-ahead log.
fn write_sample(root: &Path) -> TestResult {
    let store = ProjectOpening::new(root.to_owned(), identity(7), StorePolicy::default())
        .open_with_options(None, shared_cache, |policy, cache| {
            let (mut options, families) = database_options(policy, cache);
            // Table properties record the writing host; keep a real name out of the fixture.
            assert_eq!(options.set_db_host_id(SAMPLE_HOST), Ok(()));
            (options, families)
        })?;
    let mut compaction = CompactOptions::default();
    compaction.set_bottommost_level_compaction(BottommostLevelCompaction::Force);
    for sequence in 1..=2 {
        publish_sample(&store, sequence)?;
        for name in family_names() {
            let family = store
                .inner
                .database
                .cf_handle(name)
                .ok_or("missing family")?;
            store.inner.database.flush_cf(&family)?;
            if sequence == 1 {
                store.inner.database.compact_range_cf_opt(
                    &family,
                    None::<&[u8]>,
                    None::<&[u8]>,
                    &compaction,
                );
            }
        }
    }
    publish_sample(&store, 3)
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rocksdb_11_12_store")
}

/// Rebuild the store directory. The write-ahead log is kept as `.wal` because the repository
/// ignores `*.log`. `CURRENT` and the owner marker are text that Git may rewrite on Windows,
/// so they are written here.
fn install_fixture(root: &Path) -> TestResult {
    let data = codevetra_config::prepare_project_state(root)?.join("data");
    fs::create_dir_all(&data)?;
    let mut manifest = None;
    for entry in fs::read_dir(fixture())? {
        let source = entry?.path();
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("fixture file name")?;
        if name == "README.md" {
            continue;
        }
        if name.starts_with("MANIFEST-") {
            manifest = Some(name.to_owned());
        }
        let target = name
            .strip_suffix(".wal")
            .map_or_else(|| name.to_owned(), |stem| format!("{stem}.log"));
        fs::copy(&source, data.join(target))?;
    }
    let manifest = manifest.ok_or("fixture has no manifest")?;
    fs::write(data.join("CURRENT"), format!("{manifest}\n"))?;
    ownership::stamp_checkpoint(&data, &identity(7))?;
    Ok(())
}

fn assert_reads_then_publishes(root: &Path) -> TestResult {
    {
        let store = ProjectStore::open(root, &identity(7), StorePolicy::default())?;
        assert_sample(&store.current_snapshot(None)?, 3)?;
        assert_sample(&store.retained_snapshot(&generation(2))?, 2)?;
        assert_sample(&store.retained_snapshot(&generation(1))?, 1)?;
        publish_sample(&store, 4)?;
    }
    let store = ProjectStore::open(root, &identity(7), StorePolicy::default())?;
    assert_sample(&store.current_snapshot(None)?, 4)?;
    assert_sample(&store.retained_snapshot(&generation(3))?, 3)
}

#[test]
fn store_written_by_rocksdb_11_12_opens_reads_and_publishes() -> TestResult {
    let root = tempfile::tempdir()?;
    install_fixture(root.path())?;
    assert_reads_then_publishes(root.path())
}

/// Keeps the fixture writer working, so the next engine update can produce its own store.
#[test]
fn store_written_by_this_engine_passes_the_same_checks() -> TestResult {
    let root = tempfile::tempdir()?;
    write_sample(root.path())?;
    assert_reads_then_publishes(root.path())
}

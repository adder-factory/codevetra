use super::*;
use crate::{
    FileInput, GenerationFacts, GenerationValidationLimits,
    rocks::{GraphBase, GraphPolicy, GraphPreparation, GraphRevision},
    validate_generation_facts,
};
use codevetra_domain::{FileId, FileParseStatus};
use rocksdb::statistics::Ticker;

pub(super) mod measurement;

pub(super) fn open_counted(
    root: &Path,
    pin_metadata: bool,
) -> TestResult<(ProjectStore, Options, Cache)> {
    let policy = StorePolicy::default();
    let cache = block_cache(policy.cache_bytes);
    let mut table = block_table(&cache);
    if pin_metadata {
        table.set_unpartitioned_pinning_tier(rocksdb::BlockBasedPinningTier::All);
    }
    let (mut options, families) = database_options_with_table(&table, &write_buffers(policy));
    options.enable_statistics();
    let statistics = options.clone();
    let store = ProjectOpening::new(root.to_owned(), identity(7), policy).open_with_options(
        None,
        |_| Ok(Arc::new(cache.clone())),
        |_, _| (options, families),
    )?;
    Ok((store, statistics, cache))
}

fn files(count: u32) -> Vec<FileInput> {
    (0..count)
        .map(|ordinal| {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&ordinal.to_be_bytes());
            FileInput {
                file_id: FileId::from_uuid_v8(bytes),
                normalized_path: format!("src/file_{ordinal}.rs"),
                language: "rust".into(),
                content_hash: identity(1),
                byte_size: 80,
                parse_status: FileParseStatus::Parsed,
            }
        })
        .collect()
}

pub(super) fn publish(store: &ProjectStore, facts: GenerationFacts) -> TestResult {
    let (facts, _) = validate_generation_facts(
        facts,
        GenerationValidationLimits::new(64 * 1_048_576, 256 * 1_048_576)?,
        || false,
    )?;
    let request = StorageRequest::new(Duration::from_secs(240))?;
    let input = GraphPreparation::new(
        GraphRevision {
            generation_id: GenerationId::from_uuid_v8([1; 16]),
            source_revision: identity(1),
            base: GraphBase::Empty,
        },
        GraphPolicy::default(),
        &request,
    )
    .resident(facts)?;
    store.publish_graph(input, &request)?;
    Ok(())
}

#[test]
fn graph_point_reads_reuse_one_publication_check_per_sequence() -> TestResult {
    let root = tempfile::tempdir()?;
    let (store, stats, _) = open_counted(root.path(), false)?;
    let expected = files(128);
    publish(
        &store,
        GenerationFacts {
            files: expected.clone(),
            ..GenerationFacts::default()
        },
    )?;
    let snapshot = store.current_snapshot(None)?;
    let mut budget = ReadBudget::new(256, 1_048_576, Duration::from_secs(10))?;
    let graph = snapshot.graph(&mut budget)?;
    let before = stats.get_ticker_count(Ticker::NumberKeysRead);
    for file in expected {
        assert_eq!(graph.file(&file.file_id, &mut budget)?, Some(file));
    }
    let reads = stats.get_ticker_count(Ticker::NumberKeysRead) - before;
    assert_eq!(reads, 1, "publication checks for 128 file lookups");
    Ok(())
}

#[test]
fn file_pages_open_one_native_iterator_per_scan() -> TestResult {
    let root = tempfile::tempdir()?;
    let (store, stats, _) = open_counted(root.path(), false)?;
    let expected = files(17);
    publish(
        &store,
        GenerationFacts {
            files: expected.clone(),
            ..GenerationFacts::default()
        },
    )?;
    let snapshot = store.current_snapshot(None)?;
    let mut budget = ReadBudget::new(100, 1_048_576, Duration::from_secs(10))?;
    let graph = snapshot.graph(&mut budget)?;
    let initial = stats.get_ticker_count(Ticker::NoIteratorCreated);
    let mut after = None;
    let mut rows = Vec::new();
    loop {
        let (page, next) = graph.files(after.as_ref(), 2, &mut budget)?;
        rows.extend(page);
        after = next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(rows, expected);
    assert_eq!(
        stats.get_ticker_count(Ticker::NoIteratorCreated) - initial,
        1
    );
    Ok(())
}

#[test]
fn file_pages_leave_scan_data_out_of_the_shared_cache() -> TestResult {
    let root = tempfile::tempdir()?;
    {
        let store = ProjectStore::open(root.path(), &identity(7), StorePolicy::default())?;
        publish(
            &store,
            GenerationFacts {
                files: files(512),
                ..GenerationFacts::default()
            },
        )?;
        store
            .inner
            .database
            .flush_cf(&store.family(Collection::Graph)?)?;
        store.inner.database.flush_cf(&store.meta()?)?;
    }
    let (store, stats, _) = open_counted(root.path(), false)?;
    let mut budget = ReadBudget::new(1024, 1_048_576, Duration::from_secs(10))?;
    let snapshot = store.current_snapshot(None)?;
    let graph = snapshot.graph(&mut budget)?;
    let additions = stats.get_ticker_count(Ticker::BlockCacheDataAdd);
    let misses = stats.get_ticker_count(Ticker::BlockCacheDataMiss);
    let mut count = 0;
    crate::retrieval::native::visit_files(&graph, &mut budget, |_, _| {
        count += 1;
        Ok(())
    })?;
    assert_eq!(count, 512);
    assert!(stats.get_ticker_count(Ticker::BlockCacheDataMiss) > misses);
    assert_eq!(stats.get_ticker_count(Ticker::BlockCacheDataAdd), additions);
    Ok(())
}

#[test]
fn continued_file_pages_honor_the_original_deadline_cancellation_and_row_budget() -> TestResult {
    let root = tempfile::tempdir()?;
    let (store, _, _) = open_counted(root.path(), false)?;
    publish(
        &store,
        GenerationFacts {
            files: files(4),
            ..GenerationFacts::default()
        },
    )?;
    let snapshot = store.current_snapshot(None)?;
    let timeout = Duration::from_secs(1);
    let mut timed = ReadBudget::new(100, 1_048_576, timeout)?;
    let deadline = Instant::now() + timeout;
    let graph = snapshot.graph(&mut timed)?;
    let (_, next) = graph.files(None, 1, &mut timed)?;
    let cursor = next.ok_or("missing continuation")?;
    std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
    assert_eq!(
        graph.files(Some(&cursor), 1, &mut timed),
        Err(RocksError::Limit {
            resource: "read_deadline"
        })
    );

    let control = StorageRequest::new(Duration::from_secs(10))?;
    let mut cancelled =
        ReadBudget::new(100, 1_048_576, Duration::from_secs(10))?.with_control(control.clone());
    let (_, next) = graph.files(None, 1, &mut cancelled)?;
    control.cancel();
    assert_eq!(
        graph.files(next.as_ref(), 1, &mut cancelled),
        Err(RocksError::Cancelled)
    );

    let mut bounded = ReadBudget::new(1, 1_048_576, Duration::from_secs(10))?;
    let (_, next) = graph.files(None, 1, &mut bounded)?;
    assert_eq!(
        graph.files(next.as_ref(), 1, &mut bounded),
        Err(RocksError::Limit {
            resource: "read_rows"
        })
    );
    Ok(())
}

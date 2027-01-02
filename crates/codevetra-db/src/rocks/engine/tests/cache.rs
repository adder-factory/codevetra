use super::{
    ProjectStore, ReadBudget, StateNamespace, StorePolicy, TestResult, block_cache, block_table,
    database_options, identity, shared_cache, write_buffers,
};
use crate::rocks::{RocksError, StateAccess};
use rocksdb::{BlockBasedOptions, DB, Options, WriteBatch, statistics::Ticker};
use std::time::Duration;

#[cfg(unix)]
mod idle;
#[cfg(unix)]
mod lookups;
mod pressure;

const MIB: usize = 1_048_576;

#[test]
fn recovery_keeps_auto_resume_and_write_buffer_limits_without_recycling_wals() {
    let policy = StorePolicy::default();
    let cache = block_cache(policy.cache_bytes);
    let (options, _) = database_options(policy, &cache);
    assert!(options.get_max_bgerror_resume_count() > 0);
    assert_eq!(options.get_recycle_log_file_num(), 0);
    assert!(options.get_enforce_write_buffer_manager_during_recovery());
    let table = block_table(&cache);
    assert!(table.get_cache_index_and_filter_blocks());
    assert!(!table.get_pin_l0_filter_and_index_blocks_in_cache());
}

#[test]
#[ignore = "measure native cache charges after reading 144 MiB from twelve stores"]
fn measure_cache_under_project_pressure() -> TestResult {
    let mut roots = Vec::new();
    let mut stores = Vec::new();
    for project in 1..=12 {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &identity(project), StorePolicy::default())?;
        let namespace = StateNamespace::Artifacts;
        for key in 0..6 {
            store.state(
                &StateAccess::write(None, 4_000_000, 1),
                &mut budget()?,
                |tx, _| tx.put(namespace, &[key], vec![project; 2 * MIB]),
            )?;
        }
        store.inner.database.flush_cf(&store.meta()?)?;
        for key in 0..6 {
            let row = store.state(
                &StateAccess::read_only(None),
                &mut budget()?,
                |tx, budget| tx.get(namespace, &[key], budget),
            )?;
            assert_eq!(row, Some(vec![project; 2 * MIB]));
        }
        roots.push(root);
        stores.push(store);
    }
    let cache = shared_cache(StorePolicy::default())?;
    let usage = rocksdb::perf::get_memory_usage_stats(None, Some(&[&cache]))?;
    for store in &stores {
        assert_eq!(
            store
                .inner
                .database
                .property_int_value(rocksdb::properties::BLOCK_CACHE_USAGE)?,
            Some(usage.cache_total)
        );
    }
    println!(
        "PROJECT_CACHE projects={} chargedBytes={}",
        stores.len(),
        usage.cache_total
    );
    assert!(usage.cache_total > 0);
    assert!(usage.cache_total <= u64::try_from(StorePolicy::default().cache_bytes)?);
    Ok(())
}

fn budget() -> TestResult<ReadBudget> {
    Ok(ReadBudget::new(1_000, 8 * MIB, Duration::from_secs(10))?)
}

fn write_sample(store: &ProjectStore) -> TestResult {
    store.state(
        &StateAccess::write(None, 4_000_000, 1),
        &mut budget()?,
        |tx, _| tx.put(StateNamespace::Artifacts, b"sample", vec![7; 2 * MIB]),
    )?;
    Ok(())
}

#[test]
fn separate_peer_memtables_leave_cached_index_and_filter_blocks_available() -> TestResult {
    use super::{Arc, ProjectOpening, scans};

    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    // Keep these cache counters private to the pair, even in a parallel test run.
    let (reader, stats, cache) = scans::open_counted(a.path(), false)?;
    let writer = ProjectOpening::new(b.path().to_owned(), identity(2), StorePolicy::default())
        .open_with_options(None, |_| Ok(Arc::new(cache.clone())), database_options)?;
    write_sample(&reader)?;
    reader.inner.database.flush_cf(&reader.meta()?)?;
    let key = super::super::state::key_bytes(StateNamespace::Artifacts, b"sample")?;
    let read = || -> TestResult {
        let value = reader.inner.database.get(&key)?.ok_or("missing sample")?;
        assert_eq!(value, vec![7; 2 * MIB]);
        Ok(())
    };
    read()?;
    let misses = || {
        [Ticker::BlockCacheIndexMiss, Ticker::BlockCacheFilterMiss]
            .map(|ticker| stats.get_ticker_count(ticker))
    };
    let hits = || {
        [Ticker::BlockCacheIndexHit, Ticker::BlockCacheFilterHit]
            .map(|ticker| stats.get_ticker_count(ticker))
    };
    let (initial_misses, initial_hits) = (misses(), hits());
    let pinned = cache.get_pinned_usage();
    let used = cache.get_usage();
    let before = writer.storage_usage()?.memtable_bytes;
    write_sample(&writer)?;
    assert!(writer.storage_usage()?.memtable_bytes > before);
    assert_eq!(cache.get_pinned_usage(), pinned);
    assert_eq!(cache.get_usage(), used);
    read()?;
    assert_eq!(misses(), initial_misses);
    assert!(
        hits()
            .into_iter()
            .zip(initial_hits)
            .all(|(new, old)| new > old)
    );
    Ok(())
}

#[test]
fn projects_share_cache_charges_without_sharing_values() -> TestResult {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let first = ProjectStore::open(a.path(), &identity(1), StorePolicy::default())?;
    let second = ProjectStore::open(b.path(), &identity(2), StorePolicy::default())?;
    let cache = shared_cache(StorePolicy::default())?;
    let buffers = write_buffers(StorePolicy::default());
    assert!(buffers.enabled());
    assert!(!buffers.cost_to_cache());
    assert_eq!(
        buffers.get_buffer_size(),
        StorePolicy::default().memtable_bytes
    );
    write_sample(&first)?;
    first.inner.database.flush_cf(&first.meta()?)?;
    let key = super::super::state::key_bytes(StateNamespace::Artifacts, b"sample")?;
    let pin = first
        .inner
        .database
        .get_pinned(&key)?
        .ok_or("missing value")?;
    assert_eq!(pin.len(), 2 * MIB);
    assert!(cache.get_pinned_usage() >= pin.len());
    assert!(second.inner.database.get(&key)?.is_none());
    let pinned = second
        .inner
        .database
        .property_int_value(rocksdb::properties::BLOCK_CACHE_PINNED_USAGE)?
        .ok_or("missing cache accounting")?;
    assert!(
        pinned >= u64::try_from(pin.len())?,
        "other project sees only {pinned} bytes"
    );
    Ok(())
}

#[test]
fn overlapping_projects_cannot_allocate_a_second_memory_budget() -> TestResult {
    let root = tempfile::tempdir()?;
    let policy = StorePolicy::default();
    let _open = ProjectStore::open(root.path(), &identity(1), policy)?;
    let other = tempfile::tempdir()?;
    let different = StorePolicy {
        cache_bytes: if policy.cache_bytes == 64 * MIB {
            128 * MIB
        } else {
            64 * MIB
        },
        ..policy
    };
    assert_eq!(
        ProjectStore::open(other.path(), &identity(2), different).map(drop),
        Err(RocksError::InvalidInput {
            field: "process_memory_policy"
        })
    );
    assert!(!other.path().join(".codevetra").exists());
    Ok(())
}

fn large_index_key(ordinal: u32) -> Vec<u8> {
    let mut key = vec![b'x'; 512];
    key[..4].copy_from_slice(&ordinal.to_be_bytes());
    key
}

fn create_existing_monolithic_index(path: &std::path::Path) -> TestResult {
    let mut table = BlockBasedOptions::default();
    // Force a large binary index in a small fixture. The read-side cache must
    // work for already-written indexes, without a compaction or format change.
    table.set_block_size(256);
    table.set_index_shortening(0);
    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_write_buffer_size(32 * 1_048_576);
    options.set_disable_auto_compactions(true);
    options.set_block_based_table_factory(&table);
    let database = DB::open(&options, path)?;
    let mut batch = WriteBatch::default();
    for ordinal in 0..8192 {
        batch.put(large_index_key(ordinal), b"same-value");
    }
    database.write(&batch)?;
    database.flush()?;
    Ok(())
}

#[test]
fn existing_large_index_stays_cached_across_independent_point_reads() -> TestResult {
    let directory = tempfile::tempdir()?;
    create_existing_monolithic_index(directory.path())?;
    let capacity = 64 * 1_048_576;
    let cache = block_cache(capacity);
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(&cache);
    table.set_cache_index_and_filter_blocks(true);
    let mut options = Options::default();
    options.set_block_based_table_factory(&table);
    options.enable_statistics();
    let database = DB::open_for_read_only(&options, directory.path(), false)?;
    let read = |ordinal| -> TestResult {
        let key = large_index_key(ordinal);
        let mut iterator = database.raw_iterator();
        iterator.seek(&key);
        assert_eq!(iterator.key(), Some(key.as_slice()));
        assert_eq!(iterator.value(), Some(b"same-value".as_slice()));
        iterator.status()?;
        Ok(())
    };
    read(0)?;
    assert!(options.get_ticker_count(Ticker::BlockCacheIndexBytesInsert) > 1_048_576);
    let misses = options.get_ticker_count(Ticker::BlockCacheIndexMiss);
    for ordinal in (0..8192).step_by(97).rev() {
        read(ordinal)?;
    }
    assert_eq!(
        options.get_ticker_count(Ticker::BlockCacheIndexMiss),
        misses
    );
    assert!(options.get_ticker_count(Ticker::BlockCacheIndexHit) > 80);
    assert_eq!(cache.get_capacity(), capacity);
    assert!(cache.get_usage() < capacity);
    Ok(())
}

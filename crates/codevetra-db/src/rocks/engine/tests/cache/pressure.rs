//! Native write stalls, cache misses and idle memtables with real project handles.
use super::super::*;
use super::{MIB, budget, large_index_key};
use crate::rocks::StateAccess;
use rocksdb::{
    WaitForCompactOptions,
    event_listener::{CompactionJobInfo, EventListener, FlushJobInfo},
    properties,
    statistics::Ticker,
};
use std::sync::atomic::{AtomicUsize, Ordering};

fn minimum_policy() -> StorePolicy {
    StorePolicy {
        cache_bytes: 8 * MIB,
        memtable_bytes: 4 * MIB,
        ..StorePolicy::default()
    }
}

fn idle_scenario(reopen: bool) -> TestResult {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    // Isolate this pair from parallel tests using the process default.
    let policy = minimum_policy();
    let cache = Arc::new(block_cache(policy.cache_bytes));
    let open = |root: &Path, id| {
        ProjectOpening::new(root.to_owned(), identity(id), policy).open_with_options(
            None,
            |_| Ok(Arc::clone(&cache)),
            database_options,
        )
    };
    let idle = open(a.path(), 1)?;
    let path = b.path();
    let active = open(path, 2)?;
    if reopen {
        write_and_publish(&active)?;
    }
    idle.state(
        &StateAccess::write(None, 6_000_000, 1),
        &mut budget()?,
        |tx, _| tx.put(StateNamespace::Artifacts, b"held", vec![5; 5 * MIB]),
    )?;
    let held = idle.storage_usage()?.memtable_bytes;
    assert!(held > u64::try_from(policy.memtable_bytes)?);
    std::thread::scope(|scope| -> TestResult {
        let (send, receive) = mpsc::sync_channel(1);
        let worker = scope.spawn(move || {
            let result = if reopen {
                drop(active);
                open(path, 2)
            } else {
                write_and_publish(&active).map(|()| active)
            };
            send.send(result).map_err(|_| "receiver closed")
        });
        let result = receive.recv_timeout(Duration::from_secs(2));
        if result.is_err() {
            // Release a regressed cross-project stall before joining.
            idle.inner.database.flush_cf(&idle.meta()?)?;
        }
        worker.join().map_err(|_| "writer panicked")??;
        let active = result??;
        assert_eq!(active.current_snapshot(None)?.revision().sequence, 1);
        assert_eq!(
            active.state(
                &StateAccess::read_only(None),
                &mut budget()?,
                |tx, budget| { tx.get(StateNamespace::Artifacts, b"next", budget) }
            )?,
            Some(vec![2])
        );
        Ok(())
    })?;
    assert_eq!(idle.storage_usage()?.memtable_bytes, held);
    Ok(())
}

fn write_and_publish(store: &ProjectStore) -> Result<()> {
    let mut budget = ReadBudget::new(10, MIB, Duration::from_secs(10))?;
    store.state(&StateAccess::write(None, 1024, 1), &mut budget, |tx, _| {
        tx.put(StateNamespace::Artifacts, b"next", vec![2])
    })?;
    let writer = store.begin_revision(
        GenerationId::from_uuid_v8([1; 16]),
        identity(1),
        Duration::from_secs(30),
    )?;
    store.stage(
        &writer,
        &[RecordChange::put(
            Collection::Graph,
            RecordKey::new(b"file".to_vec())?,
            vec![1],
        )],
    )?;
    store.seal(&writer, identity(2), GenerationDigestVersion::CURRENT)?;
    assert_eq!(store.publish(&writer)?.sequence, 1);
    Ok(())
}

#[test]
fn idle_memtables_allow_writes_and_publication_in_another_project() -> TestResult {
    idle_scenario(false)
}

#[test]
fn idle_memtables_allow_another_project_to_reopen() -> TestResult {
    idle_scenario(true)
}

#[derive(Clone, Default)]
struct Jobs {
    flushes: Arc<AtomicUsize>,
    compactions: Arc<AtomicUsize>,
}

impl EventListener for Jobs {
    fn on_flush_completed(&self, _: &FlushJobInfo) {
        self.flushes.fetch_add(1, Ordering::Relaxed);
    }

    fn on_compaction_completed(&self, info: &CompactionJobInfo) {
        if info.status().is_ok() {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[test]
fn large_index_waits_for_compaction_beside_an_idle_project() -> TestResult {
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let policy = StorePolicy::default();
    let idle = ProjectStore::open(a.path(), &identity(1), policy)?;
    write_and_publish(&idle)?;
    let jobs = Jobs::default();
    let active = ProjectOpening::new(b.path().to_owned(), identity(2), policy).open_with_options(
        None,
        shared_cache,
        |policy, cache| {
            let (mut options, families) = database_options(policy, cache);
            options.add_event_listener(jobs.clone());
            (options, families)
        },
    )?;
    let db = &active.inner.database;
    // Bring L0 pressure into a small generated index with earlier native
    // compaction and slowdown triggers. Keep automatic flushing enabled.
    for collection in [Collection::Graph, Collection::Search] {
        db.set_options_cf(
            &active.family(collection)?,
            &[
                ("write_buffer_size", "262144"),
                ("level0_file_num_compaction_trigger", "2"),
                ("level0_slowdown_writes_trigger", "2"),
                ("level0_stop_writes_trigger", "3"),
            ],
        )?;
    }
    let facts = scans::measurement::facts(4096);
    let expected = facts.files[4095].clone();
    scans::publish(&active, facts)?;
    let mut wait = WaitForCompactOptions::default();
    wait.set_flush(true);
    wait.set_timeout(30_000_000);
    db.wait_for_compact(&wait)?;
    assert!(jobs.flushes.load(Ordering::Relaxed) >= 3);
    assert!(jobs.compactions.load(Ordering::Relaxed) >= 2);
    assert_eq!(
        db.property_int_value(properties::BACKGROUND_ERRORS)?,
        Some(0)
    );
    let snapshot = active.current_snapshot(None)?;
    let mut budget = budget()?;
    let graph = snapshot.graph(&mut budget)?;
    assert_eq!(graph.file(&expected.file_id, &mut budget)?, Some(expected));
    assert_eq!(idle.current_snapshot(None)?.revision().sequence, 1);
    Ok(())
}

#[test]
fn minimum_budget_publishes_and_reads_a_multi_mib_sst_index() -> TestResult {
    let root = tempfile::tempdir()?;
    let policy = minimum_policy();
    let cache = block_cache(policy.cache_bytes);
    let mut table = block_table(&cache);
    // As in the existing large-index fixture, keep full keys in the SST
    // index and use small blocks to force one entry per key.
    table.set_block_size(256);
    table.set_index_shortening(0);
    let (mut options, families) = database_options_with_table(&table, &write_buffers(policy));
    options.enable_statistics();
    let stats = options.clone();
    let store = ProjectOpening::new(root.path().to_owned(), identity(7), policy)
        .open_with_options(
            None,
            |_| Ok(Arc::new(cache.clone())),
            |_, _| (options, families),
        )?;
    let writer = store.begin_revision(
        GenerationId::from_uuid_v8([1; 16]),
        identity(1),
        Duration::from_secs(30),
    )?;
    let rows = (0..8192)
        .map(|ordinal| {
            Ok(RecordChange::put(
                Collection::Graph,
                RecordKey::new(large_index_key(ordinal))?,
                ordinal.to_be_bytes().to_vec(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    store.stage(&writer, &rows)?;
    let db = &store.inner.database;
    db.flush_cf(&store.family(Collection::Graph)?)?;
    store.seal(&writer, identity(2), GenerationDigestVersion::CURRENT)?;
    assert_eq!(store.publish(&writer)?.sequence, 1);
    let snapshot = store.current_snapshot(None)?;
    for ordinal in [0, 4096, 8191] {
        let key = RecordKey::new(large_index_key(ordinal))?;
        assert_eq!(
            snapshot.get(Collection::Graph, &key, &mut budget()?)?,
            Some(ordinal.to_be_bytes().to_vec())
        );
    }
    assert!(stats.get_ticker_count(Ticker::BlockCacheIndexBytesInsert) > 2 * 1_048_576);
    assert_eq!(
        db.property_int_value(properties::BACKGROUND_ERRORS)?,
        Some(0)
    );
    Ok(())
}

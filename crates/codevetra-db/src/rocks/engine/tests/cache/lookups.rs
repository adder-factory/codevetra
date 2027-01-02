//! Each policy runs alone so that neither the allocator nor the block cache
//! retains a previous measurement. Keep all twelve primaries open throughout.
use super::super::{
    ProjectOpening, ProjectStore, ReadBudget, StorePolicy, TestResult, block_cache, block_table,
    database_options, database_options_with_table, identity, scans, shared_cache,
};
use super::{MIB, idle::resident_kib};
use rocksdb::{Cache, Options, WaitForCompactOptions, WriteBufferManager, statistics::Ticker};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const PROJECTS: u8 = 12;
// The 4,096-file idle fixture fits entirely in memtables. Use a graph
// large enough for automatic flushing to leave SSTs and an active tail.
const FILES: u32 = 8192;
const READERS: usize = 4;

#[derive(Debug, Clone, Copy)]
enum Design {
    SharedCharged,
    SharedSeparate,
    PrivateCharged,
}

struct Project {
    store: ProjectStore,
    stats: Options,
    cache: Arc<Cache>,
    _root: tempfile::TempDir,
}

impl Design {
    fn publish(self, id: u8) -> TestResult<Project> {
        let root = tempfile::tempdir()?;
        let policy = StorePolicy::default();
        assert_eq!(policy.cache_bytes, 64 * MIB);
        let cache = match self {
            Self::PrivateCharged => Arc::new(block_cache(policy.cache_bytes)),
            Self::SharedCharged | Self::SharedSeparate => shared_cache(policy)?,
        };
        let (mut options, families) = match self {
            Self::SharedSeparate => database_options(policy, &cache),
            Self::SharedCharged | Self::PrivateCharged => {
                let buffers = WriteBufferManager::new_write_buffer_manager_with_cache(
                    policy.memtable_bytes,
                    true,
                    cache.as_ref().clone(),
                );
                database_options_with_table(&block_table(&cache), &buffers)
            }
        };
        options.enable_statistics();
        let stats = options.clone();
        let store = ProjectOpening::new(root.path().to_owned(), identity(id), policy)
            .open_with_options(None, |_| Ok(Arc::clone(&cache)), |_, _| (options, families))?;
        scans::publish(&store, scans::measurement::facts(FILES))?;
        // Finish only work already scheduled during publication. Do not
        // flush the remaining memtables or reopen the store.
        let mut wait = WaitForCompactOptions::default();
        wait.set_flush(false);
        wait.set_timeout(30_000_000);
        store.inner.database.wait_for_compact(&wait)?;
        Ok(Project {
            store,
            stats,
            cache,
            _root: root,
        })
    }
}

fn lookup(store: &ProjectStore, by_name: bool) -> crate::rocks::Result<()> {
    const QUERY: &str = "module_0::inspect";
    let mut budget = ReadBudget::new(1_000_000, 192 * MIB, Duration::from_secs(30))?;
    let snapshot = store.current_snapshot(None)?;
    assert_eq!(snapshot.revision().sequence, 1);
    let graph = snapshot.graph(&mut budget)?;
    if by_name {
        let (rows, next) = graph.symbols_by_name(QUERY).page(None, 10, &mut budget)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].qualified_name, QUERY);
        assert!(next.is_none());
    } else {
        let (hits, _) = graph.search_code(QUERY, 10, &mut budget)?;
        assert_eq!(hits[0].qualified_name(), QUERY);
    }
    Ok(())
}

fn misses(projects: &[Project]) -> [u64; 3] {
    [
        Ticker::BlockCacheIndexMiss,
        Ticker::BlockCacheFilterMiss,
        Ticker::BlockCacheDataMiss,
    ]
    .map(|ticker| {
        projects
            .iter()
            .map(|p| p.stats.get_ticker_count(ticker))
            .sum()
    })
}

fn usage(projects: &[Project]) -> (usize, usize) {
    let mut usage = 0;
    let mut pinned = 0;
    for (index, project) in projects.iter().enumerate() {
        if index == 0 || !Arc::ptr_eq(&projects[0].cache, &project.cache) {
            usage += project.cache.get_usage();
            pinned += project.cache.get_pinned_usage();
        }
    }
    (usage, pinned)
}

async fn lookups(projects: &[Project]) -> TestResult<Duration> {
    let start = Instant::now();
    for by_name in [true, false, true, false] {
        for group in projects.chunks(READERS) {
            let readers = group.iter().map(|project| {
                let store = project.store.clone();
                tokio::task::spawn_blocking(move || lookup(&store, by_name))
            });
            for result in futures_util::future::join_all(readers).await {
                result??;
            }
        }
    }
    Ok(start.elapsed())
}

async fn peak_rss(mut finished: tokio::sync::oneshot::Receiver<()>) -> TestResult<u64> {
    let mut peak = 0;
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = &mut finished => return Ok(peak.max(resident_kib().await?)),
            _ = interval.tick() => peak = peak.max(resident_kib().await?),
        }
    }
}

async fn measure(design: Design) -> TestResult {
    let projects = (1..=PROJECTS)
        .map(|id| design.publish(id))
        .collect::<TestResult<Vec<_>>>()?;
    let mut memtables = 0;
    let mut ssts = 0;
    for project in &projects {
        let storage = project.store.storage_usage()?;
        memtables += storage.memtable_bytes;
        ssts += storage.sst_bytes;
    }
    let (initial, held) = usage(&projects);
    let before = misses(&projects);
    let (done, finished) = tokio::sync::oneshot::channel();
    let (elapsed, peak) = tokio::join!(
        async {
            let result = lookups(&projects).await;
            let _ = done.send(());
            result
        },
        peak_rss(finished)
    );
    let after = misses(&projects);
    let [index, filter, data] = std::array::from_fn(|i| after[i] - before[i]);
    let (cache, pinned) = usage(&projects);
    println!(
        "PUBLISHED_LOOKUPS design={design:?} projects={PROJECTS} files={FILES} readers={READERS} lookups=48 memtableBytes={memtables} sstBytes={ssts} initialBytes={initial} initialPinnedBytes={held} elapsedUs={} peakKiB={} cacheBytes={cache} pinnedBytes={pinned} indexMiss={index} filterMiss={filter} dataMiss={data}",
        elapsed?.as_micros(),
        peak?,
    );
    assert!(memtables > 64 * 1_048_576);
    assert!(
        ssts > 0 && data > 0,
        "lookup fixture must also exercise SST reads"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "measure shared cache with memtable reservations in a fresh process"]
async fn measure_published_lookups_shared_charged() -> TestResult {
    measure(Design::SharedCharged).await
}

#[tokio::test]
#[ignore = "measure shared cache with separate memtables in a fresh process"]
async fn measure_published_lookups_shared_separate() -> TestResult {
    measure(Design::SharedSeparate).await
}

#[tokio::test]
#[ignore = "measure independent charged caches in a fresh process"]
async fn measure_published_lookups_private_charged() -> TestResult {
    measure(Design::PrivateCharged).await
}

//! Run each case in a fresh test process so allocator and cache retention
//! from one policy cannot bias the other policy's resident set.
use super::super::{ProjectStore, StorePolicy, TestResult, family_names, identity, scans};
use std::time::{Duration, Instant};

pub(super) async fn resident_kib() -> TestResult<u64> {
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert!(output.status.success());
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

fn flush_project(store: &ProjectStore) -> TestResult {
    let db = &store.inner.database;
    let families = family_names()
        .map(|name| db.cf_handle(name).ok_or("missing family"))
        .collect::<Result<Vec<_>, _>>()?;
    let handles = families.iter().collect::<Vec<_>>();
    db.flush_cfs_opt(&handles, &rocksdb::FlushOptions::default())?;
    Ok(())
}

async fn measure(flush: bool) -> TestResult {
    let mut roots = Vec::new();
    let mut stores = Vec::new();
    let mut publication = Duration::ZERO;
    let mut flushing = Duration::ZERO;
    for project in 1..=12 {
        let root = tempfile::tempdir()?;
        let store = ProjectStore::open(root.path(), &identity(project), StorePolicy::default())?;
        let facts = scans::measurement::facts(4096);
        let start = Instant::now();
        scans::publish(&store, facts)?;
        publication += start.elapsed();
        if flush {
            let start = Instant::now();
            flush_project(&store)?;
            flushing += start.elapsed();
        }
        roots.push(root);
        stores.push(store);
    }
    let mut memtables = 0;
    for store in &stores {
        assert_eq!(store.current_snapshot(None)?.revision().sequence, 1);
        memtables += store.storage_usage()?.memtable_bytes;
    }
    let rss = resident_kib().await?;
    println!(
        "IDLE_PROJECTS projects={} flush={flush} memtableBytes={memtables} rssKiB={rss} publicationMs={} flushMs={}",
        stores.len(),
        publication.as_millis(),
        flushing.as_millis()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "measure twelve idle projects after one publication each"]
async fn measure_idle_memtables_after_publication() -> TestResult {
    measure(false).await
}

#[tokio::test]
#[ignore = "measure twelve idle projects with a synchronous flush after each publication"]
async fn measure_idle_memtables_after_flush() -> TestResult {
    measure(true).await
}

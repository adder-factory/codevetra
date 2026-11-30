use std::{error::Error, time::Duration};

use codevetra_db::{
    NativeDatabase, NativeParseCacheKeyInput,
    rocks::{AsyncProjectStore, ProjectOpening, StorageRequest, StorageRuntime, StorePolicy},
};
use codevetra_domain::{ContentDigest, NormalizedPath, SourceLanguage};

use super::*;

type TestResult = Result<(), Box<dyn Error>>;

async fn open_cache(
    runtime: &StorageRuntime,
    root: &std::path::Path,
) -> Result<NativeParseCache, Box<dyn Error>> {
    let identity = ContentDigest::from_bytes([23; 32]);
    let store = AsyncProjectStore::open(
        runtime,
        ProjectOpening::new(root.to_owned(), identity.clone(), StorePolicy::default()),
        &StorageRequest::new(Duration::from_secs(30))?,
    )
    .await?;
    Ok(NativeParseCache::from_native(NativeDatabase::new(
        store, &identity,
    )))
}

fn key(cache: &NativeParseCache, index: usize) -> Result<NativeParseCacheKey, Box<dyn Error>> {
    Ok(NativeParseCacheKey::new(NativeParseCacheKeyInput {
        project_id: cache.project_id.clone(),
        extractor_contract_digest: cache.extractor_contract_digest.clone(),
        path: NormalizedPath::parse(&format!("src/f{index}.rs"))?,
        language: SourceLanguage::Rust,
        content_hash: ContentDigest::from_bytes([4; 32]),
        source_bytes: 16,
    }))
}

/// Queue one entry directly, holding its queue bytes like `submit` does.
async fn enqueue(
    queue: &CacheWriteQueue,
    key: NativeParseCacheKey,
    payload: Vec<u8>,
) -> Result<(), Box<dyn Error>> {
    let held = Arc::clone(&queue.bytes)
        .acquire_many_owned(u32::try_from(payload.len())?)
        .await?;
    queue
        .sender
        .send(QueuedWrite {
            payload_bytes: payload.len(),
            entry: NativeParseCacheEntry::new(key, payload),
            held,
        })
        .await
        .map_err(|_| "queue closed")?;
    Ok(())
}

/// Everything already waiting is gathered into one batch, up to the batch
/// entry bound, so one cache batch and its few durable syncs cover it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_entries_are_gathered_into_bounded_batches() -> TestResult {
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(codevetra_db::rocks::WorkerPolicy::default())?;
    let cache = open_cache(&runtime, root.path()).await?;
    let (queue, mut flusher) = cache_write_queue(cache.clone());
    for index in 0..300 {
        enqueue(&queue, key(&cache, index)?, vec![1; 64]).await?;
    }
    let first = flusher.receiver.recv().await.ok_or("queue is empty")?;
    assert_eq!(flusher.gather(first).len(), CACHE_WRITE_BATCH_ENTRIES);
    let next = flusher.receiver.recv().await.ok_or("queue is empty")?;
    assert_eq!(flusher.gather(next).len(), 300 - CACHE_WRITE_BATCH_ENTRIES);
    runtime
        .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
        .await?;
    Ok(())
}

/// Every entry queued before the stage ends is written and readable, also
/// when the stage finished before the flusher drained the queue. Entries
/// offered after the flusher stopped are counted as write errors.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_entries_are_durable_and_late_entries_are_refused() -> TestResult {
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(codevetra_db::rocks::WorkerPolicy::default())?;
    let cache = open_cache(&runtime, root.path()).await?;
    let (queue, flusher) = cache_write_queue(cache.clone());
    let keys = (0..40)
        .map(|index| key(&cache, index))
        .collect::<Result<Vec<_>, _>>()?;
    for (index, key) in keys.iter().enumerate() {
        enqueue(&queue, key.clone(), vec![u8::try_from(index)?; 128]).await?;
    }
    let (finished, stage_finished) = oneshot::channel::<()>();
    drop(finished);
    let report = flusher.run(stage_finished).await;
    assert_eq!(report.writes, 40);
    assert_eq!(report.write_errors, 0);
    for (index, key) in keys.iter().enumerate() {
        let record = cache
            .database
            .load_native_parse_cache(key)
            .await?
            .ok_or("queued cache entry was not written")?;
        assert_eq!(record.payload(), vec![u8::try_from(index)?; 128].as_slice());
    }
    let snapshot = codevetra_extract::SourceSnapshot::from_bytes(
        "src/late.rs",
        b"pub fn late() {}\n",
        codevetra_extract::SourceLimits::new(1_024)?,
    )?;
    let file = codevetra_extract::NativeExtractor::new(SourceLanguage::Rust)?.extract(&snapshot)?;
    let mut late = NativeParseCacheReport::default();
    queue
        .submit(&key(&cache, 99)?, &file, &mut late)
        .await
        .map_err(|_| "late submission failed to serialize")?;
    assert_eq!(late.write_errors, 1);
    assert_eq!(late.writes, 0);
    runtime
        .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
        .await?;
    Ok(())
}

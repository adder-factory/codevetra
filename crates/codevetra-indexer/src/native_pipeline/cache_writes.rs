//! Group one parse stage's cache writes so one durable sync covers many files.
//!
//! Each parsed file used to store its own cache entry, and every store took
//! several separately synced transactions behind the project's single state
//! writer. Workers now hand serialized entries to one bounded queue, and its
//! flusher writes whatever accumulated while the previous batch was being
//! written as one cache batch. Queued and in-flight payloads share one 64 MiB
//! byte bound; the channel holds up to 512 entries, so at most about 768
//! entries are alive together with the batch being written. A full queue makes
//! workers wait instead of buffering more.
//!
//! Cache writes stay best effort: a failed batch counts its entries as write
//! errors and never fails the parse. The flusher is polled beside the stage on
//! the same task and stops after the stage ends, writing what is still queued
//! so a retried index can reuse the files already parsed.

use std::{future::Future, sync::Arc};

use codevetra_db::{
    MAX_NATIVE_PARSE_CACHE_PAYLOAD_BYTES, NativeParseCacheEntry, NativeParseCacheKey,
};
use codevetra_extract::ExtractedFile;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use super::{NativeParseCache, NativeParseCacheReport, ParseManifestFailure};

/// Entries one flush writes at most; equal to the cache's batch limit.
const CACHE_WRITE_BATCH_ENTRIES: usize = 256;
/// Payload bytes one flush gathers before writing.
const CACHE_WRITE_BATCH_BYTES: usize = 32 * 1_048_576;
/// Serialized payload bytes queued or being written, released only once their
/// batch is durable or rejected. It admits the largest cache payload on its
/// own, so every admissible entry can eventually enter.
const CACHE_WRITE_QUEUE_BYTES: usize = MAX_NATIVE_PARSE_CACHE_PAYLOAD_BYTES;
/// Entries the channel holds while waiting for a flush; the batch being
/// written holds up to [`CACHE_WRITE_BATCH_ENTRIES`] more.
const CACHE_WRITE_QUEUE_ENTRIES: usize = 2 * CACHE_WRITE_BATCH_ENTRIES;

/// One serialized entry and the queue bytes it holds until it is written.
struct QueuedWrite {
    entry: NativeParseCacheEntry,
    payload_bytes: usize,
    held: OwnedSemaphorePermit,
}

/// Worker-side handle of one parse stage's cache write queue.
#[derive(Clone)]
pub(super) struct CacheWriteQueue {
    sender: mpsc::Sender<QueuedWrite>,
    bytes: Arc<Semaphore>,
}

/// Flusher side of one parse stage's cache write queue.
pub(super) struct CacheWriteFlusher {
    cache: NativeParseCache,
    receiver: mpsc::Receiver<QueuedWrite>,
}

/// Drive `stage` and the optional flusher together on this task. The flusher
/// stops accepting entries once the stage ends and writes what is queued.
pub(super) async fn run_beside<T>(
    flusher: Option<CacheWriteFlusher>,
    stage: impl Future<Output = T>,
) -> (T, NativeParseCacheReport) {
    let (finished, stage_finished) = oneshot::channel::<()>();
    let parsing = async move {
        let result = stage.await;
        drop(finished);
        result
    };
    let flushing = async move {
        match flusher {
            Some(flusher) => flusher.run(stage_finished).await,
            None => NativeParseCacheReport::default(),
        }
    };
    tokio::join!(parsing, flushing)
}

/// A bounded queue whose flusher writes into `cache`.
pub(super) fn cache_write_queue(cache: NativeParseCache) -> (CacheWriteQueue, CacheWriteFlusher) {
    let (sender, receiver) = mpsc::channel(CACHE_WRITE_QUEUE_ENTRIES);
    (
        CacheWriteQueue {
            sender,
            bytes: Arc::new(Semaphore::new(CACHE_WRITE_QUEUE_BYTES)),
        },
        CacheWriteFlusher { cache, receiver },
    )
}

impl CacheWriteQueue {
    /// Queue one parsed file's cache entry, waiting while the queue is full.
    ///
    /// # Errors
    /// Returns the existing unclassified failure when the file cannot be
    /// serialized; an oversized payload or a stopped flusher is a write error.
    pub(super) async fn submit(
        &self,
        key: &NativeParseCacheKey,
        file: &ExtractedFile,
        metrics: &mut NativeParseCacheReport,
    ) -> Result<(), ParseManifestFailure> {
        let payload = serde_json::to_vec(file).map_err(|_| ParseManifestFailure::unclassified())?;
        if payload.len() > MAX_NATIVE_PARSE_CACHE_PAYLOAD_BYTES {
            metrics.write_errors = 1;
            return Ok(());
        }
        let Ok(permits) = u32::try_from(payload.len()) else {
            metrics.write_errors = 1;
            return Ok(());
        };
        let Ok(held) = Arc::clone(&self.bytes).acquire_many_owned(permits).await else {
            metrics.write_errors = 1;
            return Ok(());
        };
        let queued = QueuedWrite {
            payload_bytes: payload.len(),
            entry: NativeParseCacheEntry::new(key.clone(), payload),
            held,
        };
        if self.sender.send(queued).await.is_err() {
            metrics.write_errors = 1;
        }
        Ok(())
    }
}

impl CacheWriteFlusher {
    /// Write queued entries in batches until the stage has finished and the
    /// queue is drained. Returns the stage's cache write counts.
    pub(super) async fn run(mut self, finished: oneshot::Receiver<()>) -> NativeParseCacheReport {
        let mut report = NativeParseCacheReport::default();
        let mut finished = Some(finished);
        loop {
            let next = match finished.as_mut() {
                Some(stage) => tokio::select! {
                    biased;
                    queued = self.receiver.recv() => queued,
                    _ = stage => {
                        // Every worker has ended: refuse new entries and write
                        // only what is already queued.
                        finished = None;
                        self.receiver.close();
                        continue;
                    }
                },
                None => self.receiver.recv().await,
            };
            let Some(first) = next else {
                break;
            };
            let batch = self.gather(first);
            self.write(batch, &mut report).await;
        }
        report
    }

    /// The first queued entry plus whatever else is already waiting, within
    /// the batch bounds.
    fn gather(&mut self, first: QueuedWrite) -> Vec<QueuedWrite> {
        let mut bytes = first.payload_bytes;
        let mut batch = vec![first];
        while batch.len() < CACHE_WRITE_BATCH_ENTRIES && bytes < CACHE_WRITE_BATCH_BYTES {
            let Ok(queued) = self.receiver.try_recv() else {
                break;
            };
            bytes = bytes.saturating_add(queued.payload_bytes);
            batch.push(queued);
        }
        batch
    }

    async fn write(&self, batch: Vec<QueuedWrite>, report: &mut NativeParseCacheReport) {
        let count = u64::try_from(batch.len()).unwrap_or(u64::MAX);
        let (entries, held): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .map(|queued| (queued.entry, queued.held))
            .unzip();
        match self
            .cache
            .database
            .store_native_parse_cache_batch(entries)
            .await
        {
            Ok(written) => report.writes = report.writes.saturating_add(written.inserted),
            Err(_) => report.write_errors = report.write_errors.saturating_add(count),
        }
        // Queue bytes return only once the batch is durable or rejected.
        drop(held);
    }
}

#[cfg(test)]
mod tests;

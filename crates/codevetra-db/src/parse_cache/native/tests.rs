//! Deadline expiry must retain the native atomic cache-header outcome.
use super::*;
use crate::{
    NativeParseCacheKeyInput,
    rocks::{AsyncProjectStore, StorageRequest, StorageRuntime, StorePolicy, WorkerPolicy},
};
use codevetra_domain::{NormalizedPath, SourceLanguage};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_preparation_deadline_drains_native_headers_and_preserves_commit_outcome()
-> Result<(), Box<dyn std::error::Error>> {
    for after_commit in [false, true] {
        let root = tempfile::tempdir()?;
        let runtime = StorageRuntime::new(WorkerPolicy::default())?;
        let identity = ContentDigest::from_bytes([42; 32]);
        let store = AsyncProjectStore::open(
            &runtime,
            crate::rocks::ProjectOpening::new(
                root.path().to_owned(),
                identity.clone(),
                StorePolicy::default(),
            ),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
        let database = NativeDatabase::new(store, &identity);
        let key = NativeParseCacheKey::new(NativeParseCacheKeyInput {
            project_id: database.project_id().clone(),
            extractor_contract_digest: ContentDigest::from_bytes([1; 32]),
            path: NormalizedPath::parse("lib.rs")?,
            language: SourceLanguage::Rust,
            content_hash: ContentDigest::from_bytes([2; 32]),
            source_bytes: 8,
        });
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        *database
            .store
            .state_gate
            .lock()
            .map_err(|_| "gate poisoned")? = Some(crate::rocks::StateTestGate {
            write_rows: 512,
            after_commit,
            entered,
            release: released,
        });
        let writing = database.clone();
        let entry = NativeParseCacheEntry::new(key.clone(), b"complete-payload".to_vec());
        let work = tokio::spawn(async move {
            NativeDatabase::with_preparation_deadline(
                Duration::from_millis(500),
                writing.prepare_cache(vec![entry]),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let returned_early = work.is_finished();
        release.send(())?;
        let result = tokio::time::timeout(Duration::from_secs(3), work).await??;
        assert!(
            !returned_early,
            "preparation dropped an admitted native header job"
        );
        assert_eq!(
            result.is_ok(),
            after_commit,
            "actual cache commit outcome was lost: {result:?}"
        );
        let visible = database.load_native_parse_cache(&key).await?;
        assert_eq!(visible.is_some(), after_commit);
        if let Some(visible) = visible {
            assert_eq!(visible.payload(), b"complete-payload");
        }
        runtime
            .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
            .await?;
    }
    Ok(())
}

async fn open_cache_store(
    runtime: &StorageRuntime,
    root: &std::path::Path,
) -> Result<NativeDatabase, Box<dyn std::error::Error>> {
    let identity = ContentDigest::from_bytes([42; 32]);
    let store = AsyncProjectStore::open(
        runtime,
        crate::rocks::ProjectOpening::new(
            root.to_owned(),
            identity.clone(),
            StorePolicy::default(),
        ),
        &StorageRequest::new(Duration::from_secs(30))?,
    )
    .await?;
    Ok(NativeDatabase::new(store, &identity))
}

fn cache_entries(
    database: &NativeDatabase,
    payloads: &[Vec<u8>],
) -> Result<Vec<NativeParseCacheEntry>, Box<dyn std::error::Error>> {
    payloads
        .iter()
        .enumerate()
        .map(|(index, payload)| {
            let key = NativeParseCacheKey::new(NativeParseCacheKeyInput {
                project_id: database.project_id().clone(),
                extractor_contract_digest: ContentDigest::from_bytes([1; 32]),
                path: NormalizedPath::parse(&format!("src/file{index}.rs"))?,
                language: SourceLanguage::Rust,
                content_hash: ContentDigest::from_bytes([2; 32]),
                source_bytes: 8,
            });
            Ok(NativeParseCacheEntry::new(key, payload.clone()))
        })
        .collect()
}

async fn durable_writes(database: &NativeDatabase) -> Result<u64, Box<dyn std::error::Error>> {
    Ok(database
        .store
        .durable_writes(&StorageRequest::new(Duration::from_secs(30))?)
        .await?)
}

/// Chunks and markers whose rows exist under the parse-cache namespace.
async fn prepared_rows(
    database: &NativeDatabase,
) -> Result<(Vec<String>, Vec<String>), Box<dyn std::error::Error>> {
    Ok(database
        .state(
            crate::rocks::StateAccess::read_only(None),
            |transaction, budget| {
                let mut prefixes = [Vec::new(), Vec::new()];
                for (index, prefix) in [b"b/".as_slice(), b"s/".as_slice()].into_iter().enumerate()
                {
                    let scan = transaction.scan(NAMESPACE, prefix);
                    let mut cursor = None;
                    loop {
                        let page = scan.page(
                            cursor.as_ref().map(crate::rocks::RecordKey::as_bytes),
                            256,
                            budget,
                        )?;
                        for (key, _) in page.rows {
                            let text = String::from_utf8_lossy(key.as_bytes()).into_owned();
                            prefixes[index].push(text);
                        }
                        let Some(next) = page.next_after else {
                            break;
                        };
                        cursor = Some(next);
                    }
                }
                let [chunks, markers] = prefixes;
                Ok((chunks, markers))
            },
        )
        .await?)
}

/// One durable sync used to cover only one row of one file. A batch of small
/// entries now needs one preparation sync and one header sync in total, and
/// every entry still loads back intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_of_entries_shares_its_durable_syncs() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let database = open_cache_store(&runtime, root.path()).await?;
    let payloads = (0..100_u8)
        .map(|index| vec![index.wrapping_add(1); 2_048])
        .collect::<Vec<_>>();
    let entries = cache_entries(&database, &payloads)?;
    let keys = entries
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    let before = durable_writes(&database).await?;
    let report = database.store_native_parse_cache_batch(entries).await?;
    assert_eq!(report.inserted, 100);
    assert_eq!(durable_writes(&database).await? - before, 2);
    for (key, payload) in keys.iter().zip(&payloads) {
        let record = database
            .load_native_parse_cache(key)
            .await?
            .ok_or("stored cache entry is missing")?;
        assert_eq!(record.payload(), payload.as_slice());
    }
    // An entry larger than one transaction still spans several, in order.
    let mut mixed = vec![vec![7_u8; 9 * 1_048_576]];
    mixed.extend((0..4_u8).map(|index| vec![index; 512]));
    let entries = cache_entries(&database, &mixed)?
        .into_iter()
        .map(|entry| {
            let mut key = entry.key;
            key.content_hash = ContentDigest::from_bytes([3; 32]);
            NativeParseCacheEntry::new(key, entry.payload)
        })
        .collect::<Vec<_>>();
    let keys = entries
        .iter()
        .map(|entry| entry.key.clone())
        .collect::<Vec<_>>();
    database.store_native_parse_cache_batch(entries).await?;
    for (key, payload) in keys.iter().zip(&mixed) {
        let record = database
            .load_native_parse_cache(key)
            .await?
            .ok_or("stored mixed cache entry is missing")?;
        assert_eq!(record.payload(), payload.as_slice());
    }
    runtime
        .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
        .await?;
    Ok(())
}

/// A batch interrupted before its header commit, as by a crash, leaves no
/// visible entry, and every durable chunk it wrote is covered by a durable
/// marker that bounded cleanup can find. A reopened store then accepts the
/// same batch again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_batch_leaves_only_marked_invisible_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let mut payloads = (0..20_u8)
        .map(|index| vec![index.wrapping_add(9); 4_096])
        .collect::<Vec<_>>();
    payloads.push(vec![5; 9 * 1_048_576]);
    let keys = {
        let runtime = StorageRuntime::new(WorkerPolicy::default())?;
        let database = open_cache_store(&runtime, root.path()).await?;
        let entries = cache_entries(&database, &payloads)?;
        let keys = entries
            .iter()
            .map(|entry| entry.key.clone())
            .collect::<Vec<_>>();
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        *database
            .store
            .state_gate
            .lock()
            .map_err(|_| "gate poisoned")? = Some(crate::rocks::StateTestGate {
            write_rows: HEADER_COMMIT_ROWS,
            after_commit: false,
            entered,
            release: released,
        });
        let writing = database.clone();
        // Preparation needs well under a second; five seconds lets a slow
        // runner finish every marker and chunk before the gated header.
        let work = tokio::spawn(async move {
            NativeDatabase::with_preparation_deadline(
                Duration::from_secs(5),
                writing.prepare_cache(entries),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), started).await??;
        // The header commit is held past the batch's deadline, so it never runs.
        tokio::time::sleep(Duration::from_millis(5_500)).await;
        release.send(())?;
        let result = tokio::time::timeout(Duration::from_secs(10), work).await??;
        assert!(result.is_err(), "an expired header commit became visible");
        runtime
            .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
            .await?;
        keys
    };
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let database = open_cache_store(&runtime, root.path()).await?;
    for key in &keys {
        assert!(database.load_native_parse_cache(key).await?.is_none());
    }
    let (chunks, markers) = prepared_rows(&database).await?;
    assert_eq!(markers.len(), payloads.len());
    assert_eq!(chunks.len(), 20 + 3);
    for chunk in &chunks {
        let prefix = chunk
            .strip_prefix("b/")
            .and_then(|rest| rest.rsplit_once('/'))
            .map(|(prefix, _)| format!("s/{prefix}"))
            .ok_or("malformed chunk key")?;
        assert!(markers.contains(&prefix), "chunk {chunk} has no marker");
    }
    let report = database
        .store_native_parse_cache_batch(cache_entries(&database, &payloads)?)
        .await?;
    assert_eq!(report.inserted, u64::try_from(payloads.len())?);
    for (key, payload) in keys.iter().zip(&payloads) {
        let record = database
            .load_native_parse_cache(key)
            .await?
            .ok_or("re-stored cache entry is missing")?;
        assert_eq!(record.payload(), payload.as_slice());
    }
    assert_eq!(prepared_rows(&database).await?.1, Vec::<String>::new());
    runtime
        .shutdown(&StorageRequest::new(Duration::from_secs(30))?)
        .await?;
    Ok(())
}

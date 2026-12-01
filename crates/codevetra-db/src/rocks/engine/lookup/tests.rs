use super::*;
use crate::rocks::{ProjectStore, RecordChange, RocksError, StorageRequest, StorePolicy};
use codevetra_domain::{ContentDigest, GenerationDigestVersion, GenerationId};
use std::time::Duration;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn budget() -> TestResult<ReadBudget> {
    Ok(ReadBudget::new(1_000, 1_048_576, Duration::from_secs(10))?)
}

fn row(collection: Collection, key: &[u8], value: &[u8]) -> TestResult<RecordChange> {
    Ok(RecordChange::put(
        collection,
        RecordKey::new(key.to_vec())?,
        value.to_vec(),
    ))
}

fn publish(store: &ProjectStore, sequence: u8, changes: &[RecordChange]) -> TestResult {
    let writer = store.begin_revision(
        GenerationId::from_uuid_v8([sequence; 16]),
        ContentDigest::from_bytes([1; 32]),
        Duration::from_secs(30),
    )?;
    store.stage(&writer, changes)?;
    store.seal(
        &writer,
        ContentDigest::from_bytes([sequence; 32]),
        GenerationDigestVersion::V23,
    )?;
    store.publish(&writer)?;
    Ok(())
}

#[test]
fn scan_pages_continue_across_tombstones_and_unpublished_only_keys() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([7; 32]),
        StorePolicy::default(),
    )?;
    publish(
        &store,
        1,
        &[
            row(Collection::Graph, b"a", b"deleted")?,
            row(Collection::Graph, b"c", b"visible")?,
        ],
    )?;
    let failed = store.begin_revision(
        GenerationId::from_uuid_v8([2; 16]),
        ContentDigest::from_bytes([1; 32]),
        Duration::from_secs(30),
    )?;
    store.stage(&failed, &[row(Collection::Graph, b"b", b"unpublished")?])?;
    store.fail(&failed)?;
    publish(
        &store,
        3,
        &[RecordChange::delete(
            Collection::Graph,
            RecordKey::new(b"a".to_vec())?,
        )],
    )?;
    let snapshot = store.current_snapshot(None)?;
    let scan = snapshot.scan_prefix(Collection::Graph, b"");
    let mut allowance = budget()?;
    let mut cursor = None;
    for expected in [b"a", b"b"] {
        let page = scan.page(cursor.as_ref(), 1, &mut allowance)?;
        assert_eq!(page.rows.len(), 0);
        assert_eq!(
            page.next_after.as_ref().map(RecordKey::as_bytes),
            Some(expected.as_slice())
        );
        cursor = page.next_after;
    }
    let page = scan.page(cursor.as_ref(), 1, &mut allowance)?;
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].0.as_bytes(), b"c");
    assert_eq!(page.rows[0].1, b"visible");
    let final_page = scan.page(page.next_after.as_ref(), 1, &mut allowance)?;
    assert!(final_page.rows.is_empty() && final_page.next_after.is_none());
    Ok(())
}

#[test]
fn sequence_one_scan_keeps_binary_children_and_rejects_a_stored_sequence_zero() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([7; 32]),
        StorePolicy::default(),
    )?;
    let collection = Collection::Graph;
    publish(
        &store,
        1,
        &[
            row(collection, b"a", b"parent")?,
            row(collection, b"a\0b", b"child")?,
            row(collection, b"b", b"sibling")?,
        ],
    )?;
    {
        let snapshot = store.current_snapshot(None)?;
        assert_eq!(snapshot.revision().sequence, 1);
        let page = snapshot
            .scan_prefix(collection, b"")
            .page(None, 4, &mut budget()?)?;
        assert_eq!(
            page.rows
                .iter()
                .map(|(key, _)| key.as_bytes())
                .collect::<Vec<_>>(),
            [b"a".as_slice(), b"a\0b", b"b"]
        );
        assert!(page.next_after.is_none());
    }
    let key = RecordKey::new(b"a".to_vec())?;
    store
        .inner
        .database
        .put_cf(&store.family(collection)?, key.at_sequence(0), [1, 42])?;
    let snapshot = store.current_snapshot(None)?;
    let result = snapshot
        .scan_prefix(collection, b"")
        .page(None, 4, &mut budget()?);
    assert!(matches!(
        result,
        Err(RocksError::Corrupt {
            field: "record_key"
        })
    ));
    Ok(())
}

#[test]
fn interleaved_scans_reseek_the_exclusive_key_in_the_right_range() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([7; 32]),
        StorePolicy::default(),
    )?;
    publish(
        &store,
        1,
        &[
            row(Collection::Graph, b"a", b"first")?,
            row(Collection::Graph, b"a\0", b"child")?,
            row(Collection::Graph, b"b", b"last")?,
            row(Collection::Search, b"a", b"search")?,
        ],
    )?;
    let snapshot = store.current_snapshot(None)?;
    let reader = snapshot.scan_reader();
    let mut allowance = budget()?;
    let first = reader.page(Collection::Graph, b"a", None, 1, &mut allowance)?;
    let after = first.next_after.ok_or("missing cursor")?;
    assert_eq!(first.rows[0].1, b"first");
    let search = reader.page(Collection::Search, b"a", None, 1, &mut allowance)?;
    assert_eq!(search.rows[0].1, b"search");
    let last = reader.page(Collection::Graph, b"b", None, 1, &mut allowance)?;
    assert_eq!(last.rows[0].1, b"last");
    let child = reader.page(Collection::Graph, b"a", Some(&after), 1, &mut allowance)?;
    assert_eq!(child.rows[0].1, b"child");
    let repeated = reader.page(Collection::Graph, b"a", None, 1, &mut allowance)?;
    assert_eq!(repeated.rows[0].1, b"first");
    assert!(matches!(
        reader.page(Collection::Graph, b"b", Some(&after), 1, &mut allowance),
        Err(RocksError::Limit {
            resource: "scan_request"
        })
    ));
    Ok(())
}

#[test]
fn point_readers_reseek_all_collections_without_crossing_their_snapshot() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([7; 32]),
        StorePolicy::default(),
    )?;
    let mut rows = Collection::ALL
        .into_iter()
        .map(|collection| row(collection, b"a", collection.name().as_bytes()))
        .collect::<TestResult<Vec<_>>>()?;
    rows.push(row(Collection::Graph, b"a\0b", b"binary")?);
    rows.push(row(Collection::Graph, b"z", b"last")?);
    publish(&store, 1, &rows)?;
    let original = store.current_snapshot(None)?;
    let original_readers = original.point_readers();
    let failed = store.begin_revision(
        GenerationId::from_uuid_v8([2; 16]),
        ContentDigest::from_bytes([1; 32]),
        Duration::from_secs(30),
    )?;
    store.stage(&failed, &[row(Collection::Graph, b"missing", b"hidden")?])?;
    store.fail(&failed)?;
    publish(
        &store,
        3,
        &[
            row(Collection::Graph, b"a", b"new")?,
            RecordChange::delete(Collection::Graph, RecordKey::new(b"z".to_vec())?),
        ],
    )?;
    let current = store.current_snapshot(None)?;
    let readers = current.point_readers();
    for _ in 0..3 {
        for (name, expected) in [
            (b"z".as_slice(), None),
            (b"a\0b", Some(b"binary".as_slice())),
            (b"missing", None),
            (b"a\0", None),
            (b"a", Some(b"new".as_slice())),
        ] {
            assert_eq!(
                readers
                    .get(
                        Collection::Graph,
                        &RecordKey::new(name.to_vec())?,
                        &mut budget()?
                    )?
                    .as_deref(),
                expected,
            );
        }
        for collection in Collection::ALL.into_iter().rev() {
            let expected = if collection == Collection::Graph {
                b"new".as_slice()
            } else {
                collection.name().as_bytes()
            };
            assert_eq!(
                readers
                    .get(collection, &RecordKey::new(b"a".to_vec())?, &mut budget()?)?
                    .as_deref(),
                Some(expected)
            );
        }
    }
    publish(&store, 4, &[row(Collection::Graph, b"a", b"later")?])?;
    assert_eq!(
        readers
            .get(
                Collection::Graph,
                &RecordKey::new(b"a".to_vec())?,
                &mut budget()?
            )?
            .as_deref(),
        Some(b"new".as_slice())
    );
    assert_eq!(
        original_readers
            .get(
                Collection::Graph,
                &RecordKey::new(b"a".to_vec())?,
                &mut budget()?
            )?
            .as_deref(),
        Some(b"graph".as_slice())
    );
    assert_eq!(
        original_readers
            .get(
                Collection::Graph,
                &RecordKey::new(b"z".to_vec())?,
                &mut budget()?
            )?
            .as_deref(),
        Some(b"last".as_slice())
    );
    assert_eq!(readers.readers.lock().map_err(|_| "reader lock")?.len(), 4);
    Ok(())
}

#[test]
fn cached_point_readers_keep_concurrent_reads_cancellation_and_physical_bounds() -> TestResult {
    let root = tempfile::tempdir()?;
    let store = ProjectStore::open(
        root.path(),
        &ContentDigest::from_bytes([7; 32]),
        StorePolicy::default(),
    )?;
    publish(&store, 1, &[row(Collection::Graph, b"a", b"value")?])?;
    let snapshot = store.current_snapshot(None)?;
    let readers = snapshot.point_readers();
    let key = RecordKey::new(b"a".to_vec())?;
    std::thread::scope(|scope| -> TestResult {
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let readers = &readers;
            let key = &key;
            tasks.push(scope.spawn(move || -> Result<()> {
                let mut allowance = ReadBudget::new(200, 1_048_576, Duration::from_secs(10))?;
                for _ in 0..100 {
                    assert_eq!(
                        readers
                            .get(Collection::Graph, key, &mut allowance)?
                            .as_deref(),
                        Some(b"value".as_slice())
                    );
                }
                Ok(())
            }));
        }
        for task in tasks {
            task.join().map_err(|_| "point reader thread panicked")??;
        }
        Ok(())
    })?;
    let mut bytes = ReadBudget::new(10, 1, Duration::from_secs(10))?;
    assert_eq!(
        readers.get(Collection::Graph, &key, &mut bytes),
        Err(RocksError::Limit {
            resource: "read_bytes"
        })
    );
    // A missing key before 'a' still inspects and charges its physical neighbor.
    let missing = RecordKey::new(b"0".to_vec())?;
    assert_eq!(
        readers.get(Collection::Graph, &missing, &mut bytes),
        Err(RocksError::Limit {
            resource: "read_bytes"
        })
    );
    let mut rows = ReadBudget::new(1, 1_048_576, Duration::from_secs(10))?;
    assert!(readers.get(Collection::Graph, &key, &mut rows)?.is_some());
    assert_eq!(
        readers.get(Collection::Graph, &key, &mut rows),
        Err(RocksError::Limit {
            resource: "read_rows"
        })
    );
    let control = StorageRequest::new(Duration::from_secs(10))?;
    let mut cancelled = budget()?.with_control(control.clone());
    control.cancel();
    assert_eq!(
        readers.get(Collection::Graph, &key, &mut cancelled),
        Err(RocksError::Cancelled)
    );
    assert_eq!(readers.readers.lock().map_err(|_| "reader lock")?.len(), 1);
    Ok(())
}

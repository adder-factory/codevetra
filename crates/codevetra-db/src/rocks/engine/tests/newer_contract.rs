//! A store that a newer executable wrote is refused by name and left byte-identical.

use super::*;
use std::{collections::BTreeMap, fs, path::PathBuf};

const PROJECT: u8 = 9;

fn open(root: &Path) -> Result<ProjectStore> {
    ProjectStore::open(root, &identity(PROJECT), StorePolicy::default())
}

/// Leave one published generation, plus one sealed but unpublished when `interrupted`,
/// and store `contract` as the digest contract of the newest of them.
fn store_with_contract(root: &Path, interrupted: bool, contract: &str) -> TestResult {
    let store = open(root)?;
    for sequence in 1..=1 + u8::from(interrupted) {
        let writer = store.begin_revision(
            GenerationId::from_uuid_v8([sequence; 16]),
            identity(sequence),
            Duration::from_secs(30),
        )?;
        // Staging updates counters with merges, as every real index does.
        let row = RecordKey::new(vec![sequence])?;
        store.stage(
            &writer,
            &[RecordChange::put(Collection::Graph, row, vec![1])],
        )?;
        store.seal(
            &writer,
            identity(sequence),
            GenerationDigestVersion::CURRENT,
        )?;
        if sequence == 1 {
            store.publish(&writer)?;
        }
    }
    let meta = store.meta()?;
    let key = revision_key(1 + u64::from(interrupted));
    let record = store.get_meta(&key)?.ok_or("missing revision record")?;
    let mut record: serde_json::Value = serde_json::from_slice(&record)?;
    record["digest_version"] = contract.into();
    let mut batch = WriteBatch::default();
    batch.put_cf(&meta, key, serde_json::to_vec(&record)?);
    store.write(&batch)?;
    Ok(())
}

/// Every file below the project, so a changed, added or removed file is visible.
fn files(root: &Path) -> TestResult<BTreeMap<PathBuf, Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.clone(), fs::read(path)?);
            }
        }
    }
    Ok(found)
}

#[test]
fn a_store_with_a_newer_contract_is_refused_and_left_unchanged() -> TestResult {
    let contract = GenerationDigestVersion::CURRENT.database_value() + 1;
    for interrupted in [false, true] {
        let root = tempfile::tempdir()?;
        store_with_contract(root.path(), interrupted, &format!("V{contract}"))?;
        let before = files(root.path())?;
        for _attempt in 0..2 {
            let error = open(root.path()).err().ok_or("a newer store was opened")?;
            assert_eq!(error, RocksError::NewerContract { contract });
            assert_eq!(
                error.to_string(),
                format!(
                    "this project's RocksDB state was written by a newer CodeVetra \
                     (contract V{contract}); upgrade, or move this state aside and reindex"
                )
            );
            assert_eq!(files(root.path())?, before, "interrupted: {interrupted}");
        }
    }
    Ok(())
}

#[test]
fn refused_catalogs_do_not_acquire_the_process_cache() -> TestResult {
    let root = tempfile::tempdir()?;
    let requests = std::cell::Cell::new(0);
    let try_open = |creation| {
        ProjectOpening::new(
            root.path().to_owned(),
            identity(PROJECT),
            StorePolicy::default(),
        )
        .with_creation(creation)
        .open_with_options(
            None,
            |policy| {
                requests.set(requests.get() + 1);
                shared_cache(policy)
            },
            database_options,
        )
        .map(drop)
    };
    assert_eq!(
        try_open(StoreCreation::Never),
        Err(RocksError::StorageMissing)
    );
    let contract = GenerationDigestVersion::CURRENT.database_value() + 1;
    store_with_contract(root.path(), true, &format!("V{contract}"))?;
    let before = files(root.path())?;
    for creation in [StoreCreation::Never, StoreCreation::IfMissing] {
        assert_eq!(
            try_open(creation),
            Err(RocksError::NewerContract { contract })
        );
    }
    assert_eq!(files(root.path())?, before);
    assert_eq!(requests.get(), 0);
    Ok(())
}

#[test]
fn known_contracts_still_open_and_end_interrupted_work() -> TestResult {
    for contract in [
        "V1".to_owned(),
        format!("{:?}", GenerationDigestVersion::CURRENT),
    ] {
        for interrupted in [false, true] {
            let root = tempfile::tempdir()?;
            store_with_contract(root.path(), interrupted, &contract)?;
            let store = open(root.path())?;
            assert_eq!(store.current_snapshot(None)?.revision().sequence, 1);
            assert_eq!(store.optional_sequence(ACTIVE_KEY)?, None);
        }
    }
    Ok(())
}

/// Only the exact name of a later contract means "newer"; other values are damage.
#[test]
fn a_malformed_contract_is_still_reported_as_corrupt() -> TestResult {
    let next = GenerationDigestVersion::CURRENT.database_value() + 1;
    for contract in [
        String::new(),
        "V".to_owned(),
        "V0".to_owned(),
        format!("{next}"),
        format!("v{next}"),
        format!("V+{next}"),
        format!("V0{next}"),
        format!("V{next}x"),
        format!("V{}", i32::from(i16::MAX) + 1),
    ] {
        let root = tempfile::tempdir()?;
        store_with_contract(root.path(), false, &contract)?;
        let store = open(root.path())?;
        assert_eq!(
            store.current_snapshot(None).err(),
            Some(RocksError::Corrupt { field: "revision" }),
            "{contract:?}"
        );
    }
    Ok(())
}

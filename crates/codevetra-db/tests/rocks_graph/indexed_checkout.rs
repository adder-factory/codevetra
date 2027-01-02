//! The recorded Git state belongs to one generation and never describes another one.

use super::*;
use codevetra_db::{
    IndexedCheckout, NativeDatabase, StorageError,
    rocks::{AsyncProjectStore, ProjectOpening, StorageRuntime, WorkerPolicy},
};
use codevetra_domain::NormalizedPath;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

fn checkout(paths: Option<Vec<NormalizedPath>>) -> Result<IndexedCheckout, StorageError> {
    IndexedCheckout::new(COMMIT.to_owned(), paths)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_checkout_is_returned_for_its_own_generation_only() -> TestResult {
    let root = tempfile::tempdir()?;
    let runtime = StorageRuntime::new(WorkerPolicy::default())?;
    let store = AsyncProjectStore::open(
        &runtime,
        ProjectOpening::new(root.path().to_owned(), digest(1), StorePolicy::default()),
        &request()?,
    )
    .await?;
    let publish = async |sequence| -> TestResult {
        let graph = input(sequence, facts(1, Vec::new())?)?;
        store.with_request(&request()?).publish_graph(graph).await?;
        Ok(())
    };
    let database = NativeDatabase::new(store.clone(), &digest(1));
    publish(1).await?;
    assert_eq!(database.indexed_checkout(&generation(1)).await?, None);

    let changed = vec![NormalizedPath::parse("src/lib.rs")?];
    database
        .record_indexed_checkout(&generation(1), checkout(Some(changed.clone()))?)
        .await?;
    let recorded = database
        .indexed_checkout(&generation(1))
        .await?
        .ok_or("the checkout was not recorded")?;
    assert_eq!(recorded.commit(), COMMIT);
    assert_eq!(recorded.changed_paths(), Some(changed.as_slice()));
    assert_eq!(
        database
            .generation_file_hashes(
                &generation(1),
                vec![FileId::from_uuid_v8([9; 16]), FileId::from_uuid_v8([1; 16])],
            )
            .await?,
        [None, Some(digest(3))]
    );

    // A later generation starts without a record, and the earlier one is not read again.
    publish(2).await?;
    assert_eq!(database.indexed_checkout(&generation(2)).await?, None);
    assert!(matches!(
        database.indexed_checkout(&generation(1)).await,
        Err(StorageError::CurrentGenerationChanged)
    ));
    assert!(matches!(
        database
            .record_indexed_checkout(&generation(1), checkout(None)?)
            .await,
        Err(StorageError::CurrentGenerationChanged)
    ));

    // Too many path names to store leave the commit known and the paths unknown.
    let paths = (0..2_000)
        .map(|index| NormalizedPath::parse(&format!("{}{index}.rs", "directory/".repeat(20))))
        .collect::<Result<Vec<_>, _>>()?;
    database
        .record_indexed_checkout(&generation(2), checkout(Some(paths))?)
        .await?;
    let recorded = database
        .indexed_checkout(&generation(2))
        .await?
        .ok_or("the oversized checkout was not recorded")?;
    assert_eq!(recorded.commit(), COMMIT);
    assert_eq!(recorded.changed_paths(), None);
    runtime.shutdown(&request()?).await?;
    Ok(())
}

#[test]
fn only_a_full_commit_name_describes_a_checkout() {
    for text in ["", "HEAD", "0123456", &COMMIT[1..], &"g".repeat(40)] {
        assert!(
            IndexedCheckout::new(text.to_owned(), None).is_err(),
            "{text}"
        );
    }
    assert!(IndexedCheckout::new("a".repeat(64), None).is_ok());
}

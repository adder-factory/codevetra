//! A real owner pauses after input capture to prove cross-stage fences and cancellation.

use super::*;
use crate::{
    GenerationFacts, GenerationValidationLimits,
    rocks::{
        AsyncProjectStore, GraphBase, GraphPolicy, GraphRevision, StorageRequest, StorageRuntime,
        StorePolicy, WorkerPolicy,
    },
    validate_generation_facts,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    _root: tempfile::TempDir,
    runtime: StorageRuntime,
    database: NativeDatabase,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        // Hold the captured-input job while admitting a second full native
        // operation; this test needs two concurrent reservation credits.
        let runtime = StorageRuntime::new(WorkerPolicy {
            pending_bytes: 512 * 1_048_576,
            ..WorkerPolicy::default()
        })?;
        let identity = ContentDigest::from_bytes([1; 32]);
        let store = AsyncProjectStore::open(
            &runtime,
            crate::rocks::ProjectOpening::new(
                root.path().to_owned(),
                identity.clone(),
                StorePolicy::default(),
            ),
            &request()?,
        )
        .await?;
        let fixture = Self {
            _root: root,
            runtime,
            database: NativeDatabase::new(store, &identity),
        };
        fixture.publish(1).await?;
        fixture
            .database
            .refresh_current_structural_findings(
                fixture.database.project_id(),
                Duration::from_secs(30),
            )
            .await?;
        Ok(fixture)
    }

    async fn publish(&self, number: u8) -> TestResult {
        self.publish_files(number, &[]).await
    }

    async fn publish_files(&self, number: u8, paths: &[u8]) -> TestResult {
        let files = paths
            .iter()
            .map(|&id| crate::FileInput {
                file_id: codevetra_domain::FileId::from_uuid_v8([id; 16]),
                normalized_path: format!("{}.rs", char::from(id)),
                language: "rust".into(),
                content_hash: ContentDigest::from_bytes([id; 32]),
                byte_size: 20,
                parse_status: codevetra_domain::FileParseStatus::Parsed,
            })
            .collect();
        let facts = validate_generation_facts(
            GenerationFacts {
                files,
                ..GenerationFacts::default()
            },
            GenerationValidationLimits::new(1_048_576, 4 * 1_048_576)?,
            || false,
        )?
        .0;
        let input = crate::rocks::GraphPreparation::new(
            GraphRevision {
                generation_id: GenerationId::from_uuid_v8([number; 16]),
                source_revision: ContentDigest::from_bytes([number; 32]),
                base: if number == 1 {
                    GraphBase::Empty
                } else {
                    GraphBase::Current(GenerationId::from_uuid_v8([number - 1; 16]))
                },
            },
            GraphPolicy::default(),
            &request()?,
        )
        .resident(facts)?;
        {
            let request_bound_input = input;
            self.database
                .store
                .with_request(&request()?)
                .publish_graph(request_bound_input)
                .await
        }?;
        Ok(())
    }

    async fn head(&self) -> TestResult<Option<Vec<u8>>> {
        Ok(self
            .database
            .state(
                crate::rocks::StateAccess::read_only(None),
                |transaction, budget| {
                    transaction.get(
                        StateNamespace::Derived,
                        b"dataset/h/structural-findings",
                        budget,
                    )
                },
            )
            .await?)
    }

    async fn write_history(&self, bytes: Vec<u8>) -> TestResult {
        self.database
            .state(
                crate::rocks::StateAccess::write(None, 1024, 1),
                move |transaction, _| {
                    transaction.put(StateNamespace::Metadata, b"source_publications", bytes)
                },
            )
            .await?;
        Ok(())
    }

    async fn historical(&self, number: u8) -> TestResult<crate::SupersededFindings> {
        let generation = GenerationId::from_uuid_v8([number; 16]);
        self.database
            .latest_finding_page(self.database.project_id(), &generation, None, &[])
            .await?
            .and_then(|page| page.superseded)
            .ok_or_else(|| "missing saved findings".into())
    }

    fn pause_after_capture(
        &self,
    ) -> TestResult<(
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    )> {
        self.pause_after_job(0)
    }

    fn pause_after_job(
        &self,
        write_rows: u32,
    ) -> TestResult<(
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    )> {
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        *self
            .database
            .store
            .state_gate
            .lock()
            .map_err(|_| "gate poisoned")? = Some(crate::rocks::StateTestGate {
            write_rows,
            after_commit: true,
            entered,
            release: released,
        });
        Ok((started, release))
    }
}

fn request() -> TestResult<StorageRequest> {
    Ok(StorageRequest::new(Duration::from_secs(30))?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn publication_history_gap_keeps_the_count_and_marks_later_paths_partial() -> TestResult {
    let fixture = Fixture::new().await?;
    let saved = fixture
        .database
        .state(
            crate::rocks::StateAccess::read_only(None),
            |transaction, budget| {
                transaction.get(StateNamespace::Metadata, b"source_publications", budget)
            },
        )
        .await?
        .ok_or("missing first publication")?;
    fixture.publish_files(2, b"b").await?;
    // An older writer published b.rs without touching the advisory record.
    fixture.write_history(saved).await?;
    assert!(fixture.historical(2).await?.changed_files_truncated);
    fixture.publish_files(3, b"bc").await?;
    fixture.publish_files(4, b"bcd").await?;
    let historical = fixture.historical(4).await?;
    assert!(historical.changed_files_truncated);
    assert_eq!(
        serde_json::to_value(historical.changed_files)?,
        serde_json::json!(["c.rs", "d.rs"])
    );
    let count = fixture
        .database
        .state(
            crate::rocks::StateAccess::read_only(None),
            |transaction, budget| Ok(transaction.publications(budget)?.count),
        )
        .await?;
    assert_eq!(count, 3);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_publication_record_preserves_current_and_historical_reads() -> TestResult {
    let fixture = Fixture::new().await?;
    let database = &fixture.database;
    fixture.write_history(b"unknown encoding".to_vec()).await?;
    assert!(
        database
            .cached_current_structural_finding_stats(database.project_id())
            .await?
            .is_some()
    );
    fixture.write_history(b"{}".to_vec()).await?;
    fixture.publish_files(2, b"b").await?;
    fixture.write_history(b"unknown encoding".to_vec()).await?;
    let saved = fixture.historical(2).await?;
    assert!(saved.changed_files_truncated);
    assert_eq!(saved.changed_files, Vec::new());
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_publication_record_cannot_block_a_graph_commit() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.write_history(b"unknown encoding".to_vec()).await?;
    fixture.publish_files(2, b"b").await?;
    fixture.publish_files(3, b"bc").await?;
    let saved = fixture.historical(3).await?;
    assert!(saved.changed_files_truncated);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_biomarker_refresh_retries_an_epoch_change_before_commit() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.publish(2).await?;
    let database = &fixture.database;
    let id = database.project_id();
    // The two-row staging transaction precedes the guarded head replacement.
    let (started, release) = fixture.pause_after_job(2)?;
    let embed = async {
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        database
            .state(
                crate::rocks::StateAccess::write(None, 64, 1),
                |transaction, _| {
                    transaction.put(StateNamespace::Metadata, b"vector_epoch", encode(&1_u64)?)
                },
            )
            .await?;
        release.send(())?;
        TestResult::Ok(())
    };
    let (refresh, changed) = tokio::join!(
        database.refresh_current_structural_findings(id, Duration::from_secs(30)),
        embed
    );
    changed?;
    assert_eq!(serde_json::to_value(refresh?)?, "recomputedAfterRetry");
    assert!(
        database
            .cached_current_structural_finding_stats(id)
            .await?
            .is_some()
    );
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_biomarker_refresh_reports_already_running() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.publish(2).await?;
    let database = &fixture.database;
    let active = prepare(database, Duration::from_secs(30))
        .await?
        .ok_or("missing admission")?;
    let refresh = database
        .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
        .await?;
    assert_eq!(serde_json::to_value(refresh)?, "alreadyRunning");
    drop(active);
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_analysis_rejects_changed_source_or_auxiliary_inputs_without_replacing_the_head()
-> TestResult {
    for change_source in [false, true] {
        let fixture = Fixture::new().await?;
        let before = fixture.head().await?;
        assert!(before.is_some());
        let (started, release) = fixture.pause_after_capture()?;
        let database = fixture.database.clone();
        let work = tokio::spawn(async move {
            prepare(&database, Duration::from_secs(30))
                .await
                .map(|prepared| prepared.is_some())
        });
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        if change_source {
            fixture.publish(2).await?;
        } else {
            fixture
                .database
                .state(
                    crate::rocks::StateAccess::write(None, 64, 1),
                    |transaction, _| {
                        transaction.put(
                            StateNamespace::Metadata,
                            b"coverage_epoch",
                            encode(&1_u64)?,
                        )
                    },
                )
                .await?;
        }
        release.send(())?;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(3), work).await??,
            Err(StorageError::CurrentGenerationChanged)
        ));
        assert_eq!(fixture.head().await?, before);
        fixture.runtime.shutdown(&request()?).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_analysis_retains_cancelled_work_and_cannot_renew_its_deadline() -> TestResult {
    for expire in [false, true] {
        let fixture = Fixture::new().await?;
        let before = fixture.head().await?;
        let (started, release) = fixture.pause_after_capture()?;
        let control = StorageRequest::new(if expire {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(30)
        })?;
        let inherited = control.clone();
        let database = fixture.database.clone();
        let work = tokio::spawn(async move {
            NativeDatabase::with_request(inherited, prepare(&database, Duration::from_secs(30)))
                .await
                .map(|prepared| prepared.is_some())
        });
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        if expire {
            tokio::time::sleep(Duration::from_millis(600)).await;
        } else {
            control.cancel();
        }
        let returned_early = work.is_finished();
        release.send(())?;
        assert!(!returned_early, "an admitted storage stage was abandoned");
        assert!(
            tokio::time::timeout(Duration::from_secs(3), work)
                .await??
                .is_err()
        );
        assert_eq!(fixture.head().await?, before);
        fixture.runtime.shutdown(&request()?).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prepared_inventory_holds_one_admission_until_consumed() -> TestResult {
    let fixture = Fixture::new().await?;
    let prepared = prepare(&fixture.database, Duration::from_secs(30))
        .await?
        .ok_or("missing inventory")?;
    assert!(matches!(
        prepare(&fixture.database.clone(), Duration::from_secs(30)).await,
        Err(StorageError::NativeCapacityExceeded {
            resource: "finding_computation"
        })
    ));
    drop(prepared);
    assert!(
        prepare(&fixture.database, Duration::from_secs(30))
            .await?
            .is_some()
    );
    fixture.runtime.shutdown(&request()?).await?;
    Ok(())
}

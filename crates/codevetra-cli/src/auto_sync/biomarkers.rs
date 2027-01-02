//! A single detector computation follows committed graphs. A watch channel
//! retains only the latest publication while an interrupted run drains.
use super::AutoSyncState;
use codevetra_agent::BiomarkerPublication;
use codevetra_db::{NativeDatabase, StorageError, StructuralFindingRefresh, rocks::StorageRequest};
use serde::Serialize;
use std::{mem::DropGuard, sync::RwLock, time::Duration};
use tokio::sync::watch;

const TIMEOUT: Duration =
    Duration::from_millis(crate::mcp_handler::ADMIN_BIOMARKER_REFRESH_DEFAULT_TIMEOUT_MS);
const QUIET_WINDOW: Duration = Duration::from_secs(2);

pub(crate) struct Subscription {
    pub database: NativeDatabase,
    pub updates: watch::Receiver<Option<BiomarkerPublication>>,
}

#[derive(Default)]
pub(super) struct Refreshes(RwLock<RefreshStatus>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RefreshStatus {
    pub biomarker_refreshes: u64,
    pub biomarker_refresh_retries: u64,
    pub biomarker_refresh_already_running: u64,
    pub biomarker_refresh_failures: u64,
    pub biomarker_refresh_cancellations: u64,
    pub last_biomarker_error_class: Option<&'static str>,
}

type Outcome = Result<Option<StructuralFindingRefresh>, StorageError>;

impl Refreshes {
    pub(super) fn status(&self) -> RefreshStatus {
        self.0
            .read()
            .map_or_else(|_| RefreshStatus::default(), |status| *status)
    }

    fn record(&self, result: &Outcome, cancelled: bool) -> Option<super::AutoSyncFailureEvent> {
        let mut status = self.0.write().ok()?;
        match result {
            Ok(Some(
                StructuralFindingRefresh::Recomputed
                | StructuralFindingRefresh::RecomputedAfterRetry,
            )) => {
                status.biomarker_refreshes = status.biomarker_refreshes.saturating_add(1);
                if matches!(
                    result,
                    Ok(Some(StructuralFindingRefresh::RecomputedAfterRetry))
                ) {
                    status.biomarker_refresh_retries =
                        status.biomarker_refresh_retries.saturating_add(1);
                }
            }
            Ok(Some(StructuralFindingRefresh::AlreadyRunning)) => {
                status.biomarker_refresh_already_running =
                    status.biomarker_refresh_already_running.saturating_add(1);
            }
            Err(_) if cancelled => {
                status.biomarker_refresh_cancellations =
                    status.biomarker_refresh_cancellations.saturating_add(1);
            }
            Err(error) => {
                let event = super::AutoSyncFailureEvent::new(
                    &codevetra_agent::ProjectError::status_read_error(error),
                    "biomarker_refresh_failed",
                    "biomarkers",
                    super::unix_millis(),
                );
                status.last_biomarker_error_class = Some(event.error_class);
                status.biomarker_refresh_failures =
                    status.biomarker_refresh_failures.saturating_add(1);
                return Some(event);
            }
            Ok(_) => {}
        }
        None
    }
}

pub(super) async fn follow(
    source: Option<Subscription>,
    state: &AutoSyncState,
    mut stop: watch::Receiver<bool>,
) {
    let Some(mut source) = source else {
        let _ = stop.changed().await;
        return;
    };
    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            update = source.updates.changed() => if update.is_err() { break; },
        }
        let Some(BiomarkerPublication {
            generation,
            policy: Some(policy),
        }) = source.updates.borrow_and_update().clone()
        else {
            continue;
        };
        // Only the clone consumes a wake-up while waiting or draining.
        // The original receiver still owns the follow-up.
        let mut newer = source.updates.clone();
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            _ = newer.changed() => continue,
            () = settled(state) => {}
        }
        let _work = state
            .watch_policy
            .as_ref()
            .map(crate::watch_policy::WatchPolicy::working);
        let (outcome, cancelled) = match NativeDatabase::operation_control(TIMEOUT) {
            Ok(request) => {
                let work = refresh(
                    &source.database,
                    generation,
                    policy,
                    request.clone(),
                    stop.clone(),
                );
                run(work, request, &mut newer, &mut stop).await
            }
            Err(error) => (Err(error), false),
        };
        if let Some(event) = state.biomarkers.record(&outcome, cancelled) {
            crate::watch_policy::warn(state.watch_policy.as_ref(), "biomarker_failure", &event)
                .await;
        }
    }
}

async fn settled(state: &AutoSyncState) {
    tokio::time::sleep(QUIET_WINDOW).await;
    state.embedding.settled().await;
}

async fn refresh(
    database: &NativeDatabase,
    generation: codevetra_domain::GenerationId,
    policy: codevetra_config::BiomarkerRefreshPolicy,
    request: StorageRequest,
    stop: watch::Receiver<bool>,
) -> Outcome {
    let _slot = codevetra_agent::acquire_host_index_slot(&request, &stop)
        .await
        .map_err(|error| match error {
            codevetra_db::rocks::RocksError::Limit {
                resource: "operation_deadline",
            } => StorageError::StatementTimeout {
                operation: "host_index_admission",
            },
            _ => StorageError::DatabaseOperation {
                operation: "host_index_admission",
            },
        })?;
    NativeDatabase::with_request(
        request,
        database.refresh_findings_after_publication(generation, policy, TIMEOUT),
    )
    .await
}

async fn run(
    work: impl Future<Output = Outcome>,
    request: StorageRequest,
    updates: &mut watch::Receiver<Option<BiomarkerPublication>>,
    stop: &mut watch::Receiver<bool>,
) -> (Outcome, bool) {
    let guard = DropGuard::new(request, |request| request.cancel());
    tokio::pin!(work);
    let cancelled = tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = updates.changed() => true,
        result = &mut work => return (result, false),
        () = tokio::time::sleep(TIMEOUT) => false,
    };
    drop(guard);
    (work.await, cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use codevetra_agent::{RocksIndexOptions, RocksProjectRuntime};
    use codevetra_db::rocks::RocksError;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[tokio::test(start_paused = true)]
    async fn biomarker_quiet_window_waits_for_sync_and_queued_embeddings() -> TestResult {
        let state = AutoSyncState::default();
        let quiet = settled(&state);
        tokio::pin!(quiet);
        assert!(
            tokio::time::timeout(Duration::from_millis(1999), &mut quiet)
                .await
                .is_err()
        );
        state.embedding.synchronizing(true);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut quiet)
                .await
                .is_err()
        );
        state.embedding.request();
        state.embedding.synchronizing(false);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut quiet)
                .await
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(3), settled(&AutoSyncState::default())).await?;
        Ok(())
    }

    async fn opted_in_publication(
        root: &std::path::Path,
    ) -> Result<
        (std::sync::Arc<RocksProjectRuntime>, BiomarkerPublication),
        Box<dyn std::error::Error>,
    > {
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let runtime = RocksProjectRuntime::open(root, &request).await?;
        std::fs::write(
            root.join(".codevetra/config.json"),
            r#"{"biomarkerAutoRefresh":{"publications":1}}"#,
        )?;
        let mut updates = runtime.biomarker_publications();
        runtime
            .index(RocksIndexOptions::default(), &request)
            .await?;
        let publication = updates
            .borrow_and_update()
            .clone()
            .ok_or("missing publication")?;
        Ok((runtime, publication))
    }

    #[derive(Default)]
    struct Waiting(tokio::sync::Notify);

    impl codevetra_agent::NativeIndexObserver for Waiting {
        fn observe(
            &self,
            phase: codevetra_agent::NativeIndexPhase,
        ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            if phase == codevetra_agent::NativeIndexPhase::Waiting {
                self.0.notify_one();
            }
            Box::pin(std::future::ready(()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn automatic_biomarkers_wait_for_host_index_capacity_and_drain_on_shutdown() -> TestResult
    {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("engine.rs"), "pub fn main() {}")?;
        let (runtime, publication) = opted_in_publication(root.path()).await?;
        let database = runtime.database();
        let policy = publication.policy.ok_or("missing policy")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let (stop, mut shutdown) = watch::channel(false);
        let mut slots = Vec::new();
        for _ in 0..codevetra_agent::host_index_slots() {
            slots.push(codevetra_agent::acquire_host_index_slot(&request, &shutdown).await?);
        }
        let waiting = std::sync::Arc::new(Waiting::default());
        let work = codevetra_agent::with_index_host(
            Some(waiting.clone()),
            None,
            refresh(
                database,
                publication.generation,
                policy,
                request.clone(),
                shutdown.clone(),
            ),
        );
        let (_publish, mut updates) = watch::channel(None);
        let (outcome, cancelled) = tokio::time::timeout(Duration::from_secs(5), async {
            let run = run(work, request, &mut updates, &mut shutdown);
            tokio::pin!(run);
            tokio::select! {
                result = &mut run => result,
                () = waiting.0.notified() => {
                    stop.send_replace(true);
                    run.await
                }
            }
        })
        .await?;
        drop(slots);
        assert!(
            cancelled,
            "detectors bypassed the occupied host slots: {outcome:?}"
        );
        assert!(outcome.is_err());
        assert!(
            database
                .cached_current_structural_finding_stats(database.project_id())
                .await?
                .is_none()
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "isolated process RSS measurement for one automatic detector refresh"]
    async fn measure_automatic_biomarker_refresh() -> TestResult {
        use crate::watch_policy::resident_kib;
        use std::fmt::Write as _;
        let root = tempfile::tempdir()?;
        for file in 0..64 {
            let mut source = String::new();
            for item in 0..64 {
                writeln!(
                    source,
                    "pub fn calculate_{file}_{item}(n: u32) -> u32 {{ n.saturating_add({item}) }}"
                )?;
            }
            std::fs::write(root.path().join(format!("module_{file}.rs")), source)?;
        }
        let (runtime, publication) = opted_in_publication(root.path()).await?;
        let database = runtime.database();
        let request = NativeDatabase::operation_control(TIMEOUT)?;
        let (_stop, shutdown) = watch::channel(false);
        let work = refresh(
            database,
            publication.generation,
            publication.policy.ok_or("missing policy")?,
            request,
            shutdown,
        );
        tokio::pin!(work);
        let before = resident_kib().await.ok_or("RSS unavailable")?;
        let mut peak = before;
        let start = std::time::Instant::now();
        let mut samples = 0;
        let result = loop {
            tokio::select! {
                outcome = &mut work => break outcome?,
                () = tokio::time::sleep(Duration::from_millis(10)) => {
                    peak = peak.max(resident_kib().await.ok_or("RSS unavailable")?);
                    samples += 1;
                }
            }
        };
        let elapsed = start.elapsed();
        peak = peak.max(resident_kib().await.ok_or("RSS unavailable")?);
        assert_eq!(result, Some(StructuralFindingRefresh::Recomputed));
        let stats = database
            .cached_current_structural_finding_stats(database.project_id())
            .await?
            .ok_or("missing detector run")?;
        eprintln!(
            "automatic refresh symbols={} before_kib={before} peak_kib={peak} elapsed_ms={} samples={samples}",
            stats.analyzed_symbols(),
            elapsed.as_millis()
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refresh_threshold_uses_publications_since_manual_refresh_and_skips_noops() -> TestResult
    {
        let root = tempfile::tempdir()?;
        let file = root.path().join("engine.rs");
        std::fs::write(&file, "pub fn original() {}")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let runtime = RocksProjectRuntime::open(root.path(), &request).await?;
        let mut updates = runtime.biomarker_publications();
        runtime
            .index(RocksIndexOptions::default(), &request)
            .await?;
        assert!(
            updates
                .borrow_and_update()
                .as_ref()
                .is_some_and(|p| p.policy.is_none())
        );
        let database = runtime.database();
        database
            .refresh_current_structural_findings(database.project_id(), Duration::from_secs(30))
            .await?;
        std::fs::write(
            root.path().join(".codevetra/config.json"),
            r#"{"biomarkerAutoRefresh":{"publications":2}}"#,
        )?;
        std::fs::write(&file, "pub fn first() {}")?;
        runtime
            .index(RocksIndexOptions::default(), &request)
            .await?;
        let first = updates
            .borrow_and_update()
            .clone()
            .ok_or("missing first edit")?;
        let policy = first.policy.ok_or("missing detector policy")?;
        assert_eq!(
            database
                .refresh_findings_after_publication(
                    first.generation.clone(),
                    policy,
                    Duration::from_secs(30)
                )
                .await?,
            None
        );
        assert!(
            runtime
                .index(RocksIndexOptions::default(), &request)
                .await?
                .unchanged
        );
        assert!(!updates.has_changed()?);
        std::fs::write(file, "pub fn second() {}")?;
        runtime
            .index(RocksIndexOptions::default(), &request)
            .await?;
        assert!(matches!(
            database
                .refresh_findings_after_publication(
                    first.generation,
                    policy,
                    Duration::from_secs(30)
                )
                .await,
            Err(StorageError::CurrentGenerationChanged)
        ));
        let state = AutoSyncState::default();
        let (stop, receiver) = watch::channel(false);
        let follow = follow(
            Some(Subscription {
                database: database.clone(),
                updates,
            }),
            &state,
            receiver,
        );
        let observe = async {
            while state.biomarkers.status().biomarker_refreshes == 0 {
                tokio::task::yield_now().await;
            }
            stop.send_replace(true);
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(follow, observe)
        })
        .await?;
        assert_eq!(state.biomarkers.status().biomarker_refreshes, 1);
        assert_eq!(state.biomarkers.status().biomarker_refresh_failures, 0);
        assert!(
            database
                .cached_current_structural_finding_stats(database.project_id())
                .await?
                .is_some()
        );
        runtime.shutdown().await?;
        Ok(())
    }

    #[test]
    fn biomarker_overlap_and_retried_inputs_are_distinct_from_cancellation() {
        let refreshes = Refreshes::default();
        for outcome in [
            StructuralFindingRefresh::AlreadyRunning,
            StructuralFindingRefresh::RecomputedAfterRetry,
        ] {
            assert!(refreshes.record(&Ok(Some(outcome)), false).is_none());
        }
        assert!(
            refreshes
                .record(&Err(StorageError::CurrentGenerationChanged), false)
                .is_some()
        );
        let status = refreshes.status();
        assert_eq!(status.biomarker_refresh_cancellations, 0);
        assert_eq!(status.biomarker_refresh_failures, 1);
        assert_eq!(status.biomarker_refreshes, 1);
        assert_eq!(status.biomarker_refresh_retries, 1);
        assert_eq!(status.biomarker_refresh_already_running, 1);
    }

    #[test]
    fn detector_capacity_failure_is_independent_of_publication_cancellation() -> TestResult {
        let refreshes = Refreshes::default();
        let event = refreshes
            .record(
                &Err(StorageError::NativeCapacityExceeded {
                    resource: "read_rows",
                }),
                false,
            )
            .ok_or("missing capacity warning")?;
        assert_eq!(event.error_class, "native_capacity_exceeded");
        assert!(
            refreshes
                .record(&Err(StorageError::CurrentGenerationChanged), true)
                .is_none()
        );
        let status = refreshes.status();
        assert_eq!(status.biomarker_refresh_cancellations, 1);
        assert_eq!(status.biomarker_refresh_failures, 1);
        assert_eq!(status.last_biomarker_error_class, Some(event.error_class));
        Ok(())
    }

    #[tokio::test]
    async fn next_publication_cancels_and_drains_the_admitted_refresh() -> TestResult {
        let (publish, mut updates) = watch::channel(None);
        let (_stop, mut stop) = watch::channel(false);
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let admitted = request.clone();
        let work = async move {
            publish.send_replace(None);
            assert_eq!(admitted.stopped().await, RocksError::Cancelled);
            Err(StorageError::CurrentGenerationChanged)
        };
        let (result, cancelled) = tokio::time::timeout(
            Duration::from_secs(5),
            run(work, request, &mut updates, &mut stop),
        )
        .await?;
        assert!(cancelled);
        assert_eq!(result, Err(StorageError::CurrentGenerationChanged));
        Ok(())
    }
}

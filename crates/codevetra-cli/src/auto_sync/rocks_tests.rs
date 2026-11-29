use super::*;
use codevetra_agent::{RocksIndexOptions, RocksProjectRuntime, RocksQuery};
use codevetra_db::rocks::StorageRequest;

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn wait_for_name(runtime: &Arc<RocksProjectRuntime>, name: &str) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let request = StorageRequest::new(Duration::from_secs(5))?;
            if let Ok(result) = runtime
                .query(
                    RocksQuery::Name {
                        query: name.to_owned(),
                        limit: 5,
                    },
                    false,
                    &request,
                )
                .await
                && result.fresh
                && result.evidence["results"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty())
            {
                return Ok::<_, Box<dyn std::error::Error>>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    Ok(())
}

async fn wait_for_watched_name(
    runtime: &Arc<RocksProjectRuntime>,
    name: &str,
    watcher: &ProjectAutoSync,
) -> TestResult {
    let result = wait_for_name(runtime, name).await;
    if result.is_err() {
        eprintln!("native watcher timed out: {:?}", watcher.status());
    }
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_watcher_publishes_an_edit_and_removes_the_old_declaration() -> TestResult {
    let project = tempfile::tempdir()?;
    let source = project.path().join("lib.rs");
    std::fs::write(&source, "pub fn original() {}\n")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(project.path(), &request).await?;
    let original = runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(source, "pub fn replacement() {}\n")?;
    wait_for_watched_name(&runtime, "replacement", &watcher).await?;
    // The published generation is queryable before the watcher records its
    // completed index attempt, including maintenance and publication counters.
    tokio::time::timeout(Duration::from_secs(10), async {
        while watcher.status().publications == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let status = runtime.status(&request).await?;
    assert_ne!(
        status.current.ok_or("current graph missing")?.generation_id,
        original.revision.generation_id
    );
    let result = runtime
        .query(
            RocksQuery::Name {
                query: "original".to_owned(),
                limit: 5,
            },
            false,
            &request,
        )
        .await?;
    assert_eq!(result.evidence["results"], serde_json::json!([]));
    let activity = watcher.status();
    assert!(activity.active);
    assert!(activity.events > 0);
    assert!(activity.publications > 0);
    watcher.shutdown().await;
    assert!(!watcher.status().active);
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pathless_rescan_publishes_missed_files_without_a_reconciliation_tick() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("original.rs"), "pub fn original() {}")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(root, &request).await?;
    runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    let (events, receiver) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
    let state = Arc::new(AutoSyncState::default());
    let mut dispatch = watcher_handler(WatcherContext {
        root: root.to_path_buf(),
        events,
        state: state.clone(),
        filter: Arc::new(RwLock::new(ProjectWatchFilter::load(root)?)),
    });
    std::fs::write(root.join("first.rs"), "pub fn first_missed_edit() {}")?;
    std::fs::write(root.join("second.rs"), "pub fn second_missed_edit() {}")?;
    dispatch(Ok(
        Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
    ));
    assert_eq!(receiver.len(), 1, "the pathless event must wake the worker");

    let (stop, cancellation) = watch::channel(false);
    let watch_runtime: Arc<dyn SyncProject> = runtime.clone();
    let worker = run_watch_sync(
        &watch_runtime,
        AutoSyncTask {
            events: receiver,
            cancellation,
            event_debounce: EventDebounce {
                quiet_window: DEFAULT_DEBOUNCE,
                maximum_latency: maximum_debounce_latency(DEFAULT_DEBOUNCE),
            },
            state: state.clone(),
            startup_reconciliation_enabled: false,
        },
    );
    let observe = async {
        let found = tokio::try_join!(
            wait_for_name(&runtime, "first_missed_edit"),
            wait_for_name(&runtime, "second_missed_edit"),
        );
        stop.send_replace(true);
        found
    };
    let ((), found) = tokio::join!(worker, observe);
    runtime.shutdown().await?;
    found?;
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 1);
    assert_eq!(state.publications.load(Ordering::Acquire), 1);
    assert_eq!(state.reconciliations.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_startup_reconciliation_builds_an_unindexed_project() -> TestResult {
    let project = tempfile::tempdir()?;
    std::fs::write(
        project.path().join("lib.rs"),
        "pub fn startup_target() {}\n",
    )?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(project.path(), &request).await?;
    // An OS watcher may deliver earlier writes after registration. Keep its
    // channel open without events so only startup reconciliation can publish.
    let (_events, receiver) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
    let (_cancellation, cancellation) = watch::channel(false);
    let state = Arc::new(AutoSyncState::default());
    state.active.store(true, Ordering::Release);
    let observed: TestResult = {
        let synchronization = run_auto_sync(
            Arc::new(WatchTarget {
                runtime: runtime.clone(),
            }),
            AutoSyncTask {
                events: receiver,
                cancellation,
                event_debounce: EventDebounce {
                    quiet_window: DEFAULT_DEBOUNCE,
                    maximum_latency: maximum_debounce_latency(DEFAULT_DEBOUNCE),
                },
                state: state.clone(),
                startup_reconciliation_enabled: true,
            },
        );
        tokio::pin!(synchronization);
        tokio::select! {
            () = &mut synchronization => Err("startup synchronization ended before publication".into()),
            result = wait_for_name(&runtime, "startup_target") => result,
        }
    };
    // Dropping the owned synchronization future cancels its loops; native
    // operations remain owned by the runtime until this shutdown drains them.
    let shutdown = runtime.shutdown().await;
    observed?;
    shutdown?;
    assert!(state.reconciliations.load(Ordering::Acquire) > 0);
    assert_eq!(state.events.load(Ordering::Acquire), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_watcher_reports_a_proven_local_replacement_and_its_duration() -> TestResult {
    let project = tempfile::tempdir()?;
    let source = project.path().join("lib.rs");
    std::fs::write(&source, "pub fn current_value() -> u32 { 1 + 1 }\n")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(project.path(), &request).await?;
    let before = runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(&source, "pub fn current_value() -> u32 { 2 + 1 }\n")?;
    wait_for_watched_name(&runtime, "current_value", &watcher).await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        while watcher.status().publications == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let activity = watcher.status();
    assert_eq!(activity.last_incremental_files, 1);
    let profile = activity
        .last_index_profile
        .ok_or("index phase timings missing")?;
    assert!(profile.total_millis >= profile.preparation_millis);
    assert!(
        activity
            .last_sync_duration_millis
            .is_some_and(|millis| millis > 0)
    );
    let current = runtime.status(&request).await?;
    assert_ne!(
        current
            .current
            .ok_or("missing current graph")?
            .generation_id,
        before.revision.generation_id
    );
    watcher.shutdown().await;
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_watcher_reconciliation_persists_its_redacted_code() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let runtime =
        RocksProjectRuntime::open(root, &StorageRequest::new(Duration::from_secs(10))?).await?;
    runtime.shutdown().await?;
    let state = AutoSyncState {
        watch_policy: Some(crate::watch_policy::WatchPolicy::new(
            "30m".parse()?,
            Some(root.to_owned()),
        )),
        ..AutoSyncState::default()
    };
    synchronize_if_stale(&runtime, &state).await;
    let log = std::fs::read_to_string(root.join(crate::watch_policy::LOG_PATH))?;
    let event: serde_json::Value = serde_json::from_str(&log)?;
    assert_eq!(event["event"], "sync_failure");
    assert_eq!(event["code"], "status_failed");
    assert!(event["atUnixMillis"].is_u64());
    Ok(())
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
async fn queued_edit_prevents_idle_exit_while_the_consumer_is_busy() -> TestResult {
    let policy = crate::watch_policy::WatchPolicy::new("1s".parse()?, None);
    let state = AutoSyncState {
        watch_policy: Some(policy.clone()),
        ..AutoSyncState::default()
    };
    let (send, mut recv) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
    queue_source_work(&send, &state);
    queue_source_work(&send, &state);
    let mut idle = std::pin::pin!(policy.idle());
    assert!(
        tokio::time::timeout(Duration::from_secs(3), &mut idle)
            .await
            .is_err()
    );
    let edit = recv.recv().await.ok_or("queued edit missing")?;
    assert!(
        tokio::time::timeout(Duration::from_secs(3), &mut idle)
            .await
            .is_err()
    );
    drop(edit);
    idle.await?;
    Ok(())
}

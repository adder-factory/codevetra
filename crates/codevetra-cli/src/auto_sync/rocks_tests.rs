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
    assert_eq!(event["stage"], "status");
    assert_eq!(event["errorClass"], "storage_unavailable");
    assert_eq!(event["retrySucceeded"], false);
    assert_eq!(event["level"], "warn");
    assert!(event["path"].is_null());
    assert_eq!(state.errors.load(Ordering::Acquire), 1);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_status_reports_incomplete_write_then_verified_recovery() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let file = root.join("engine.rs");
    let original = "pub fn engine() {}\n";
    std::fs::write(&file, original)?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(root, &request).await?;
    runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    let runtime = Arc::new(ProjectRuntime::from_native(runtime));
    let state = AutoSyncState::default();
    std::fs::write(&file, b"// unfinished \xe2\x82")?;
    synchronize_if_stale(&runtime, &state).await;
    let failed = serde_json::to_value(state.recent_failures())?;
    std::fs::write(&file, original)?;
    assert!(
        runtime
            .freshness_status(codevetra_agent::ProjectCancellation::new())
            .await?
            .fresh
    );
    synchronize_if_stale(&runtime, &state).await;
    runtime.shutdown().await?;
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 0);
    assert_eq!(failed[0]["code"], "status_failed");
    assert_eq!(failed[0]["stage"], "status");
    assert_eq!(failed[0]["path"], "engine.rs");
    assert_eq!(failed[0]["errorClass"], "invalid_snapshot");
    assert_eq!(failed[0]["retrySucceeded"], false);
    assert!(!failed.to_string().contains("unfinished"));
    assert_eq!(
        serde_json::to_value(state.recent_failures())?[0]["retrySucceeded"],
        true
    );
    assert_eq!(state.errors.load(Ordering::Acquire), 0);
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_status_follows_live_files_with_dirty_deleted_and_ignored_paths() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("old.rs"), "fn original() {}")?;
    std::fs::write(root.join("engine.rs"), "fn original() {}")?;
    for args in [
        vec!["init", "-q"],
        vec!["add", "old.rs", "engine.rs"],
        vec![
            "-c",
            "user.name=example",
            "-c",
            "user.email=example@example.org",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "base",
        ],
    ] {
        let mut git = tokio::process::Command::new("git");
        let exit = tokio::time::timeout(
            Duration::from_secs(10),
            git.kill_on_drop(true).current_dir(root).args(args).status(),
        )
        .await??;
        assert!(exit.success());
    }
    std::fs::remove_file(root.join("old.rs"))?;
    std::fs::write(root.join("engine.rs"), "fn edit() {}")?;
    std::fs::write(root.join(".gitignore"), "generated/\n")?;
    std::fs::create_dir(root.join("generated"))?;
    std::fs::write(root.join("generated/ignored.rs"), [0xff])?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(root, &request).await?;
    runtime
        .index(RocksIndexOptions::default(), &request)
        .await?;
    let state = AutoSyncState::default();
    synchronize_if_stale(&runtime, &state).await;
    assert!(runtime.status(&request).await?.fresh);
    runtime.shutdown().await?;
    assert_eq!(state.recent_failures(), Vec::new());
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_logs_one_relative_path_warning_with_its_index_operation() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let runtime = RocksProjectRuntime::open(root, &request).await?;
    std::fs::write(root.join("engine.rs"), [0xff])?;
    let policy = crate::watch_policy::WatchPolicy::new("1m".parse()?, Some(root.to_owned()));
    let state = AutoSyncState {
        watch_policy: Some(policy),
        ..AutoSyncState::default()
    };
    synchronize(&runtime, &state, Some(ContentDigest::from_bytes([3; 32]))).await;
    runtime.shutdown().await?;
    let log = std::fs::read_to_string(root.join(crate::watch_policy::LOG_PATH))?;
    assert!(!log.contains(&root.to_string_lossy().into_owned()));
    let records = log
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?;
    let warnings = records
        .iter()
        .filter(|record| record["level"] == "warn")
        .collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1);
    let warning = warnings[0];
    assert_eq!(warning["stage"], "read");
    assert_eq!(warning["path"], "engine.rs");
    assert_eq!(warning["errorClass"], "invalid_snapshot");
    let operation = warning["operationId"].as_u64().ok_or("missing operation")?;
    assert!(
        records
            .iter()
            .any(|entry| entry["operationId"] == operation && entry["stage"] == "preparation")
    );
    let history = serde_json::to_value(state.recent_failures())?;
    for key in [
        "stage",
        "code",
        "path",
        "errorClass",
        "retrySucceeded",
        "operationId",
        "at",
    ] {
        assert_eq!(warning[key], history[0][key]);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_refreshes_biomarkers_for_an_opted_in_automatic_publication() -> TestResult {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let source = root.join("engine.ts");
    std::fs::write(&source, "export function engine() { return 0; }")?;
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(root, &request).await?;
    native.index(RocksIndexOptions::default(), &request).await?;
    std::fs::write(
        root.join(".codevetra/config.json"),
        r#"{"biomarkerAutoRefresh":{"publications":1}}"#,
    )?;
    let runtime = Arc::new(ProjectRuntime::from_native(native));
    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(
        &source,
        "export function engine(input: string) { return eval(input); }",
    )?;
    let observed = tokio::time::timeout(Duration::from_secs(20), async {
        while watcher.status().biomarkers.biomarker_refreshes == 0
            || watcher.status().publications == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let activity = watcher.status();
    watcher.shutdown().await;
    observed?;
    let database = runtime.database();
    let stats = database
        .cached_current_structural_finding_stats(database.project_id())
        .await?
        .ok_or("new graph missing its computed findings")?;
    assert!(stats.total_findings() > 0);
    assert_eq!(activity.biomarkers.biomarker_refreshes, 1);
    assert_eq!(activity.biomarkers.biomarker_refresh_failures, 0);
    assert_eq!(activity.errors, 0);
    assert!(runtime.status().await?.fresh);
    runtime.shutdown().await?;
    Ok(())
}

#[test]
fn long_lived_read_errors_survive_a_later_successful_retry() -> TestResult {
    let state = AutoSyncState::default();
    let failure = IndexFailure::from(ProjectError::SourceReadFailed {
        path: codevetra_domain::NormalizedPath::parse("engine.rs")?,
        cause: codevetra_agent::SourceReadError::InvalidSnapshot,
    });
    state.record_unknown_failure(&failure, unix_millis().saturating_sub(3_600_000));
    state.record_unknown_failure(&failure, unix_millis());
    state.record_index_success();
    assert_eq!(state.errors.load(Ordering::Acquire), 2);
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 0);
    assert!(
        state
            .recent_failures()
            .iter()
            .all(|event| event.retry_succeeded)
    );
    state.record_unknown_failure(&failure, unix_millis());
    state.record_index_success();
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 1);
    assert_eq!(state.errors.load(Ordering::Acquire), 2);
    Ok(())
}

#[test]
fn recovered_parse_drift_preserves_escaped_path_and_independent_cleanup_error() -> TestResult {
    let state = AutoSyncState::default();
    let path = codevetra_domain::NormalizedPath::parse("src/line\nbreak.rs")?;
    let failure = IndexFailure::from(ProjectError::IndexStageFileFailed {
        stage: PipelineStage::Parse,
        failure: codevetra_agent::PipelineFileFailure::new(
            path,
            PipelineFailureReason::SourceChangedDuringParse,
        ),
    });
    state.record_unknown_failure(&failure, unix_millis());
    state.record_index_success();
    state.record_unknown_failure(&failure.with_failed_cleanup(), unix_millis());
    state.record_index_success();
    assert_eq!(state.errors.load(Ordering::Acquire), 1);
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 1);
    let history = serde_json::to_string(&state.recent_failures())?;
    assert_eq!(history.lines().count(), 1);
    let records: serde_json::Value = serde_json::from_str(&history)?;
    assert_eq!(records[0]["stage"], "parse");
    assert_eq!(records[0]["errorClass"], "source_changed_during_parse");
    assert_eq!(records[0]["path"], "src/line\nbreak.rs");
    assert_eq!(records[0]["retrySucceeded"], true);
    assert_eq!(records[1]["cleanupCode"], "index_cleanup_failed");
    Ok(())
}

#[test]
fn recovered_verification_drift_is_separate_from_file_reads_and_persistent_errors() {
    let state = AutoSyncState::default();
    state.record_unknown_failure(&ProjectError::SourceChangedDuringIndex.into(), 1);
    assert_eq!(state.errors.load(Ordering::Acquire), 1);
    state.record_index_success();
    assert_eq!(state.errors.load(Ordering::Acquire), 0);
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 0);
    assert_eq!(state.recovered_source_changes.load(Ordering::Acquire), 1);
    assert_eq!(state.recent_failures()[0].stage, "verify_source");
    assert!(state.recent_failures()[0].retry_succeeded);
}

#[test]
fn recovery_accounts_for_all_interrupted_attempts_beyond_the_history_window() {
    let state = AutoSyncState::default();
    let read = IndexFailure::from(ProjectError::IndexStageFailedWithReason {
        stage: PipelineStage::Parse,
        reason: PipelineFailureReason::SourceChangedDuringParse,
    });
    let drift = IndexFailure::from(ProjectError::SourceChangedDuringIndex);
    let started = unix_millis().saturating_sub(100);
    state.record_unknown_failure(&ProjectError::DatabaseUnavailable.into(), started);
    for attempt in 1..=12 {
        state.record_unknown_failure(&drift, started + attempt * 2);
        state.record_unknown_failure(&read, started + attempt * 2 + 1);
    }
    assert_eq!(state.errors.load(Ordering::Acquire), 25);
    state.record_index_success();
    state.record_index_success();
    assert_eq!(state.recent_failures().len(), 16);
    assert!(
        state
            .recent_failures()
            .iter()
            .all(|event| event.retry_succeeded)
    );
    assert_eq!(state.errors.load(Ordering::Acquire), 1);
    assert_eq!(state.transient_read_failures.load(Ordering::Acquire), 12);
    assert_eq!(state.recovered_source_changes.load(Ordering::Acquire), 12);
}

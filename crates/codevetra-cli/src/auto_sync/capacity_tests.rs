use super::*;
use crate::error_codes::{DirectIndexFailureInput, direct_index_failure_json};
use codevetra_agent::{RocksIndexOptions, RocksProjectRuntime};
use codevetra_db::rocks::StorageRequest;
use serde_json::Value;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn capacity_error() -> IndexFailure {
    ProjectError::IndexStageFailedWithReason {
        stage: PipelineStage::Parse,
        reason: PipelineFailureReason::GenerationCapacityExceeded,
    }
    .into()
}

fn exhaust(state: &AutoSyncState, revision: &ContentDigest, now: u64) {
    for _ in 0..5 {
        state.record_index_failure(revision.clone(), &capacity_error(), now);
    }
}

impl ProjectAutoSync {
    pub(crate) fn exhaust_capacity(&self, revision: &ContentDigest) {
        exhaust(&self.state, revision, unix_millis());
    }
}

#[tokio::test(start_paused = true)]
async fn capacity_backoff_retries_once_after_one_six_then_twenty_four_hours() -> TestResult {
    let state = AutoSyncState::default();
    let revision = ContentDigest::from_bytes([1; 32]);
    let start = Instant::now();
    let mut now = 1_000;
    exhaust(&state, &revision, now);
    for hours in [1, 6, 24, 24] {
        let interval = Duration::from_hours(hours);
        let due = now + u64::try_from(interval.as_millis())?;
        let status = state.failure_status();
        assert!(status.capacity_retry_suppressed);
        assert_eq!(status.next_retry_at, Some(due));
        assert!(!state.automatic_attempt_allowed(&revision, due - 1));
        tokio::time::advance(interval).await;
        now = 1_000 + u64::try_from(start.elapsed().as_millis())?;
        assert!(state.automatic_attempt_allowed(&revision, now));
        state.begin_attempt();
        assert_eq!(state.failure_status().next_retry_at, None);
        state.record_index_failure(revision.clone(), &capacity_error(), now);
    }
    state.record_index_success();
    assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
    Ok(())
}

fn copy_error() -> IndexFailure {
    ProjectError::IndexStageFailed {
        stage: PipelineStage::Copy,
    }
    .into()
}

#[test]
fn content_edits_preserve_the_slow_deadline_step_and_suspension_start() {
    let state = AutoSyncState::default();
    let revision = ContentDigest::from_bytes([1; 32]);
    exhaust(&state, &revision, 1_000);
    let due = 3_601_000;
    for edit in 2..=16 {
        let next = ContentDigest::from_bytes([edit; 32]);
        assert!(!state.automatic_attempt_allowed(&next, due - 1));
    }
    let next = ContentDigest::from_bytes([17; 32]);
    assert!(state.automatic_attempt_allowed(&next, due));
    state.begin_attempt();
    assert_eq!(state.failure_status().suspended_since, Some(1_000));
    assert!(state.failure_status().capacity_retry_suppressed);
    state.record_index_failure(next, &capacity_error(), due);
    let status = state.failure_status();
    assert_eq!(status.capacity_failure_attempts, 6);
    assert_eq!(status.suspended_since, Some(1_000));
    assert_eq!(status.next_retry_at, Some(due + 21_600_000));
    assert!(!state.automatic_attempt_allowed(&revision, due + 1));
}

#[test]
fn repeated_errors_keep_a_bounded_retry_across_revisions_and_failed_probes() {
    let state = AutoSyncState::default();
    let mut now = 1_000;
    for edit in 1..=5 {
        state.record_index_failure(ContentDigest::from_bytes([edit; 32]), &copy_error(), now);
    }
    for (edit, delay) in [
        (6, 3_600_000),
        (7, 21_600_000),
        (8, 86_400_000),
        (9, 86_400_000),
    ] {
        let status = state.failure_status();
        assert!(status.repeated_failure_retry_suppressed);
        assert_eq!(status.next_retry_at, Some(now + delay));
        assert_eq!(status.suspended_since, Some(1_000));
        state.record_unknown_failure(&ProjectError::StatusFailed.into(), now + 1);
        assert_eq!(state.failure_status(), status);
        let revision = ContentDigest::from_bytes([edit; 32]);
        now += delay;
        assert!(!state.automatic_attempt_allowed(&revision, now - 1));
        assert!(state.automatic_attempt_allowed(&revision, now));
        state.begin_attempt();
        state.record_index_failure(revision, &copy_error(), now);
    }
}

#[test]
fn failed_status_checks_at_a_slow_deadline_cannot_consume_the_last_retry() -> TestResult {
    let state = AutoSyncState::default();
    let revision = ContentDigest::from_bytes([1; 32]);
    exhaust(&state, &revision, 1_000);
    let due = state
        .failure_status()
        .next_retry_at
        .ok_or("missing timer")?;
    state.record_unknown_failure(&ProjectError::StatusFailed.into(), due);
    let next = due + 30_000;
    assert_eq!(state.failure_status().next_retry_at, Some(next));
    assert!(!state.automatic_attempt_allowed(&revision, due));
    assert!(state.automatic_attempt_allowed(&revision, next));
    state.begin_attempt();
    state.record_index_failure(revision, &ProjectError::StatusFailed.into(), next);
    let status = state.failure_status();
    assert!(status.capacity_retry_suppressed);
    assert_eq!(status.suspended_since, Some(1_000));
    assert_eq!(status.next_retry_at, Some(next + 3_600_000));
    Ok(())
}

#[test]
fn suspension_without_a_deadline_names_the_time_unit_and_explicit_index() {
    let warning = Suspension {
        reason: "copy_failed",
        since: 1_000,
        next_retry_at: None,
    }
    .to_string();
    assert!(warning.contains("since 1000 (Unix ms)"), "{warning}");
    assert!(warning.contains("codevetra index"), "{warning}");
}

type TestFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

struct OversizedProject {
    attempts: mpsc::Sender<Instant>,
}

impl SyncProject for OversizedProject {
    fn sync_root(&self) -> &Path {
        Path::new("example")
    }

    fn sync_status(self: Arc<Self>) -> TestFuture<Result<runtime::SyncObservation, ProjectError>> {
        Box::pin(async {
            Ok(runtime::SyncObservation {
                fresh: false,
                live_source_revision: ContentDigest::from_bytes([1; 32]),
                inputs: codevetra_agent::ProjectWatchInputs {
                    settings: codevetra_config::ProjectSourceSettings::default(),
                    admitted_paths: [1; 32],
                },
            })
        })
    }

    fn sync_index(self: Arc<Self>) -> TestFuture<Result<runtime::SyncIndexReport, IndexFailure>> {
        Box::pin(async move {
            assert!(self.attempts.try_send(Instant::now()).is_ok());
            Err(capacity_error())
        })
    }

    fn sync_retention(self: Arc<Self>) -> TestFuture<bool> {
        Box::pin(async { false })
    }

    fn sync_embeddings(
        self: Arc<Self>,
        _: codevetra_agent::ProjectCancellation,
    ) -> TestFuture<Result<codevetra_agent::AutomaticEmbeddingOutcome, ProjectError>> {
        Box::pin(async { Ok(codevetra_agent::AutomaticEmbeddingOutcome::Complete) })
    }
}

#[tokio::test(start_paused = true)]
async fn watcher_fires_at_the_slow_deadline_between_reconciliation_ticks() -> TestResult {
    let (attempts, mut observed) = mpsc::channel(1);
    let runtime: Arc<dyn SyncProject> = Arc::new(OversizedProject { attempts });
    let (_events, receiver) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
    let (stop, cancellation) = watch::channel(false);
    let start = Instant::now();
    let now = 1_000;
    let state = Arc::new(AutoSyncState {
        retry_clock: RetryClock::Paused {
            start,
            unix_ms: now,
        },
        ..AutoSyncState::default()
    });
    state.observe_inputs(runtime.clone().sync_status().await?.inputs);
    exhaust(&state, &ContentDigest::from_bytes([1; 32]), now);
    // Put the hourly deadline between ticks so a periodic reconciliation
    // cannot pass this test in place of the retry timer.
    tokio::time::advance(Duration::from_secs(1)).await;
    let worker = run_watch_sync(
        &runtime,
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
    let check = async {
        let result = tokio::time::timeout(Duration::from_hours(1), observed.recv()).await;
        stop.send_replace(true);
        result
    };
    let ((), result) = tokio::join!(worker, check);
    assert_eq!(result?, Some(start + Duration::from_hours(1)));
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 1);
    assert_eq!(state.failure_status().next_retry_at, Some(now + 25_200_000));
    Ok(())
}

struct Project {
    root: tempfile::TempDir,
    runtime: Arc<ProjectRuntime>,
}

impl Project {
    async fn stale() -> Result<Self, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("engine.rs");
        std::fs::write(&file, "pub fn previous() {}")?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let native = RocksProjectRuntime::open(root.path(), &request).await?;
        native.index(RocksIndexOptions::default(), &request).await?;
        // Leave room for each parser reservation, but not the accumulated facts.
        let mut source = String::new();
        for number in 0..64 {
            use std::fmt::Write as _;
            writeln!(source, "pub fn sample_{number}() {{}}")?;
        }
        for file in 0..16 {
            std::fs::write(root.path().join(format!("sample_{file}.rs")), &source)?;
        }
        std::fs::write(
            root.path().join(CONFIG_RELATIVE_PATH),
            r#"{"maxGenerationBytes":524288}"#,
        )?;
        Ok(Self {
            root,
            runtime: Arc::new(ProjectRuntime::from_native(native)),
        })
    }

    async fn suppressed(&self) -> AutoSyncState {
        let state = AutoSyncState::default();
        for attempt in 0..5 {
            std::fs::write(
                self.root.path().join("engine.rs"),
                format!("pub fn example_{attempt}() {{}}"),
            )
            .unwrap_or_else(|error| panic!("write source: {error}"));
            synchronize_if_stale(&self.runtime, &state).await;
        }
        assert!(
            state.failure_status().capacity_retry_suppressed,
            "{:?}",
            state.recent_failures()
        );
        state
    }

    async fn repeated_errors(&self) -> Result<Arc<AutoSyncState>, ProjectError> {
        let state = Arc::new(AutoSyncState::default());
        let status = self.runtime.clone().sync_status().await?;
        state.observe_inputs(status.inputs);
        for _ in 0..5 {
            state.record_index_failure(
                status.live_source_revision.clone(),
                &copy_error(),
                unix_millis(),
            );
        }
        assert!(state.failure_status().repeated_failure_retry_suppressed);
        Ok(state)
    }

    fn dispatch_edit(&self, state: &Arc<AutoSyncState>, path: PathBuf) -> TestResult {
        let root = self.root.path();
        let (events, _receiver) = mpsc::channel(WATCH_CHANNEL_CAPACITY);
        let mut dispatch = watcher_handler(WatcherContext {
            root: root.to_owned(),
            events,
            state: state.clone(),
            filter: Arc::new(RwLock::new(ProjectWatchFilter::load(root)?)),
        });
        dispatch(Ok(Event::new(EventKind::Any).add_path(path)));
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_guard_distinguishes_edits_and_config_rewrites_from_path_changes() -> TestResult {
    let project = Project::stale().await?;
    let state = Arc::new(project.suppressed().await);
    let before = state.failure_status();
    let root = project.root.path();
    let file = root.join("engine.rs");
    for edit in 5..10 {
        std::fs::write(&file, format!("pub fn longer_example_{edit}() {{}}"))?;
        synchronize_after_event(&project.runtime, &state).await;
    }
    let path = root.join(CONFIG_RELATIVE_PATH);
    std::fs::write(&path, r#"{ "maxGenerationBytes": 524288 }"#)?;
    project.dispatch_edit(&state, path)?;
    synchronize_after_event(&project.runtime, &state).await;
    let unchanged = state.failure_status();
    let attempts = state.sync_attempts.load(Ordering::Acquire);
    std::fs::rename(&file, root.join("facade.rs"))?;
    reconcile(&project.runtime, &state).await;
    project.runtime.shutdown().await?;
    assert_eq!(attempts, 5);
    assert_eq!(unchanged, before);
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 6);
    assert_eq!(state.failure_status().capacity_failure_attempts, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_errors_recover_after_a_failed_probe_and_an_explicit_index() -> TestResult {
    let project = Project::stale().await?;
    let config = project.root.path().join(CONFIG_RELATIVE_PATH);
    std::fs::write(&config, "{}")?;
    let state = project.repeated_errors().await?;
    let before = state.failure_status();
    std::fs::write(&config, "{")?;
    reconcile(&project.runtime, &state).await;
    let after = state.failure_status();
    let route = state.event_sync_route(unix_millis());
    let can_probe = state.reconciliation_probe_allowed(unix_millis());
    std::fs::write(&config, "{}")?;
    let report = project.runtime.index(IndexOptions::default()).await?;
    reconcile(&project.runtime, &state).await;
    project.runtime.shutdown().await?;
    assert!(report.published);
    assert_eq!(after, before);
    assert_eq!(route, EventSyncRoute::CheckFreshness);
    assert!(can_probe);
    assert_eq!(state.failure_status(), AutoSyncFailureStatus::default());
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 0);
    let history = state.recent_failures();
    assert_eq!(history.last().map(|e| e.code), Some(failure::STATUS_FAILED));
    assert!(history.iter().all(|event| event.retry_succeeded));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_errors_rearm_on_marker_and_effective_settings_changes() -> TestResult {
    let project = Project::stale().await?;
    let root = project.root.path();
    let marker_state = project.repeated_errors().await?;
    let marker = root.join(".codevetraignore");
    std::fs::write(&marker, "generated/**\n")?;
    project.dispatch_edit(&marker_state, marker)?;
    synchronize_after_event(&project.runtime, &marker_state).await;
    let settings_state = project.repeated_errors().await?;
    std::fs::write(root.join(CONFIG_RELATIVE_PATH), "{}")?;
    reconcile(&project.runtime, &settings_state).await;
    project.runtime.shutdown().await?;
    assert_eq!(marker_state.failure_status().capacity_failure_attempts, 1);
    assert!(!marker_state.failure_status().retry_suppressed);
    assert_eq!(settings_state.publications.load(Ordering::Acquire), 1);
    assert_eq!(
        settings_state.failure_status(),
        AutoSyncFailureStatus::default()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_reconciliation_rearms_when_only_the_generation_limit_changes() -> TestResult {
    let project = Project::stale().await?;
    let state = project.suppressed().await;
    synchronize_if_stale(&project.runtime, &state).await;
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 5);
    std::fs::write(project.root.path().join(CONFIG_RELATIVE_PATH), "{}")?;
    synchronize_if_stale(&project.runtime, &state).await;
    let status = project.runtime.status().await?;
    project.runtime.shutdown().await?;
    assert!(status.fresh);
    assert_eq!(state.publications.load(Ordering::Acquire), 1);
    assert!(
        state
            .recent_failures()
            .iter()
            .all(|event| event.retry_succeeded)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_rearms_on_ignore_marker_even_if_membership_has_not_changed() -> TestResult {
    let project = Project::stale().await?;
    let state = Arc::new(project.suppressed().await);
    let root = project.root.path();
    let path = root.join(".codevetraignore");
    std::fs::write(&path, "generated/**\n")?;
    project.dispatch_edit(&state, path)?;
    synchronize_after_event(&project.runtime, &state).await;
    project.runtime.shutdown().await?;
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 6);
    assert_eq!(state.failure_status().capacity_failure_attempts, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_history_survives_reopen_but_a_new_watcher_retries() -> TestResult {
    let project = Project::stale().await?;
    let old = project.suppressed().await;
    project.runtime.shutdown().await?;
    drop(project.runtime);
    let request = StorageRequest::new(Duration::from_secs(30))?;
    let native = RocksProjectRuntime::open(project.root.path(), &request).await?;
    let runtime = Arc::new(ProjectRuntime::from_native(native));
    let last = runtime
        .status()
        .await?
        .snapshot
        .and_then(|s| s.last_failed_generation);
    assert_eq!(
        last.ok_or("failure receipt missing")?.code,
        "parse_generation_capacity_exceeded"
    );
    let watcher = ProjectAutoSync::start(runtime.clone(), true)?;
    let observed = tokio::time::timeout(Duration::from_secs(20), async {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        while watcher.status().capacity_failure_attempts == 0 {
            tick.tick().await;
        }
    })
    .await;
    let status = watcher.status();
    watcher.shutdown().await;
    runtime.shutdown().await?;
    observed?;
    assert_eq!(status.sync_attempts, 1);
    assert_eq!(status.capacity_failure_attempts, 1);
    assert!(status.next_retry_at.is_some());
    assert!(old.failure_status().next_retry_at.is_some());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_measurement_and_relative_path_survive_the_index_and_watcher_boundaries()
-> TestResult {
    let project = Project::stale().await?;
    for index in 0..3 {
        std::fs::write(
            project
                .root
                .path()
                .join(format!("sample_cache_{index}.json")),
            format!("[]{}", " ".repeat(12_000)),
        )?;
    }
    std::fs::write(project.root.path().join("example.py"), "x = 1")?;
    std::fs::write(project.root.path().join("example.toml"), "x = 1")?;
    let failure = project
        .runtime
        .clone()
        .sync_index()
        .await
        .err()
        .ok_or("capacity not enforced")?;
    let report: Value =
        serde_json::from_str(&direct_index_failure_json(DirectIndexFailureInput {
            failure: &failure,
            previous_generation_visible: Some(true),
        })?)?;
    let last = serde_json::to_value(
        project
            .runtime
            .status()
            .await?
            .snapshot
            .and_then(|s| s.last_failed_generation),
    )?;
    let event = serde_json::to_value(AutoSyncFailureEvent::index(
        &failure,
        &crate::watch_policy::Observation::default(),
        1_000,
    ))?;
    project.runtime.shutdown().await?;
    assert_eq!(event["code"], "parse_generation_capacity_exceeded");
    let path = event["path"].as_str().ok_or("missing rejected input")?;
    assert!((0..16).any(|file| path == format!("sample_{file}.rs")));
    assert_eq!(last["location"]["path"], path);
    let capacity = &event["capacity"];
    assert_eq!(capacity["limitBytes"], 524_288);
    let sources = capacity["largestSources"]
        .as_array()
        .ok_or("missing contributors")?;
    assert_eq!(sources.len(), 3);
    assert_eq!(
        sources[0],
        serde_json::json!({"language":"json","files":3,"sourceBytes":36_006})
    );
    assert_eq!(sources[1]["language"], "rust");
    assert_eq!(sources[1]["files"], 17);
    assert_eq!(sources[2]["language"], "python");
    let needed = capacity["neededBytes"]
        .as_u64()
        .ok_or("missing measured bytes")?;
    assert!(needed > 524_288);
    assert_eq!(last["capacity"], *capacity);
    assert_eq!(last["stage"], "parse");
    assert_eq!(report["error"]["capacity"], *capacity);
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains(&format!("needed {needed} bytes of 524288")))
    );
    assert!(
        report["error"]["next_action"]
            .as_str()
            .is_some_and(|text| text.contains(".codevetraignore"))
    );
    assert!(!report.to_string().contains("pub fn"));
    Ok(())
}

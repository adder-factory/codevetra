//! Opt-in embedding catch-up after automatic sync, against a fake
//! OpenAI-compatible endpoint and a scheduling double.

use super::*;
use codevetra_agent::{AutomaticEmbeddingOutcome, EmbeddingOptions, ProjectCancellation};
use std::{
    future::Future,
    io::{ErrorKind, Read as _, Write as _},
    net::{TcpListener, TcpStream},
    pin::Pin,
    sync::atomic::AtomicU64,
    thread,
};
use tokio::sync::Notify;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const PROBE_TEXT: &str = "CodeVetra embedding dimension probe";
const MODEL: &str = "fixture-auto-embed";
const MAXIMUM_REQUEST_BYTES: usize = 8 * 1_024 * 1_024;
const WAIT: Duration = Duration::from_secs(30);

/// Loopback OpenAI-compatible endpoint that counts requests and document inputs.
struct FakeEmbeddingEndpoint {
    url: String,
    shared: Arc<EndpointCounters>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct EndpointCounters {
    stop: AtomicBool,
    failing: AtomicBool,
    requests: AtomicU64,
    documents: AtomicU64,
}

impl FakeEmbeddingEndpoint {
    fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}", listener.local_addr()?);
        let shared = Arc::new(EndpointCounters::default());
        let serving = shared.clone();
        let handle = thread::spawn(move || {
            while !serving.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // A dropped client connection is the client's failure to observe.
                        let _served = respond(stream, &serving);
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => return,
                }
            }
        });
        Ok(Self {
            url,
            shared,
            handle: Some(handle),
        })
    }

    /// Answer every later request with HTTP 500.
    fn fail(&self) {
        self.shared.failing.store(true, Ordering::SeqCst);
    }

    fn requests(&self) -> u64 {
        self.shared.requests.load(Ordering::SeqCst)
    }

    /// Inputs other than the model's dimension probe.
    fn documents(&self) -> u64 {
        self.shared.documents.load(Ordering::SeqCst)
    }
}

impl Drop for FakeEmbeddingEndpoint {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _joined = handle.join();
        }
    }
}

fn respond(mut stream: TcpStream, counters: &EndpointCounters) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let body = read_request_body(&mut stream)?;
    counters.requests.fetch_add(1, Ordering::SeqCst);
    if counters.failing.load(Ordering::SeqCst) {
        let reply = r#"{"error":"fixture outage"}"#;
        return write_response(&mut stream, "500 Internal Server Error", reply);
    }
    let request: serde_json::Value = serde_json::from_slice(&body)?;
    if request["model"] != MODEL {
        return write_response(&mut stream, "400 Bad Request", r#"{"error":"model"}"#);
    }
    let inputs = request["input"].as_array().cloned().unwrap_or_default();
    let documents = inputs
        .iter()
        .filter(|input| input.as_str() != Some(PROBE_TEXT))
        .count();
    counters.documents.fetch_add(
        u64::try_from(documents).unwrap_or(u64::MAX),
        Ordering::SeqCst,
    );
    let data = inputs
        .iter()
        .enumerate()
        .map(|(index, input)| {
            // Finite, nonzero and text-dependent, so cosine probes and ranking both work.
            let spread = input.as_str().map_or(0, str::len) % 7 + 1;
            serde_json::json!({"index": index, "embedding": [1, spread, 2]})
        })
        .collect::<Vec<_>>();
    let reply = serde_json::json!({ "data": data }).to_string();
    write_response(&mut stream, "200 OK", &reply)
}

fn read_request_body(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 8_192];
    loop {
        if let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let length = content_length(&request[..header_end])?;
            let body_start = header_end + 4;
            let body_end = body_start
                .checked_add(length)
                .filter(|end| *end <= MAXIMUM_REQUEST_BYTES)
                .ok_or(ErrorKind::InvalidData)?;
            while request.len() < body_end {
                let read = stream.read(&mut chunk)?;
                if read == 0 {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                request.extend_from_slice(&chunk[..read]);
            }
            return Ok(request[body_start..body_end].to_vec());
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 || request.len() > MAXIMUM_REQUEST_BYTES {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        request.extend_from_slice(&chunk[..read]);
    }
}

fn content_length(headers: &[u8]) -> std::io::Result<usize> {
    String::from_utf8_lossy(headers)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .ok_or_else(|| ErrorKind::InvalidData.into())
}

fn write_response(stream: &mut TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

/// A temporary project whose embedding tier points at `endpoint`.
fn configured_project(endpoint: &FakeEmbeddingEndpoint) -> std::io::Result<tempfile::TempDir> {
    // The process environment would take precedence over the project tier.
    assert!(
        codevetra_config::product_var("CODEVETRA_EMBEDDING_ENDPOINT").is_err(),
        "an embedding endpoint in the test environment would bypass the fixture"
    );
    let project = tempfile::tempdir()?;
    std::fs::create_dir(project.path().join(".codevetra"))?;
    std::fs::write(
        project.path().join(CONFIG_RELATIVE_PATH),
        serde_json::json!({
            "version": 2,
            "llm": {"embeddingLlm": {
                "provider": "openai-compat",
                "endpoint": endpoint.url,
                "model": MODEL,
            }},
        })
        .to_string(),
    )?;
    std::fs::write(
        project.path().join("service.rs"),
        "pub fn current_rate() -> u32 { 1 }\n",
    )?;
    std::fs::write(
        project.path().join("billing.rs"),
        "pub fn invoice_total(lines: &[u32]) -> u32 { lines.iter().sum() }\npub fn invoice_tax() -> u32 { 2 }\n",
    )?;
    std::fs::write(
        project.path().join("ledger.rs"),
        "pub struct Ledger;\nimpl Ledger { pub fn balance(&self) -> u32 { 0 } }\n",
    )?;
    Ok(project)
}

async fn indexed_runtime(project: &tempfile::TempDir) -> Result<Arc<ProjectRuntime>, String> {
    let runtime = Arc::new(
        ProjectRuntime::open(project.path())
            .await
            .map_err(|error| format!("runtime open failed: {error}"))?,
    );
    runtime
        .index(IndexOptions::default().with_history_refresh(false))
        .await
        .map_err(|error| format!("initial index failed: {error}"))?;
    Ok(runtime)
}

async fn current_generation(runtime: &ProjectRuntime) -> Result<String, String> {
    let status = runtime
        .status()
        .await
        .map_err(|error| format!("status failed: {error}"))?;
    status
        .snapshot
        .and_then(|snapshot| snapshot.current)
        .map(|current| current.generation_id.to_string())
        .ok_or_else(|| "no current generation".to_owned())
}

async fn wait_for_status(
    watcher: &ProjectAutoSync,
    done: impl Fn(&AutoSyncStatus) -> bool,
) -> Result<AutoSyncStatus, String> {
    tokio::time::timeout(WAIT, async {
        loop {
            let status = watcher.status();
            if done(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "auto-sync did not reach the expected state: {:?}",
            watcher.status()
        )
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opted_in_watcher_embeds_only_the_documents_of_a_new_publication() -> TestResult {
    let endpoint = FakeEmbeddingEndpoint::start()?;
    let project = configured_project(&endpoint)?;
    let runtime = indexed_runtime(&project).await?;
    let opted_in = runtime.embed_current(EmbeddingOptions::default()).await?;
    assert!(opted_in.readiness().ready());
    let corpus = opted_in.corpus_documents();
    let sent_before = endpoint.documents();
    assert_eq!(sent_before, corpus);
    let first = current_generation(&runtime).await?;

    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(
        project.path().join("service.rs"),
        "pub fn current_rate() -> u32 { 2 }\npub fn renewal_rate() -> u32 { 3 }\n",
    )?;
    let status = wait_for_status(&watcher, |status| {
        status.publications > 0 && status.embedding.last_embedding_endpoint_documents.is_some()
    })
    .await?;
    assert_eq!(status.errors, 0);
    assert_eq!(status.embedding.embedding_failures, 0);
    assert_eq!(status.embedding.last_embedding_error_code, None);
    assert!(status.embedding.embedding_attempts >= 1);

    let current = current_generation(&runtime).await?;
    assert_ne!(current, first, "the edit was not published");
    let readiness = runtime.embedding_status().await?;
    assert!(
        readiness.readiness().ready(),
        "coverage did not return to complete: {:?}",
        readiness.readiness()
    );
    assert_eq!(
        readiness
            .readiness()
            .generation_id()
            .map(ToString::to_string),
        Some(current)
    );
    let resent = endpoint.documents() - sent_before;
    assert!(resent > 0, "the changed documents were not embedded");
    assert!(
        resent < corpus,
        "unchanged documents were sent again: {resent} of {corpus}"
    );
    watcher.shutdown().await;
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watcher_never_contacts_the_endpoint_for_a_project_that_did_not_opt_in() -> TestResult {
    let endpoint = FakeEmbeddingEndpoint::start()?;
    let project = configured_project(&endpoint)?;
    let runtime = indexed_runtime(&project).await?;
    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(
        project.path().join("service.rs"),
        "pub fn current_rate() -> u32 { 4 }\n",
    )?;
    wait_for_status(&watcher, |status| status.publications > 0).await?;
    // The follower records every finished check, including one that needed nothing.
    tokio::time::timeout(WAIT, async {
        while watcher.state.embedding.checks() == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let status = watcher.status();
    assert_eq!(status.embedding, AutoSyncEmbeddingStatus::default());
    assert_eq!(
        endpoint.requests(),
        0,
        "a project that never opted in was probed"
    );
    watcher.shutdown().await;
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn endpoint_failure_is_recorded_apart_from_a_successful_sync() -> TestResult {
    let endpoint = FakeEmbeddingEndpoint::start()?;
    let project = configured_project(&endpoint)?;
    let runtime = indexed_runtime(&project).await?;
    runtime.embed_current(EmbeddingOptions::default()).await?;
    endpoint.fail();
    let first = current_generation(&runtime).await?;

    let watcher = ProjectAutoSync::start(runtime.clone(), false)?;
    std::fs::write(
        project.path().join("billing.rs"),
        "pub fn invoice_total() -> u32 { 9 }\n",
    )?;
    let status =
        wait_for_status(&watcher, |status| status.embedding.embedding_failures > 0).await?;
    assert!(status.publications > 0);
    assert_eq!(
        status.errors, 0,
        "the embedding failure was counted as a sync error"
    );
    assert!(!status.failure_active);
    assert_eq!(status.last_error_code, None);
    assert_eq!(status.recent_failures, Vec::new());
    assert_eq!(
        status.embedding.last_embedding_error_code,
        Some("embedding_operation_failed")
    );
    assert!(
        status
            .embedding
            .next_embedding_at
            .is_some_and(|retry| retry > unix_millis()),
        "a failed catch-up must back off: {status:?}"
    );
    assert!(endpoint.requests() > 0);
    // The structural generation stayed published and current.
    assert_ne!(current_generation(&runtime).await?, first);
    assert!(runtime.status().await?.fresh);
    let wire = serde_json::to_value(&status)?;
    assert_eq!(wire["embeddingFailures"], 1);
    assert_eq!(wire["lastEmbeddingErrorCode"], "embedding_operation_failed");
    assert!(wire["nextEmbeddingAt"].is_u64());
    watcher.shutdown().await;
    runtime.shutdown().await?;
    Ok(())
}

/// Scheduling double: each call returns the next scripted outcome; the first
/// call can be held open to model a long sweep.
struct ScriptedEmbeddings {
    root: std::path::PathBuf,
    calls: AtomicU64,
    started: Notify,
    release: Notify,
    hold_first: bool,
    script: std::sync::Mutex<Vec<Result<AutomaticEmbeddingOutcome, ProjectError>>>,
}

type ScriptFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl ScriptedEmbeddings {
    fn new(
        hold_first: bool,
        script: Vec<Result<AutomaticEmbeddingOutcome, ProjectError>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            root: std::path::PathBuf::from("/nonexistent-auto-sync-fixture"),
            calls: AtomicU64::new(0),
            started: Notify::new(),
            release: Notify::new(),
            hold_first,
            script: std::sync::Mutex::new(script.into_iter().rev().collect()),
        })
    }

    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SyncProject for ScriptedEmbeddings {
    fn sync_root(&self) -> &Path {
        &self.root
    }

    fn sync_status(
        self: Arc<Self>,
    ) -> ScriptFuture<Result<runtime::SyncObservation, ProjectError>> {
        Box::pin(async { Err(ProjectError::StatusFailed) })
    }

    fn sync_index(self: Arc<Self>) -> ScriptFuture<Result<runtime::SyncIndexReport, IndexFailure>> {
        Box::pin(async { Err(ProjectError::IndexFailed.into()) })
    }

    fn sync_retention(self: Arc<Self>) -> ScriptFuture<bool> {
        Box::pin(async { false })
    }

    fn sync_embeddings(
        self: Arc<Self>,
        _cancellation: ProjectCancellation,
    ) -> ScriptFuture<Result<AutomaticEmbeddingOutcome, ProjectError>> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            if call == 0 && self.hold_first {
                self.release.notified().await;
            }
            self.script
                .lock()
                .ok()
                .and_then(|mut script| script.pop())
                .unwrap_or(Ok(AutomaticEmbeddingOutcome::Complete))
        })
    }
}

async fn wait_for_calls(project: &ScriptedEmbeddings, calls: u64) {
    while project.calls() < calls {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_publication_burst_shares_one_catch_up_and_one_follow_up() {
    let project = ScriptedEmbeddings::new(true, Vec::new());
    let state = AutoSyncState::default();
    // Requests made before the follower starts share its first catch-up.
    for _ in 0..10 {
        state.embedding.request();
    }
    let (stop, cancellation) = watch::channel(false);
    let follower = embedding::follow_synchronization(&project, &state, cancellation);
    let burst = async {
        project.started.notified().await;
        // Requests made while a sweep runs share exactly one follow-up.
        for _ in 0..10 {
            state.embedding.request();
        }
        project.release.notify_one();
        wait_for_calls(&project, 2).await;
        // Well past every settle and retry window: no further catch-up may start.
        tokio::time::sleep(Duration::from_mins(20)).await;
        stop.send_replace(true);
    };
    tokio::join!(follower, burst);
    assert_eq!(project.calls(), 2);
    assert_eq!(state.embedding.checks(), 2);
    // Already-complete coverage is a check, not a sweep.
    assert_eq!(state.embedding.status().embedding_attempts, 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_catch_up_retries_after_backoff_without_a_new_publication() {
    let project = ScriptedEmbeddings::new(
        false,
        vec![
            Err(ProjectError::EmbeddingOperationFailed),
            Ok(AutomaticEmbeddingOutcome::Superseded),
            Ok(AutomaticEmbeddingOutcome::Complete),
        ],
    );
    let state = AutoSyncState::default();
    state.embedding.request();
    let (stop, cancellation) = watch::channel(false);
    let follower = embedding::follow_synchronization(&project, &state, cancellation);
    let observe = async {
        project.started.notified().await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while state.embedding.status().embedding_failures == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the failure was not recorded"));
        let failed = state.embedding.status();
        assert_eq!(
            failed.last_embedding_error_code,
            Some("embedding_operation_failed")
        );
        assert!(failed.next_embedding_at.is_some());
        // The scheduled retry is superseded by a newer generation, which is
        // requested again at once and then found complete.
        wait_for_calls(&project, 3).await;
        tokio::time::sleep(Duration::from_mins(20)).await;
        stop.send_replace(true);
    };
    tokio::join!(follower, observe);
    assert_eq!(project.calls(), 3);
    let recovered = state.embedding.status();
    assert_eq!(recovered.embedding_failures, 0);
    assert_eq!(recovered.next_embedding_at, None);
    // The failure and the superseded sweep were attempts; the complete check was not.
    assert_eq!(recovered.embedding_attempts, 2);
    // The latest failure code remains as history after recovery.
    assert_eq!(
        recovered.last_embedding_error_code,
        Some("embedding_operation_failed")
    );
}

#[tokio::test(start_paused = true)]
async fn shutdown_cancels_a_running_catch_up_and_waits_for_it() {
    let project = ScriptedEmbeddings::new(true, Vec::new());
    let state = AutoSyncState::default();
    state.embedding.request();
    let (stop, cancellation) = watch::channel(false);
    let follower = embedding::follow_synchronization(&project, &state, cancellation);
    let stopper = async {
        project.started.notified().await;
        stop.send_replace(true);
        // The held sweep ignores cancellation; the follower must still wait for it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        project.release.notify_one();
    };
    tokio::join!(follower, stopper);
    assert_eq!(project.calls(), 1);
    assert_eq!(state.embedding.status(), AutoSyncEmbeddingStatus::default());
}

#[test]
fn consecutive_failures_back_off_then_wait_for_the_next_sync() {
    let follower = embedding::EmbeddingFollower::default();
    let now = 1_000_u64;
    for (failures, delay) in [(1, 30_000), (2, 60_000), (3, 120_000), (4, 240_000)] {
        follower.record_failure("embedding_operation_failed", now);
        let status = follower.status();
        assert_eq!(status.embedding_failures, failures);
        assert_eq!(status.next_embedding_at, Some(now + delay));
    }
    follower.record_failure("embedding_deadline_exceeded", now);
    let exhausted = follower.status();
    assert_eq!(exhausted.embedding_failures, 5);
    assert_eq!(
        exhausted.next_embedding_at, None,
        "after five failures only a new sync retries"
    );
    assert_eq!(
        exhausted.last_embedding_error_code,
        Some("embedding_deadline_exceeded")
    );
    assert_eq!(exhausted.embedding_attempts, 5);
    follower.record_outcome(&AutomaticEmbeddingOutcome::NotOptedIn);
    let cleared = follower.status();
    assert_eq!(cleared.embedding_failures, 0);
    assert_eq!(cleared.next_embedding_at, None);
    assert_eq!(cleared.embedding_attempts, 5);
}

#[tokio::test(start_paused = true)]
async fn automatic_index_starts_even_while_a_scan_holds_admission()
-> Result<(), Box<dyn std::error::Error>> {
    let project = ScriptedEmbeddings::new(false, Vec::new());
    let state = AutoSyncState::default();
    let context = codevetra_mcp::ToolCallContext::local(Duration::from_secs(10));
    let _read = state.memory.read(&context).await?;
    synchronize(&project, &state, None).await;
    assert_eq!(state.sync_attempts.load(Ordering::Acquire), 1);
    Ok(())
}

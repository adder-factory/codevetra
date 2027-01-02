//! `RocksDB`-only routing and verified, project-local source rebuilds.

use std::{path::Path, process::ExitCode, sync::Arc, time::Duration};

use clap::{Args, ValueEnum};
use codevetra_agent::{RocksIndexOptions, RocksProjectError, RocksProjectRuntime};
use codevetra_config::{record_rocksdb_migration, storage_migration_guard};
use codevetra_db::rocks::{RocksError, StorageRequest, StoreCreation};
use codevetra_mcp::{ProtocolServer, ToolHandler};
use serde_json::json;

use crate::{
    McpServeArguments, OutputFormat, mcp_handler::worktree_overlay::WorktreeTools,
    print_serialized, project_admission,
};

pub(super) mod owner;
pub(crate) mod remote_job;
pub(crate) mod service;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum MigrationTarget {
    Rocksdb,
}

#[derive(Debug, Args)]
pub(super) struct MigrationArguments {
    /// Verified destination. Existing PostgreSQL files and volumes are preserved.
    #[arg(long, value_enum)]
    to: MigrationTarget,
    /// Existing project root to rebuild with `RocksDB`.
    #[arg(short = 'p', long, default_value = ".")]
    project_path: std::path::PathBuf,
    /// Maximum native workers.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=16))]
    workers: Option<u16>,
    /// Output format.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

// Validate migration state before dispatching the sole native storage path.
pub(super) async fn validate_project_storage(root: &Path) -> Result<(), String> {
    let root = root.to_path_buf();
    tokio::task::spawn_blocking(move || storage_migration_guard(&root))
        .await
        .map_err(|_| "project storage configuration worker failed".to_owned())?
        .map(|_| ())
        .map_err(|error| error.to_string())
}

const OWNER_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const INITIAL_OWNER_RETRY: Duration = Duration::from_millis(100);
const MAXIMUM_OWNER_RETRY: Duration = Duration::from_millis(500);
const OWNER_DEADLINE: RocksError = RocksError::Limit {
    resource: "operation_deadline",
};

pub(super) fn held_lease_deadline() -> String {
    format!("{OWNER_DEADLINE} ({})", RocksError::WriterBusy)
}

/// Retry only after an observed busy lease. Finish each admitted attempt before
/// checking the stop condition again so its actual outcome stays visible.
pub(super) async fn retry_busy_owner<T, E>(
    stopped: impl Future<Output = E>,
    try_open: impl AsyncFn() -> Result<Option<T>, E>,
) -> Result<T, E> {
    eprintln!("codevetra: native project owner is active; waiting for storage admission");
    tokio::pin!(stopped);
    let mut delay = INITIAL_OWNER_RETRY;
    loop {
        tokio::select! {
            biased;
            error = &mut stopped => return Err(error),
            () = tokio::time::sleep(delay) => {}
        }
        if let Some(admission) = try_open().await? {
            return Ok(admission);
        }
        delay = (delay * 2).min(MAXIMUM_OWNER_RETRY);
    }
}

/// One full source rebuild receives the index operation budget; each storage
/// call inside it keeps its own five-minute bound.
fn index_request() -> Result<StorageRequest, String> {
    StorageRequest::operation(codevetra_agent::INDEX_OPERATION_TIMEOUT)
        .map_err(|error| error.to_string())
}

async fn index(
    runtime: &Arc<RocksProjectRuntime>,
    options: RocksIndexOptions,
    control: &StorageRequest,
) -> Result<codevetra_agent::RocksIndexReport, String> {
    let operation = runtime.index(options, control);
    tokio::pin!(operation);
    tokio::select! {
        result = &mut operation => result.map_err(|error| error.to_string()),
        signal = tokio::signal::ctrl_c() => {
            control.cancel();
            let result = operation.await.map_err(|error| error.to_string());
            match (signal, result) {
                (_, Err(error)) => Err(error),
                (Ok(()), Ok(report)) => Ok(report),
                (Err(_), Ok(_)) => Err("interrupt observer unavailable; indexing was drained".to_owned()),
            }
        }
    }
}

pub(super) async fn migrate(arguments: MigrationArguments) -> Result<ExitCode, String> {
    let control = index_request()?;
    let root = arguments.project_path.clone();
    let guard = tokio::task::spawn_blocking(move || storage_migration_guard(&root))
        .await
        .map_err(|_| "project storage configuration worker failed".to_owned())?
        .map_err(|error| error.to_string())?;
    let runtime = RocksProjectRuntime::open(&arguments.project_path, &control)
        .await
        .map_err(|error| error.to_string())?;
    let result = async {
        let report = index(&runtime, RocksIndexOptions { workers: arguments.workers, ..RocksIndexOptions::default() }, &control).await?;
        let status = runtime.status(&control).await.map_err(|error| error.to_string())?;
        if !report.fresh || !status.fresh || status.current.as_ref().is_none_or(|revision| revision.generation_id != report.revision.generation_id) {
            return Err("RocksDB destination source verification failed; migration marker was preserved".to_owned());
        }
        // Exercise a real typed query before recording migration completion.
        runtime.query(codevetra_agent::RocksQuery::Files { directory: None, limit: 1 }, false, &control).await.map_err(|error| error.to_string())?;
        let root = arguments.project_path.clone();
        tokio::task::spawn_blocking(move || record_rocksdb_migration(&root, guard)).await.map_err(|_| "project migration marker worker failed".to_owned())?.map_err(|error| error.to_string())?;
        print_serialized(&json!({"completed": true, "storage": "rocksdb", "method": "native_source_rebuild", "postgresqlDataPreserved": true, "migrationRecorded": true, "report": report}), arguments.format)?;
        Ok(ExitCode::SUCCESS)
    }.await;
    let shutdown = runtime.shutdown().await.map_err(|error| error.to_string());
    match result {
        Err(error) => Err(error),
        Ok(code) => {
            shutdown?;
            Ok(code)
        }
    }
}

/// Create this project's native storage for an explicit setup command.
pub(super) async fn ensure_storage(root: &Path) -> Result<(), String> {
    if codevetra_config::has_project_storage(root).map_err(|error| error.to_string())? {
        return Ok(());
    }
    let request = StorageRequest::new(crate::PROJECT_OPEN_TIMEOUT).map_err(|e| e.to_string())?;
    let runtime = RocksProjectRuntime::open(root, &request)
        .await
        .map_err(|error| error.to_string())?;
    runtime.shutdown().await.map_err(|error| error.to_string())
}

pub(super) async fn initialize_project(
    root: &Path,
    format: OutputFormat,
) -> Result<ExitCode, String> {
    let control = index_request()?;
    let runtime = RocksProjectRuntime::open(root, &control)
        .await
        .map_err(|error| error.to_string())?;
    let result = async {
        let report = index(&runtime, RocksIndexOptions::default(), &control).await?;
        if !report.fresh {
            return Err(
                "initial RocksDB graph is not current; run codevetra index again".to_owned(),
            );
        }
        print_serialized(&json!({"storage": "rocksdb", "report": report}), format)?;
        Ok(ExitCode::SUCCESS)
    }
    .await;
    let shutdown = runtime.shutdown().await.map_err(|error| error.to_string());
    match result {
        Err(error) => Err(error),
        Ok(code) => {
            shutdown?;
            Ok(code)
        }
    }
}

pub(super) async fn serve(mut arguments: McpServeArguments) -> Result<ExitCode, String> {
    if !arguments.mcp {
        return Err("serve requires --mcp".to_owned());
    }
    let read_only = arguments.no_write_tools || arguments.profile == crate::McpProfile::ReadOnly;
    arguments.disable_tool = crate::canonical_disabled_tools(&arguments.disable_tool);
    let config = crate::mcp_server_config(arguments.profile, &arguments.disable_tool, read_only)?;
    let requested = arguments.project_path.clone();
    let never_writes = read_only && matches!(arguments.sync, crate::McpServeSync::Disabled);
    let host = match project_admission::inspect(move || {
        project_admission::admit_host(requested, never_writes)
    })
    .await
    {
        Ok(host) => host,
        Err(refusal) => return Ok(refusal.report()),
    };
    arguments.project_path = host.root;
    let worktree = host.worktree;
    let mut wait = StdioWait::default();
    let admission = admit_owner(
        &arguments.project_path,
        host.creation,
        OWNER_STARTUP_TIMEOUT,
        OwnerWait::Stdio(&mut wait),
        owner::existing_session,
    )
    .await
    .map_err(|(_, error)| error)?;
    let serving = serve_admitted(arguments, worktree.as_deref(), config, read_only, admission);
    #[cfg(unix)]
    if let Some((mut terminate, use_default)) = wait.termination {
        // Cover a queued SIGTERM and teardown that is still blocked reading stdin.
        use_default.store(true, std::sync::atomic::Ordering::SeqCst);
        return tokio::select! {
            biased;
            _ = terminate.recv() => crate::supervised_index::end_process_by(crate::supervised_index::InterruptSignal::Terminate),
            result = serving => result,
        };
    }
    serving.await
}

async fn serve_admitted(
    arguments: McpServeArguments,
    worktree: Option<&Path>,
    config: codevetra_mcp::ServerConfig,
    read_only: bool,
    admission: OwnerAdmission<std::fs::File>,
) -> Result<ExitCode, String> {
    let runtime = match admission {
        OwnerAdmission::Shutdown => return Ok(ExitCode::SUCCESS),
        OwnerAdmission::Primary(runtime) => runtime,
        OwnerAdmission::Serving(_session_pin) => {
            let mut definitions = crate::mcp_handler::RocksHandler::definitions(read_only)
                .map_err(|error| error.to_string())?;
            definitions.retain(|tool| {
                tool.included_in(arguments.profile.into())
                    && !arguments
                        .disable_tool
                        .iter()
                        .any(|name| name == tool.name())
            });
            let proxy = owner::OwnerProxy::new(&arguments.project_path, definitions, read_only);
            ProtocolServer::from_shared(config, stdio_tools(Arc::new(proxy), worktree)?)
                .map_err(|error| error.to_string())?
                .serve_stdio()
                .await
                .map_err(|error| error.to_string())?;
            return Ok(ExitCode::SUCCESS);
        }
    };
    let mut handler = crate::mcp_handler::RocksHandler::new(runtime, read_only)
        .map_err(|error| error.to_string())?
        .restrict(arguments.profile.into(), &arguments.disable_tool)
        .with_defaults(
            arguments.defaults.allow_stale,
            arguments.defaults.low_tokens,
        );
    if let crate::McpServeSync::Enabled {
        startup_reconciliation,
    } = arguments.sync
    {
        handler = handler.with_synchronization(startup_reconciliation).await?;
    }
    let handler = Arc::new(handler);
    let protocol = stdio_tools(handler.clone(), worktree).and_then(|tools| {
        ProtocolServer::from_shared(config, tools).map_err(|error| error.to_string())
    });
    let result = match protocol {
        Ok(protocol) => owner::serve(&arguments.project_path, &handler, protocol).await,
        Err(error) => Err(error),
    };
    let shutdown = handler.close().await.map_err(|error| error.to_string());
    result?;
    shutdown?;
    Ok(ExitCode::SUCCESS)
}

/// Tools for this process's own client, who may work in a linked worktree.
/// Clients that connect through the project socket keep addressing the project itself.
fn stdio_tools(
    tools: Arc<dyn ToolHandler>,
    worktree: Option<&Path>,
) -> Result<Arc<dyn ToolHandler>, String> {
    Ok(match worktree {
        Some(worktree) => Arc::new(WorktreeTools::new(tools, worktree)?),
        None => tools,
    })
}

pub(super) async fn watch(
    root: &Path,
    idle: crate::watch_policy::IdleExit,
    managed_log: bool,
) -> Result<ExitCode, String> {
    let policy =
        crate::watch_policy::WatchPolicy::new(idle, managed_log.then(|| root.to_path_buf()));
    policy.record("starting", None).await;
    match run_watch(root, &policy, OWNER_STARTUP_TIMEOUT).await {
        Ok(code) => Ok(code),
        Err((phase, error)) => {
            policy.record("watch_failed", Some(phase)).await;
            Err(error)
        }
    }
}

async fn run_watch(
    root: &Path,
    policy: &crate::watch_policy::WatchPolicy,
    timeout: Duration,
) -> Result<ExitCode, (&'static str, String)> {
    let mut shutdown = owner::Shutdown::new().map_err(|error| ("signal_setup_failed", error))?;
    let runtime = match admit_owner(
        root,
        StoreCreation::IfMissing,
        timeout,
        OwnerWait::Watch(&mut shutdown),
        owner::OwnerClient::connect_for_startup,
    )
    .await?
    {
        OwnerAdmission::Shutdown => return Ok(ExitCode::SUCCESS),
        OwnerAdmission::Primary(runtime) => runtime,
        OwnerAdmission::Serving(client) => {
            let peer = client.peer();
            let binary = client.binary().await;
            eprintln!(
                "The {} is already serving this project and handles its sync requests.",
                peer.description(binary.as_ref().map(|b| b.version.as_str()))
            );
            policy.record("owner_already_serving", None).await;
            return Ok(ExitCode::SUCCESS);
        }
    };
    let handler = Arc::new(
        crate::mcp_handler::RocksHandler::new(runtime, false)
            .map_err(|error| ("handler_setup_failed", error.to_string()))?
            .with_watch_policy(policy.clone())
            .with_synchronization(true)
            .await
            .map_err(|error| ("watcher_setup_failed", error))?,
    );
    let result = owner::watch(root, handler.clone(), shutdown, policy).await;
    let closed = handler.close().await;
    let _idle_fences = result.map_err(|error| ("owner_transport_failed", error))?;
    closed.map_err(|error| ("storage_shutdown_failed", error.to_string()))?;
    Ok(ExitCode::SUCCESS)
}

enum OwnerAdmission<T> {
    Serving(T),
    Primary(Arc<RocksProjectRuntime>),
    Shutdown,
}

pub(super) enum OwnerStartupError {
    Probe(String),
    ProbeStopped(RocksError),
    Open(RocksProjectError),
}

impl OwnerStartupError {
    fn report(self, contended: bool) -> (&'static str, String) {
        match self {
            Self::ProbeStopped(OWNER_DEADLINE)
            | Self::Open(RocksProjectError::Storage(OWNER_DEADLINE))
                if contended =>
            {
                ("project_open_failed", held_lease_deadline())
            }
            Self::Probe(message) => ("owner_probe_failed", message),
            Self::ProbeStopped(error) => ("owner_probe_failed", error.to_string()),
            Self::Open(error) => ("project_open_failed", error.to_string()),
        }
    }
}

enum OwnerWait<'wait> {
    Watch(&'wait mut owner::Shutdown),
    Stdio(&'wait mut StdioWait),
}

#[derive(Default)]
struct StdioWait {
    #[cfg(unix)]
    termination: Option<(
        tokio::signal::unix::Signal,
        Arc<std::sync::atomic::AtomicBool>,
    )>,
}

type AdmissionResult<T> = Result<OwnerAdmission<T>, (&'static str, String)>;

/// A primary may hold storage before binding its socket or after removing it to drain.
async fn admit_owner<T>(
    root: &Path,
    creation: StoreCreation,
    timeout: Duration,
    wait: OwnerWait<'_>,
    probe: impl AsyncFn(&Path, &StorageRequest) -> Result<Option<T>, OwnerStartupError>,
) -> AdmissionResult<T> {
    let request = StorageRequest::new(timeout)
        .map_err(|error| ("request_setup_failed", error.to_string()))?;
    let try_open = async || {
        if let Some(serving) = probe(root, &request).await? {
            return Ok(Some(OwnerAdmission::Serving(serving)));
        }
        match RocksProjectRuntime::open_with_creation(root, creation, &request).await {
            Ok(runtime) => Ok(Some(OwnerAdmission::Primary(runtime))),
            Err(RocksProjectError::Storage(RocksError::WriterBusy)) if cfg!(unix) => Ok(None),
            Err(error) => Err(OwnerStartupError::Open(error)),
        }
    };
    if let Some(admission) = try_open().await.map_err(|error| error.report(false))? {
        return Ok(admission);
    }
    let retry = retry_busy_owner(
        async { OwnerStartupError::Open(request.stopped().await.into()) },
        try_open,
    );
    match wait {
        OwnerWait::Watch(shutdown) => {
            finish_owner_wait(
                &request,
                async {
                    shutdown.requested().await;
                    Ok(())
                },
                retry,
            )
            .await
        }
        #[cfg(unix)]
        OwnerWait::Stdio(wait) => wait_for_stdio_owner(wait, &request, retry),
        #[cfg(not(unix))]
        OwnerWait::Stdio(wait) => {
            let _ = wait;
            Err(("project_open_failed", RocksError::WriterBusy.to_string()))
        }
    }
}

/// The contended stdio server needs its interrupt listener only for the admission wait.
/// Dropping this listener restores the exact inherited interrupt disposition.
#[cfg(unix)]
fn wait_for_stdio_owner<T>(
    wait: &mut StdioWait,
    request: &StorageRequest,
    retry: impl Future<Output = Result<OwnerAdmission<T>, OwnerStartupError>>,
) -> AdmissionResult<T> {
    use signal_hook::{consts::SIGTERM, flag::register_conditional_default};
    use tokio::signal::unix::{SignalKind, signal};
    use zruntime::{
        LocalRuntime,
        signal::{Signal, Signals},
    };
    let setup_error = |_| {
        (
            "signal_setup_failed",
            "MCP admission signal observer unavailable".to_owned(),
        )
    };
    // Tokio services storage and timers on its worker threads while this
    // thread polls the scoped signal listener and the admission future.
    // block_in_place needs the multi-thread runtime (#[tokio::main]); keep
    // admission on it. A SIGINT landing between the final poll and the
    // listener drop is consumed once; the next one sees the restored action.
    tokio::task::block_in_place(|| {
        let driver = LocalRuntime::new().map_err(setup_error)?;
        driver.block_on(async {
            let mut interrupt = Signals::new(&driver, [Signal::Interrupt]).map_err(setup_error)?;
            let terminate = signal(SignalKind::terminate()).map_err(setup_error)?;
            let use_default = Arc::new(std::sync::atomic::AtomicBool::new(false));
            register_conditional_default(SIGTERM, use_default.clone()).map_err(setup_error)?;
            let (terminate, _) = wait.termination.insert((terminate, use_default));
            let shutdown = async {
                tokio::select! {
                    received = interrupt.recv() => received.map(|_| ()),
                    _ = terminate.recv() => Ok(()),
                }
            };
            finish_owner_wait(request, shutdown, retry).await
        })
    })
}

async fn finish_owner_wait<T>(
    request: &StorageRequest,
    shutdown: impl Future<Output = std::io::Result<()>>,
    retry: impl Future<Output = Result<OwnerAdmission<T>, OwnerStartupError>>,
) -> AdmissionResult<T> {
    use futures_util::FutureExt as _;

    tokio::pin!(shutdown, retry);
    let (signal, drained) = tokio::select! {
        biased;
        signal = &mut shutdown => {
            request.cancel();
            (signal, retry.await.ok())
        }
        result = &mut retry => {
            let admission = result.map_err(|error| error.report(true))?;
            // The final probe may have queued a signal in the same poll that admitted the owner.
            let Some(signal) = shutdown.as_mut().now_or_never() else { return Ok(admission) };
            request.cancel();
            (signal, Some(admission))
        }
    };
    if let Some(OwnerAdmission::Primary(runtime)) = drained {
        runtime
            .shutdown()
            .await
            .map_err(|error| ("storage_shutdown_failed", error.to_string()))?;
    }
    signal.map_err(|_| {
        (
            "signal_wait_failed",
            "MCP admission signal observer failed".to_owned(),
        )
    })?;
    Ok(OwnerAdmission::Shutdown)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_queued_by_the_final_probe_is_observed_before_handoff()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHILD: &str = "CODEVETRA_TEST_STDIO_HANDOFF_INTERRUPT";
        if std::env::var_os(CHILD).is_none() {
            // Signal dispositions belong to the process, including under parallel libtest.
            let test = std::thread::current();
            let mut child = tokio::process::Command::new(std::env::current_exe()?);
            child
                .args(["--exact", test.name().ok_or("test thread has no name")?])
                .env(CHILD, "1")
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(30), child.output()).await??;
            let stdout = std::str::from_utf8(&output.stdout)?;
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        let project = tempfile::tempdir()?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let primary = RocksProjectRuntime::open(project.path(), &request).await?;
        let retry = async {
            signal_hook::low_level::raise(signal_hook::consts::SIGINT)
                .unwrap_or_else(|error| panic!("could not deliver SIGINT: {error}"));
            Ok(OwnerAdmission::<()>::Primary(primary.clone()))
        };
        assert!(matches!(
            wait_for_stdio_owner(&mut StdioWait::default(), &request, retry),
            Ok(OwnerAdmission::Shutdown)
        ));
        let next = StorageRequest::new(Duration::from_secs(30))?;
        RocksProjectRuntime::open(project.path(), &next)
            .await?
            .shutdown()
            .await?;
        drop(primary);
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_drains_a_primary_admitted_by_the_pending_retry()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let request = StorageRequest::new(Duration::from_secs(30))?;
        let primary = RocksProjectRuntime::open(project.path(), &request).await?;
        let signal = std::future::ready(Ok(()));
        let retry = async {
            assert_eq!(request.check(), Err(RocksError::Cancelled));
            Ok(OwnerAdmission::<()>::Primary(primary.clone()))
        };
        assert!(matches!(
            finish_owner_wait(&request, signal, retry).await,
            Ok(OwnerAdmission::Shutdown)
        ));
        let next = StorageRequest::new(Duration::from_secs(30))?;
        // Keep our strong reference alive: dropping the last Arc would also release storage.
        let reopened = RocksProjectRuntime::open(project.path(), &next).await?;
        reopened.shutdown().await?;
        drop(primary);
        Ok(())
    }

    #[tokio::test]
    async fn a_retry_keeps_the_owner_admitted_as_the_request_expires()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(matches!(
            complete_probe_at_deadline(Ok(Some(()))).await?,
            Ok(OwnerAdmission::Serving(()))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn a_retry_keeps_the_probe_failure_returned_as_the_request_expires()
    -> Result<(), Box<dyn std::error::Error>> {
        let failure = "native project owner endpoint is unsafe";
        assert_eq!(
            complete_probe_at_deadline(Err(failure.to_owned()))
                .await?
                .err(),
            Some(("owner_probe_failed", failure.to_owned()))
        );
        Ok(())
    }

    async fn complete_probe_at_deadline(
        completion: Result<Option<()>, String>,
    ) -> Result<AdmissionResult<()>, Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let held = RocksProjectRuntime::open(
            project.path(),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
        let first_probe = std::cell::Cell::new(true);
        let mut shutdown = owner::Shutdown::new()?;
        let result = admit_owner(
            project.path(),
            StoreCreation::IfMissing,
            Duration::from_secs(2),
            OwnerWait::Watch(&mut shutdown),
            async |_, request| {
                if first_probe.replace(false) {
                    return Ok(None);
                }
                let _deadline = request.stopped().await;
                completion.clone().map_err(OwnerStartupError::Probe)
            },
        )
        .await;
        held.shutdown().await?;
        Ok(result)
    }

    #[tokio::test]
    async fn startup_deadline_reports_the_held_storage_lease()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let runtime = RocksProjectRuntime::open(
            project.path(),
            &StorageRequest::new(Duration::from_secs(30))?,
        )
        .await?;
        let policy =
            crate::watch_policy::WatchPolicy::new(crate::watch_policy::IdleExit::default(), None);
        let (phase, message) = run_watch(project.path(), &policy, Duration::from_secs(2))
            .await
            .err()
            .ok_or("watch acquired held storage")?;
        runtime.shutdown().await?;
        assert_eq!(phase, "project_open_failed");
        assert!(message.contains("operation_deadline"), "{message}");
        assert!(
            message.contains("another project storage owner or writer is active"),
            "{message}"
        );
        Ok(())
    }
}

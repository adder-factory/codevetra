//! `RocksDB`-only routing and verified, project-local source rebuilds.

use std::{path::Path, process::ExitCode, sync::Arc, time::Duration};

use clap::{Args, ValueEnum};
use codevetra_agent::{RocksIndexOptions, RocksProjectError, RocksProjectRuntime};
use codevetra_config::{record_rocksdb_migration, storage_migration_guard};
use codevetra_db::rocks::{RocksError, StorageRequest};
use codevetra_mcp::ProtocolServer;
use serde_json::json;

use crate::{McpServeArguments, OutputFormat, print_serialized};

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
    #[arg(long, default_value = ".")]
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
    let mut wait_signals = None;
    let admission = admit_owner(
        &arguments.project_path,
        OWNER_STARTUP_TIMEOUT,
        || Ok(wait_signals.insert(owner::Shutdown::new()?)),
        owner::existing_session,
    )
    .await
    .map_err(|(_, error)| error)?;
    let serving = serve_admitted(arguments, config, read_only, admission);
    #[cfg(unix)]
    if let Some(mut shutdown) = wait_signals {
        // Tokio keeps its handlers installed. Cover teardown (which may still
        // be reading stdin) as well as a signal already queued during admission.
        owner::resume_stdio_signal_defaults()?;
        return tokio::select! {
            biased;
            signal = shutdown.requested() => crate::supervised_index::end_process_by(signal),
            result = serving => result,
        };
    }
    serving.await
}

async fn serve_admitted(
    arguments: McpServeArguments,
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
            ProtocolServer::new(config, proxy)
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
    let result = owner::serve(&arguments.project_path, handler.clone(), config).await;
    let shutdown = handler.close().await.map_err(|error| error.to_string());
    result?;
    shutdown?;
    Ok(ExitCode::SUCCESS)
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
        timeout,
        || Ok(&mut shutdown),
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

/// A primary may hold storage before binding its socket or after removing it to drain.
async fn admit_owner<'wait, T>(
    root: &Path,
    timeout: Duration,
    wait_signals: impl FnOnce() -> Result<&'wait mut owner::Shutdown, String>,
    probe: impl AsyncFn(&Path, &StorageRequest) -> Result<Option<T>, String>,
) -> Result<OwnerAdmission<T>, (&'static str, String)> {
    let request = StorageRequest::new(timeout)
        .map_err(|error| ("request_setup_failed", error.to_string()))?;
    let try_open = async || {
        if let Some(serving) = probe(root, &request)
            .await
            .map_err(|error| ("owner_probe_failed", error))?
        {
            return Ok(Some(OwnerAdmission::Serving(serving)));
        }
        match RocksProjectRuntime::open(root, &request).await {
            Ok(runtime) => Ok(Some(OwnerAdmission::Primary(runtime))),
            Err(RocksProjectError::Storage(RocksError::WriterBusy)) if cfg!(unix) => Ok(None),
            Err(error) => Err(("project_open_failed", error.to_string())),
        }
    };
    if let Some(admission) = try_open().await? {
        return Ok(admission);
    }
    let shutdown = wait_signals().map_err(|error| ("signal_setup_failed", error))?;
    eprintln!("codevetra: native project owner is active; waiting for storage admission");
    let retry = async {
        let mut delay = INITIAL_OWNER_RETRY;
        loop {
            tokio::select! {
                biased;
                error = request.stopped() => return Err(("project_open_failed", error.to_string())),
                () = tokio::time::sleep(delay) => {}
            }
            if let Some(admission) = try_open().await? {
                return Ok(admission);
            }
            delay = (delay * 2).min(MAXIMUM_OWNER_RETRY);
        }
    };
    tokio::pin!(retry);
    let result = tokio::select! {
        biased;
        _ = shutdown.requested() => {
            request.cancel();
            let _drained = retry.await;
            return Ok(OwnerAdmission::Shutdown);
        }
        result = &mut retry => result,
    };
    request.check().map_err(|stopped| {
        (
            "project_open_failed",
            format!("{stopped} ({})", RocksError::WriterBusy),
        )
    })?;
    result
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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

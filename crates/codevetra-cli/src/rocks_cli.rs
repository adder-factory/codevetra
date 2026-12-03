//! `RocksDB`-only routing and verified, project-local source rebuilds.

use std::{path::Path, process::ExitCode, sync::Arc, time::Duration};

use clap::{Args, ValueEnum};
use codevetra_agent::{RocksIndexOptions, RocksProjectRuntime};
use codevetra_config::{record_rocksdb_migration, storage_migration_guard};
use codevetra_db::rocks::StorageRequest;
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

fn request() -> Result<StorageRequest, String> {
    StorageRequest::new(Duration::from_secs(300)).map_err(|error| error.to_string())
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
    if let Some(_session_pin) = owner::existing_session(&arguments.project_path).await? {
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
    let runtime = RocksProjectRuntime::open(&arguments.project_path, &request()?)
        .await
        .map_err(|error| error.to_string())?;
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
    match run_watch(root, &policy).await {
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
) -> Result<ExitCode, (&'static str, String)> {
    let mut shutdown = owner::Shutdown::new().map_err(|error| ("signal_setup_failed", error))?;
    let request = request().map_err(|error| ("request_setup_failed", error))?;
    let mut reported_busy = false;
    let runtime = loop {
        if let Some(client) = owner::OwnerClient::connect(root)
            .await
            .map_err(|error| ("owner_probe_failed", error))?
        {
            let peer = client.peer();
            let binary = client.binary().await;
            eprintln!(
                "The {} is already serving this project and handles its sync requests.",
                peer.description(binary.as_ref().map(|b| b.version.as_str()))
            );
            policy.record("owner_already_serving", None).await;
            return Ok(ExitCode::SUCCESS);
        }
        match RocksProjectRuntime::open(root, &request).await {
            Ok(runtime) => break runtime,
            // A primary can hold storage before binding its listener or after
            // removing it to drain. Recheck both under the same request deadline.
            Err(codevetra_agent::RocksProjectError::Storage(
                codevetra_db::rocks::RocksError::WriterBusy,
            )) => {
                if !reported_busy {
                    eprintln!(
                        "codevetra: native project owner is active; waiting for storage admission"
                    );
                    reported_busy = true;
                }
                tokio::select! {
                    biased;
                    () = shutdown.requested() => return Ok(ExitCode::SUCCESS),
                    error = request.stopped() => return Err(("project_open_failed", error.to_string())),
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
            Err(error) => return Err(("project_open_failed", error.to_string())),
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

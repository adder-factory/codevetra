//! Project-scoped management of the existing native watcher.
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::{
    OutputFormat,
    watch_policy::{IdleExit, LOG_PATH},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod managed;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod manager;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod registration;

#[derive(Debug, Args)]
pub(crate) struct ServiceArguments {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Install the project watcher without waking a dormant project.
    Install(Configure),
    /// Install if necessary, then start or resume this project's watcher.
    Start(Configure),
    /// Stop the watcher and remove its owned registration (also named uninstall).
    #[command(visible_alias = "uninstall")]
    Stop(Project),
    /// Stop the watcher while retaining its on-demand registration.
    Disable(Project),
    /// Show registration, service manager state, and native owner availability.
    Status(Project),
    /// List owned registrations for this user, including parked projects.
    List {
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },
}

#[derive(Clone, Debug, Args)]
struct Project {
    #[arg(short = 'p', long, default_value = ".")]
    project_path: PathBuf,
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

#[derive(Debug, Args)]
struct Configure {
    #[command(flatten)]
    project: Project,
    /// Exit after this much source and client inactivity (default 30m, range 1s to 168h).
    #[arg(long)]
    idle_exit: Option<IdleExit>,
    /// Linux mount point that must be mounted before the watcher starts.
    #[arg(long, value_name = "ABSOLUTE_MOUNT_POINT")]
    requires_mounts_for: Option<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WatcherRegistration {
    pub(crate) registration: String,
    pub(crate) idle_exit_seconds: Option<u64>,
    pub(crate) executable_current: Option<bool>,
    pub(crate) log_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) log_unavailable_reason: Option<String>,
}

impl WatcherRegistration {
    pub(super) fn state(registration: &'static str) -> Self {
        Self {
            registration: registration.to_owned(),
            idle_exit_seconds: None,
            executable_current: None,
            log_path: LOG_PATH.to_owned(),
            log_unavailable_reason: None,
        }
    }
}

pub(crate) async fn observation(project: &Path) -> WatcherRegistration {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let root = project.to_owned();
        tokio::task::spawn_blocking(move || {
            registration::Registration::inspect(&root, None).map(|r| r.report())
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| WatcherRegistration::state("unavailable"))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = project;
        WatcherRegistration::state("unsupported")
    }
}

pub(crate) async fn repin(
    project: &Path,
    executable: &Path,
) -> Result<Option<&'static str>, String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        managed::repin(project, executable).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (project, executable);
        Ok(None)
    }
}

pub(crate) async fn run(arguments: ServiceArguments) -> Result<ExitCode, String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        managed::run(arguments.action).await
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = arguments;
        Err("managed watchers require macOS launchd or Linux systemd --user".to_owned())
    }
}

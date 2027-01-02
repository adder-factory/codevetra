//! Project-scoped management of the existing native watcher.
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::{
    OutputFormat,
    auto_sync::WatcherActivity,
    watch_policy::{IdleExit, LOG_PATH},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod managed;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod manager;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod registration;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use managed::tests::FixtureWatcher;

#[derive(Debug, Args)]
pub(crate) struct ServiceArguments {
    #[command(subcommand)]
    action: Action,
}

impl ServiceArguments {
    /// The project whose watcher this command would register or start.
    pub(crate) fn watched_project_mut(&mut self) -> Option<&mut PathBuf> {
        match &mut self.action {
            Action::Install(configure) | Action::Start(configure) => {
                Some(&mut configure.project.project_path)
            }
            Action::Stop(_) | Action::Disable(_) | Action::Status(_) | Action::List { .. } => None,
        }
    }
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
    ///
    /// watcherService.running describes the live project watcher. An unmanaged
    /// watcher can be running even when the service manager has no registration.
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
    pub(crate) running: Option<bool>,
    pub(crate) pid: Option<std::num::NonZeroU32>,
    pub(crate) idle_exit_seconds: Option<u64>,
    pub(crate) executable_current: Option<bool>,
    pub(crate) log_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) log_unavailable_reason: Option<String>,
}

impl WatcherRegistration {
    pub(crate) fn observe(
        &mut self,
        activity: Option<WatcherActivity>,
        pid: Option<std::num::NonZeroU32>,
    ) {
        self.running = activity.map(|state| !matches!(state, WatcherActivity::Inactive));
        self.pid = pid.filter(|_| self.running == Some(true));
        if self.registration == "absent" {
            match self.running {
                Some(true) => "unmanaged".clone_into(&mut self.registration),
                None => "unavailable".clone_into(&mut self.registration),
                Some(false) => {}
            }
        }
        if let Some(WatcherActivity::Headless(idle)) = activity {
            self.idle_exit_seconds = Some(idle.seconds());
        }
    }

    /// A socket alone could be a read-only owner. The version probe neither
    /// starts synchronization nor renews the existing watcher's idle window.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn observe_owner(&mut self, root: &Path) -> Option<bool> {
        match super::owner::OwnerClient::connect(root).await {
            Ok(Some(client)) => {
                let pid = client.peer().pid();
                self.observe(client.watcher().await, pid);
                Some(true)
            }
            Ok(None) => {
                self.observe(Some(WatcherActivity::Inactive), None);
                Some(false)
            }
            Err(_) => {
                self.observe(None, None);
                None
            }
        }
    }

    pub(super) fn state(registration: &'static str) -> Self {
        Self {
            registration: registration.to_owned(),
            running: None,
            pid: None,
            idle_exit_seconds: None,
            executable_current: None,
            log_path: LOG_PATH.to_owned(),
            log_unavailable_reason: None,
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn registration(project: &Path) -> WatcherRegistration {
    let root = project.to_owned();
    tokio::task::spawn_blocking(move || {
        registration::Registration::inspect(&root, None).map(|r| r.report())
    })
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_else(|| WatcherRegistration::state("unavailable"))
}

/// Managed watchers exist only on macOS and Linux, so nothing is registered here.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn registration(_project: &Path) -> impl Future<Output = WatcherRegistration> {
    std::future::ready(WatcherRegistration::state("unsupported"))
}

/// Fallback for a doctor that could not obtain a project-scoped tool result.
pub(crate) async fn observation(project: &Path) -> WatcherRegistration {
    let report = registration(project).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let mut report = report;
        report.observe_owner(project).await;
        report
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    report
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WatcherRepin {
    Ready(Option<&'static str>),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Pending(WatcherIdentity),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ExternalOwner(WatcherIdentity),
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Newer(ManagedOwnerConflict),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ManagedOwnerConflict {
    pub(crate) peer: super::owner::OwnerPeer,
    pub(crate) version: Option<String>,
    pub(crate) observed: Option<u16>,
    pub(crate) required: u16,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) enum ManagedBinary {
    /// The installed binary's required generation contract.
    Current(u16),
    NeedsUpgrade(u16),
    Unverified,
    Newer(ManagedOwnerConflict),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatcherIdentity {
    pub(crate) manager_pid: Option<std::num::NonZeroU32>,
    pub(crate) socket_pid: Option<std::num::NonZeroU32>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn repin(
    project: &Path,
    executable: &Path,
    installed: &str,
) -> Result<WatcherRepin, String> {
    managed::repin(project, executable, installed).await
}

/// Managed watchers exist only on macOS and Linux, so there is nothing to repin.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn repin(
    _project: &Path,
    _executable: &Path,
    _installed: &str,
) -> impl Future<Output = Result<WatcherRepin, String>> {
    std::future::ready(Ok(WatcherRepin::Ready(None)))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn run(arguments: ServiceArguments) -> Result<ExitCode, String> {
    managed::run(arguments.action).await
}

/// Managed watchers exist only on macOS and Linux.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn run(_arguments: ServiceArguments) -> impl Future<Output = Result<ExitCode, String>> {
    std::future::ready(Err(
        "managed watchers require macOS launchd or Linux systemd --user".to_owned(),
    ))
}

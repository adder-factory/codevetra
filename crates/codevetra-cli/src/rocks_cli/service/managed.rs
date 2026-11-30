use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use super::{
    Action, Configure, Project, WatcherRepin,
    manager::{Manager, Operation, State},
    registration::{self, Registration},
};
use serde_json::json;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Intent {
    Install,
    Start,
    Remove,
    Disable,
    Status,
    /// Only a verified socket peer may be restarted by a registration repair.
    Upgrade(Option<std::num::NonZeroU32>),
}

pub(super) async fn run(action: Action) -> Result<ExitCode, String> {
    let (project, intent, options) = match action {
        Action::List { format } => {
            let projects = tokio::task::spawn_blocking(registration::list)
                .await
                .map_err(|_| worker())??;
            crate::print_serialized(&json!({"projects":projects}), format)?;
            return Ok(ExitCode::SUCCESS);
        }
        Action::Install(config) => (config.project.clone(), Intent::Install, Some(config)),
        Action::Start(config) => (config.project.clone(), Intent::Start, Some(config)),
        Action::Stop(project) => (project, Intent::Remove, None),
        Action::Disable(project) => (project, Intent::Disable, None),
        Action::Status(project) => (project, Intent::Status, None),
    };
    let Project {
        project_path,
        format,
    } = project;
    let result = change(project_path, None, intent, options).await?;
    crate::print_serialized(&result, format)?;
    Ok(ExitCode::SUCCESS)
}

pub(super) async fn repin(
    project: &Path,
    executable: &Path,
    verified_pid: Option<std::num::NonZeroU32>,
) -> Result<WatcherRepin, String> {
    let root = project.to_owned();
    match tokio::task::spawn_blocking(move || Registration::repin_presence(&root))
        .await
        .map_err(|_| worker())??
    {
        registration::RegistrationPresence::Absent => return Ok(WatcherRepin::Unchanged(None)),
        registration::RegistrationPresence::Uninspectable => {
            return Ok(WatcherRepin::Unchanged(Some(
                "The watcher registration directory could not be inspected. Check `codevetra service status` if a watcher was installed.",
            )));
        }
        registration::RegistrationPresence::Present => {}
    }
    change(
        project.to_owned(),
        Some(executable.to_owned()),
        Intent::Upgrade(verified_pid),
        None,
    )
    .await
    .map(|_| WatcherRepin::Applied)
}

fn worker() -> String {
    "service registration worker failed".to_owned()
}

async fn change(
    root: PathBuf,
    executable: Option<PathBuf>,
    intent: Intent,
    options: Option<Configure>,
) -> Result<serde_json::Value, String> {
    // The directory lock, when taken, is held until the change is reported.
    let (mut registration, _guard) = tokio::task::spawn_blocking(move || {
        inspect_for_change(&root, executable.as_deref(), intent, options)
    })
    .await
    .map_err(|_| worker())??;
    let manager = Manager::new(registration.backend);
    if registration.removal_pending() && intent != Intent::Status {
        registration = finish_remove(registration, &manager).await?;
        if intent == Intent::Remove {
            return Ok(report(&registration, manager.inspect(&registration).await.ok()).await);
        }
    }
    if matches!(intent, Intent::Upgrade(_)) && !registration.installed() {
        return Ok(serde_json::Value::Null);
    }
    let state = manager.inspect(&registration).await;
    if intent == Intent::Status {
        return Ok(report(&registration, state.ok()).await);
    }
    registration = apply_intent(registration, &manager, state?, intent).await?;
    if matches!(intent, Intent::Upgrade(_)) {
        return Ok(serde_json::Value::Null);
    }
    Ok(report(&registration, manager.inspect(&registration).await.ok()).await)
}

/// Inspect the registration and, for a change that can touch an owned
/// definition, lock its directory and inspect again under that lock.
fn inspect_for_change(
    root: &Path,
    executable: Option<&Path>,
    intent: Intent,
    options: Option<Configure>,
) -> Result<(Registration, Option<std::fs::File>), String> {
    let inspect = || Registration::inspect(root, executable);
    let mut r = inspect()?;
    let guard = if intent != Intent::Status
        && (r.installed()
            || r.removal_pending()
            || matches!(intent, Intent::Start | Intent::Install))
    {
        let guard = r.lock_directory()?;
        r = inspect()?;
        r.verify_directory_lock(&guard)?;
        Some(guard)
    } else {
        None
    };
    if let Some(options) = options {
        r.configure(&options)?;
    }
    Ok((r, guard))
}

/// Carry out the intent against the inspected manager state. A status intent
/// changes nothing.
async fn apply_intent(
    registration: Registration,
    manager: &Manager,
    state: State,
    intent: Intent,
) -> Result<Registration, String> {
    if state.loaded && !registration.installed() {
        return Err("refusing to change a service without its owned registration".to_owned());
    }
    match intent {
        Intent::Status => Ok(registration),
        Intent::Remove | Intent::Disable => {
            if !registration.installed() {
                return Err("no owned watcher registration exists".to_owned());
            }
            if intent == Intent::Disable {
                disable(registration, manager, state).await
            } else {
                remove(registration, manager, state).await
            }
        }
        Intent::Install | Intent::Start | Intent::Upgrade(_) => {
            configure(registration, manager, state, intent).await
        }
    }
}

async fn remove(
    mut r: Registration,
    manager: &Manager,
    state: State,
) -> Result<Registration, String> {
    stop(manager, &r, state).await?;
    r = write(r, Registration::clear_resume).await?;
    r = write(r, Registration::begin_remove).await?;
    finish_remove(r, manager).await
}

async fn report(r: &Registration, state: Option<State>) -> serde_json::Value {
    let owner = crate::rocks_cli::owner::OwnerClient::connect(&r.root)
        .await
        .ok()
        .map(|client| client.is_some());
    json!({"storage":"rocksdb","manager":r.backend.name(),"registered":r.installed(),
        "loaded":state.map(|s| s.loaded),"running":state.map(|s| s.running),"ownerAvailable":owner,"survivesMcpDisconnect":true,
        "restartPending":r.resume_pending,"label":r.label,"watcherService":r.report()})
}

pub(super) async fn disable(
    mut r: Registration,
    manager: &Manager,
    state: State,
) -> Result<Registration, String> {
    stop(manager, &r, state).await?;
    r = write(r, Registration::clear_resume).await?;
    if r.is_legacy() {
        // A booted-out legacy definition would still be discovered at the next login.
        r = write(r, Registration::install).await?;
    }
    Ok(r)
}

async fn finish_remove(r: Registration, manager: &Manager) -> Result<Registration, String> {
    manager.apply(Operation::Reload, &r).await?;
    write(r, Registration::finish_remove).await
}

async fn stop(manager: &Manager, r: &Registration, state: State) -> Result<(), String> {
    if state.loaded {
        manager.apply(Operation::Stop, r).await?;
    }
    Ok(())
}

async fn write(
    mut r: Registration,
    operation: fn(&mut Registration) -> Result<(), String>,
) -> Result<Registration, String> {
    tokio::task::spawn_blocking(move || {
        operation(&mut r)?;
        Ok(r)
    })
    .await
    .map_err(|_| worker())?
}

async fn configure(
    mut r: Registration,
    manager: &Manager,
    state: State,
    intent: Intent,
) -> Result<Registration, String> {
    if let Intent::Upgrade(verified_pid) = intent
        && state.running
        && (verified_pid.is_none() || verified_pid != state.pid)
    {
        let pid = state
            .pid
            .map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
        return Err(format!(
            "The managed watcher (PID {pid}) is running and its version is unverified. Wait for it to finish starting, or restart it with the installed binary, then rerun `codevetra upgrade --apply --project-path <path>` to resume."
        ));
    }
    let changed = r.changed()?;
    let restart = state.running && (changed || matches!(intent, Intent::Upgrade(_)));
    let unload = state.loaded && (changed || restart);
    if restart {
        r = write(r, Registration::mark_resume).await?;
    }
    if unload {
        stop(manager, &r, state).await?;
    }
    if changed {
        r = write(r, Registration::install).await?;
    }
    // A previous write may have succeeded before daemon-reload failed.
    manager.apply(Operation::Reload, &r).await?;
    if r.resume_pending || (intent == Intent::Start && !state.running) {
        if r.backend == registration::Backend::Launchd && (unload || !state.loaded) {
            manager.apply(Operation::Load, &r).await?;
        } else {
            manager.apply(Operation::Start, &r).await?;
        }
        r = write(r, Registration::clear_resume).await?;
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::super::registration::Backend;
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn systemctl_lifecycle_repins_running_watchers_and_preserves_parked_policy() -> TestResult
    {
        let fixture = tempfile::tempdir()?;
        let dir = fixture.path().canonicalize()?;
        let manager = create_systemctl_fixture(&dir)?;

        let installed = install_watcher(&manager, &dir).await?;
        start_installed_watcher(&manager, installed).await?;
        let running = retry_running_upgrade_after_start_failure(&manager, &dir).await?;
        assert_repinned_unit(&running.path)?;
        let parked = stop_and_upgrade_parked_watcher(&manager, &dir, &running).await?;
        retry_removal_after_reload_failure(&manager, &dir, parked).await
    }

    fn create_systemctl_fixture(dir: &Path) -> std::io::Result<Manager> {
        let program = dir.join("systemctl");
        fs::write(
            &program,
            r#"#!/bin/sh
set -eu
test "$1" = "--user"
shift
printf '%s\n' "$*" >> "$0.calls"
case "$1" in
  show)
    test "$2" = "--property=LoadState,ActiveState,FragmentPath,MainPID"
    test "$3" = "$(cat "$0.unit")"
    printf 'LoadState=loaded\nActiveState=%s\nFragmentPath=%s/%s\nMainPID=42\n' "$(cat "$0.state")" "$(dirname "$0")" "$3"
    ;;
  daemon-reload) test "$#" = 1 && test ! -e "$0.fail-reload" ;;
  start|stop)
    test "$#" = 2
    test "$2" = "$(cat "$0.unit")"
    if test "$1" = start && test -f "$0.fail-start"; then exit 1; fi
    if test "$1" = start; then echo active; else echo inactive; fi > "$0.state"
    ;;
  *) exit 1 ;;
esac
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        Ok(Manager::fixture(Backend::Systemd, program))
    }

    #[tokio::test]
    async fn upgrade_leaves_a_running_watcher_with_unverified_identity_alone() -> TestResult {
        let dir = tempfile::tempdir()?;
        let manager = create_systemctl_fixture(dir.path())?;
        let installed = install_watcher(&manager, dir.path()).await?;
        start_installed_watcher(&manager, installed).await?;
        let watcher = project_registration(dir.path(), "/opt/example/current/bin/codevetra")?;
        let state = manager.inspect(&watcher).await?;
        assert!(state.running);
        let calls = dir.path().join("systemctl.calls");
        let before = fs::read_to_string(&calls)?;
        assert!(
            configure(watcher, &manager, state, Intent::Upgrade(None))
                .await
                .is_err()
        );
        let watcher = project_registration(dir.path(), "/opt/example/current/bin/codevetra")?;
        assert!(
            configure(
                watcher,
                &manager,
                state,
                Intent::Upgrade(std::num::NonZeroU32::new(43))
            )
            .await
            .is_err()
        );
        assert_eq!(fs::read_to_string(calls)?, before);
        Ok(())
    }

    fn project_registration(dir: &Path, executable: &str) -> Result<Registration, String> {
        Registration::at(
            "/srv/example".into(),
            executable.into(),
            Backend::Systemd,
            dir,
        )
    }

    async fn install_watcher(manager: &Manager, dir: &Path) -> TestResult<Registration> {
        let mut r = project_registration(dir, "/opt/example/old")?;
        r.configure(&Configure {
            project: Project {
                project_path: r.root.clone(),
                format: crate::OutputFormat::Json,
            },
            idle_exit: Some("10m".parse()?),
            requires_mounts_for: Some("/srv".into()),
        })?;
        fs::write(
            dir.join("systemctl.unit"),
            r.path
                .file_name()
                .ok_or("unit name missing")?
                .as_encoded_bytes(),
        )?;
        fs::write(dir.join("systemctl.state"), "inactive")?;
        let r = configure(r, manager, State::default(), Intent::Install).await?;
        assert!(!manager.inspect(&r).await?.running);
        Ok(r)
    }

    async fn start_installed_watcher(manager: &Manager, installed: Registration) -> TestResult {
        let r = configure(
            installed,
            manager,
            State {
                loaded: true,
                running: false,
                pid: None,
            },
            Intent::Start,
        )
        .await?;
        assert!(manager.inspect(&r).await?.running);
        Ok(())
    }

    async fn retry_running_upgrade_after_start_failure(
        manager: &Manager,
        dir: &Path,
    ) -> TestResult<Registration> {
        let executable = "/opt/example/current/bin/codevetra";
        let running = project_registration(dir, executable)?;
        let state = manager.inspect(&running).await?;
        fs::write(dir.join("systemctl.fail-start"), "")?;
        assert!(
            configure(
                running,
                manager,
                state,
                Intent::Upgrade(std::num::NonZeroU32::new(42))
            )
            .await
            .is_err()
        );
        fs::remove_file(dir.join("systemctl.fail-start"))?;
        let retry = project_registration(dir, executable)?;
        assert!(retry.resume_pending);
        let state = manager.inspect(&retry).await?;
        let running = configure(retry, manager, state, Intent::Upgrade(None)).await?;
        assert!(manager.inspect(&running).await?.running);
        Ok(running)
    }

    fn assert_repinned_unit(path: &Path) -> std::io::Result<()> {
        let unit = fs::read_to_string(path)?;
        assert!(unit.contains("ExecStart=\":/opt/example/current/bin/codevetra\""));
        assert!(unit.contains("--idle-exit 600s") && unit.contains("RequiresMountsFor=\"/srv\""));
        Ok(())
    }

    async fn stop_and_upgrade_parked_watcher(
        manager: &Manager,
        dir: &Path,
        running: &Registration,
    ) -> TestResult<Registration> {
        stop(manager, running, manager.inspect(running).await?).await?;
        let parked = project_registration(dir, "/opt/example/next")?;
        let state = manager.inspect(&parked).await?;
        let parked = configure(parked, manager, state, Intent::Upgrade(None)).await?;
        assert!(!manager.inspect(&parked).await?.running);
        let calls = fs::read_to_string(dir.join("systemctl.calls"))?;
        assert_eq!(calls.lines().filter(|l| l.starts_with("start ")).count(), 3);
        Ok(parked)
    }

    async fn retry_removal_after_reload_failure(
        manager: &Manager,
        dir: &Path,
        mut parked: Registration,
    ) -> TestResult {
        parked.begin_remove()?;
        fs::write(dir.join("systemctl.fail-reload"), "")?;
        assert!(finish_remove(parked, manager).await.is_err());
        fs::remove_file(dir.join("systemctl.fail-reload"))?;
        let retry = project_registration(dir, "/opt/example/next")?;
        assert!(retry.removal_pending());
        let removed = finish_remove(retry, manager).await?;
        assert!(!removed.path.exists() && !removed.removal_pending());
        Ok(())
    }
}

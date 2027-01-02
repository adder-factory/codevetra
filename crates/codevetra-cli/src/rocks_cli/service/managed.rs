use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use super::{
    Action, Configure, ManagedBinary, Project, WatcherIdentity, WatcherRepin,
    manager::{Manager, Operation, State},
    registration::{self, Registration},
};
use serde_json::json;

const REPLACEMENT_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Intent {
    Install,
    Start,
    Remove,
    Disable,
    Status,
    Upgrade,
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
    let result = change(project_path, intent, options).await?;
    crate::print_serialized(&result, format)?;
    Ok(ExitCode::SUCCESS)
}

pub(super) async fn repin(
    project: &Path,
    executable: &Path,
    installed: &str,
) -> Result<WatcherRepin, String> {
    let root = project.to_owned();
    match tokio::task::spawn_blocking(move || Registration::repin_presence(&root))
        .await
        .map_err(|_| worker())??
    {
        registration::RegistrationPresence::Absent => return Ok(WatcherRepin::Ready(None)),
        registration::RegistrationPresence::Uninspectable => {
            return Ok(WatcherRepin::Ready(Some(
                "The watcher registration directory could not be inspected. Check `codevetra service status` if a watcher was installed.",
            )));
        }
        registration::RegistrationPresence::Present => {}
    }
    let (registration, _guard) = prepare_change(
        project.to_owned(),
        Some(executable.to_owned()),
        Intent::Upgrade,
        None,
    )
    .await?;
    let manager = Manager::new(registration.backend);
    repin_registered(
        registration,
        &manager,
        executable,
        installed,
        REPLACEMENT_STARTUP_TIMEOUT,
    )
    .await
}

/// A running unit can be repinned while its old binary still owns the store.
/// Authority comes from the manager and socket naming the same live process.
async fn repin_registered(
    mut registration: Registration,
    manager: &Manager,
    executable: &Path,
    installed: &str,
    replacement_timeout: Duration,
) -> Result<WatcherRepin, String> {
    let target = crate::upgrade::ManagedTarget::new(executable, installed);
    if registration.removal_pending() {
        registration = finish_remove(registration, manager).await?;
    }
    if !registration.installed() {
        return Ok(WatcherRepin::Ready(None));
    }
    let state = manager.inspect(&registration).await?;
    if state.running {
        return repin_running(registration, manager, state, target, replacement_timeout).await;
    }
    if state.loaded && (registration.changed()? || registration.resume_pending) {
        // A parked unit can be started externally while its definition is
        // being inspected. A newly running process needs its own restart proof.
        let latest = manager.inspect(&registration).await?;
        if latest.running {
            let (identity, _) = observe_identity(&registration, latest).await?;
            return Ok(WatcherRepin::Pending(identity));
        }
    }
    apply_repin(registration, manager, state, target, replacement_timeout).await
}

async fn repin_running(
    mut registration: Registration,
    manager: &Manager,
    state: State,
    mut target: crate::upgrade::ManagedTarget<'_>,
    replacement_timeout: Duration,
) -> Result<WatcherRepin, String> {
    let deadline = tokio::time::Instant::now() + crate::upgrade::SOURCE_VERIFICATION_TIMEOUT;
    let (identity, decision) =
        serving_binary(&registration, manager, state, target, deadline).await?;
    target.contract = Some(match decision {
        ManagedBinary::Newer(conflict) => return Ok(WatcherRepin::Newer(conflict)),
        ManagedBinary::Unverified
            if identity
                .manager_pid
                .zip(identity.socket_pid)
                .is_some_and(|(manager, socket)| manager != socket) =>
        {
            return Ok(WatcherRepin::ExternalOwner(identity));
        }
        ManagedBinary::Unverified => return Ok(WatcherRepin::Pending(identity)),
        ManagedBinary::Current(_) if !registration.changed()? => {
            if registration.resume_pending {
                manager.apply(Operation::Reload, &registration).await?;
                write(registration, Registration::clear_resume).await?;
            }
            return Ok(WatcherRepin::Ready(None));
        }
        ManagedBinary::Current(required) | ManagedBinary::NeedsUpgrade(required) => required,
    });
    // Record the existing service's resume intent before the final PID
    // fence so no filesystem write separates that fence from the stop.
    let previously_pending = registration.resume_pending;
    registration = write(registration, Registration::mark_resume).await?;
    let fence = async {
        let (latest, _) =
            observe_identity(&registration, manager.inspect(&registration).await?).await?;
        Ok::<_, String>(latest)
    }
    .await;
    if fence.as_ref() != Ok(&identity) {
        if !previously_pending {
            write(registration, Registration::clear_resume)
                .await
                .map_err(|cleanup| {
                    let cause = fence
                        .as_ref()
                        .err()
                        .map_or("watcher owner changed", String::as_str);
                    format!("{cause}. Clearing the unissued restart marker failed ({cleanup}).")
                })?;
        }
        return fence.map(WatcherRepin::Pending);
    }
    apply_repin(registration, manager, state, target, replacement_timeout).await
}

async fn apply_repin(
    registration: Registration,
    manager: &Manager,
    state: State,
    target: crate::upgrade::ManagedTarget<'_>,
    replacement_timeout: Duration,
) -> Result<WatcherRepin, String> {
    let starting = state.running || registration.resume_pending;
    let registration = configure(registration, manager, state, Intent::Upgrade).await?;
    if starting {
        let deadline = tokio::time::Instant::now() + replacement_timeout;
        return wait_for_replacement(&registration, manager, target, deadline).await;
    }
    Ok(WatcherRepin::Ready(None))
}

/// A start acknowledgment can precede the socket bind. Leave the native
/// primary to the replacement until it confirms its build or the wait ends.
async fn wait_for_replacement(
    registration: &Registration,
    manager: &Manager,
    target: crate::upgrade::ManagedTarget<'_>,
    deadline: tokio::time::Instant,
) -> Result<WatcherRepin, String> {
    let mut last = WatcherIdentity {
        manager_pid: None,
        socket_pid: None,
    };
    loop {
        let Some(state) = manager.inspect_until(registration, deadline).await? else {
            return Ok(WatcherRepin::Pending(last));
        };
        let (identity, binary) =
            serving_binary(registration, manager, state, target, deadline).await?;
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(WatcherRepin::Pending(identity));
        }
        match binary {
            ManagedBinary::Current(_) => return Ok(WatcherRepin::Ready(None)),
            ManagedBinary::Newer(conflict) => return Ok(WatcherRepin::Newer(conflict)),
            ManagedBinary::NeedsUpgrade(_) | ManagedBinary::Unverified => {
                last = identity;
                tokio::time::sleep_until(deadline.min(now + Duration::from_millis(100))).await;
            }
        }
    }
}

async fn serving_binary(
    registration: &Registration,
    manager: &Manager,
    state: State,
    target: crate::upgrade::ManagedTarget<'_>,
    deadline: tokio::time::Instant,
) -> Result<(WatcherIdentity, ManagedBinary), String> {
    let (identity, client) = observe_identity_until(registration, state, deadline).await?;
    let Some(client) = client
        .filter(|_| identity.manager_pid.is_some() && identity.manager_pid == identity.socket_pid)
    else {
        return Ok((identity, ManagedBinary::Unverified));
    };
    let binary = target.inspect(client, &registration.root, deadline).await;
    let Some(current_state) = manager.inspect_until(registration, deadline).await? else {
        return Ok((identity, ManagedBinary::Unverified));
    };
    let (current, _) = observe_identity_until(registration, current_state, deadline).await?;
    if current != identity {
        return Ok((current, ManagedBinary::Unverified));
    }
    Ok((identity, binary))
}

async fn observe_identity_until(
    registration: &Registration,
    state: State,
    deadline: tokio::time::Instant,
) -> Result<
    (
        WatcherIdentity,
        Option<crate::rocks_cli::owner::OwnerClient>,
    ),
    String,
> {
    tokio::time::timeout_at(deadline, observe_identity(registration, state))
        .await
        .unwrap_or_else(|_| {
            Ok((
                WatcherIdentity {
                    manager_pid: state.pid.filter(|_| state.running),
                    socket_pid: None,
                },
                None,
            ))
        })
}

async fn observe_identity(
    registration: &Registration,
    state: State,
) -> Result<
    (
        WatcherIdentity,
        Option<crate::rocks_cli::owner::OwnerClient>,
    ),
    String,
> {
    let client =
        crate::rocks_cli::owner::OwnerClient::connect_for_watcher(&registration.root).await?;
    let identity = WatcherIdentity {
        manager_pid: state.pid.filter(|_| state.running),
        socket_pid: client.as_ref().and_then(|client| client.peer().pid()),
    };
    Ok((identity, client))
}

fn worker() -> String {
    "service registration worker failed".to_owned()
}

async fn change(
    root: PathBuf,
    intent: Intent,
    options: Option<Configure>,
) -> Result<serde_json::Value, String> {
    // The directory lock, when taken, is held until the change is reported.
    let (mut registration, _guard) = prepare_change(root, None, intent, options).await?;
    let manager = Manager::new(registration.backend);
    if registration.removal_pending() && intent != Intent::Status {
        registration = finish_remove(registration, &manager).await?;
        if intent == Intent::Remove {
            return Ok(report(&registration, manager.inspect(&registration).await.ok()).await);
        }
    }
    let state = manager.inspect(&registration).await;
    if intent == Intent::Status {
        return Ok(report(&registration, state.ok()).await);
    }
    registration = apply_intent(registration, &manager, state?, intent).await?;
    Ok(report(&registration, manager.inspect(&registration).await.ok()).await)
}

async fn prepare_change(
    root: PathBuf,
    executable: Option<PathBuf>,
    intent: Intent,
    options: Option<Configure>,
) -> Result<(Registration, Option<std::fs::File>), String> {
    tokio::task::spawn_blocking(move || {
        inspect_for_change(&root, executable.as_deref(), intent, options)
    })
    .await
    .map_err(|_| worker())?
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
        Intent::Install | Intent::Start | Intent::Upgrade => {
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
    let mut watcher = r.report();
    let owner = watcher.observe_owner(&r.root).await;
    json!({"storage":"rocksdb","manager":r.backend.name(),"registered":r.installed(),
        "loaded":state.map(|s| s.loaded),"running":state.map(|s| s.running),"ownerAvailable":owner,"survivesMcpDisconnect":true,
        "restartPending":r.resume_pending,"label":r.label,"watcherService":watcher})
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
    let changed = r.changed()?;
    let restart = state.running && (changed || intent == Intent::Upgrade);
    let unload = state.loaded && (changed || restart);
    if restart && !r.resume_pending {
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
        manager
            .apply(start_operation(r.backend, state, unload), &r)
            .await?;
        r = write(r, Registration::clear_resume).await?;
    }
    Ok(r)
}

fn start_operation(backend: registration::Backend, state: State, unloaded: bool) -> Operation {
    if backend == registration::Backend::Launchd && (unloaded || !state.loaded) {
        Operation::Load
    } else {
        Operation::Start
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::registration::Backend;
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn retiring_listener_leaves_the_watcher_identity_unverified() -> TestResult {
        let directory = tempfile::tempdir_in("/tmp")?;
        let root = directory.path().canonicalize()?;
        fs::create_dir(root.join(".codevetra"))?;
        let path = root.join(".codevetra/owner.sock");
        let retiring = tokio::net::UnixListener::bind(&path)?;
        let watcher = FixtureWatcher::running(&root, &root, std::process::id())?;
        let state = watcher.manager.inspect(&watcher.registration).await?;
        let deadline = tokio::time::Instant::now() + REPLACEMENT_STARTUP_TIMEOUT;
        let probe = observe_identity_until(&watcher.registration, state, deadline);
        let request = crate::rocks_cli::owner::OwnerClient::connect(&root);
        tokio::pin!(probe, request);
        // Queue both connections, then retire the listener before Tokio checks
        // the socket error and peer credentials on this single-thread runtime.
        assert!(futures_util::poll!(probe.as_mut()).is_pending());
        assert!(futures_util::poll!(request.as_mut()).is_pending());
        drop(retiring);
        fs::remove_file(&path)?;
        let (identity, client) = probe.await?;
        assert_eq!(identity.manager_pid, state.pid);
        assert_eq!(identity.socket_pid, None);
        assert!(client.is_none());
        assert_eq!(
            request.await.err().as_deref(),
            Some("native project owner transport is unavailable")
        );

        let _replacement = tokio::net::UnixListener::bind(path)?;
        let (identity, client) =
            observe_identity_until(&watcher.registration, state, deadline).await?;
        assert_eq!(identity.socket_pid, state.pid);
        assert!(client.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn watcher_registration_preserves_parked_launchd_and_systemd_units() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path().canonicalize()?;
        for backend in [Backend::Launchd, Backend::Systemd] {
            let mut registration = Registration::at(
                root.clone(),
                "/opt/example/codevetra".into(),
                backend,
                &root,
            )?;
            registration.install()?;
            let status = report(&registration, Some(State::default())).await;
            let watcher = &status["watcherService"];
            assert_eq!(watcher["registration"], "installed");
            assert_eq!(watcher["running"], false);
            assert!(watcher["pid"].is_null());
            assert_eq!(watcher["idleExitSeconds"], 1800);
            assert_eq!(watcher["executableCurrent"], true);
            let mut live = registration.report();
            live.observe(
                Some(crate::auto_sync::WatcherActivity::Headless("10m".parse()?)),
                std::num::NonZeroU32::new(42),
            );
            assert_eq!(live.registration, "installed");
            assert_eq!(live.running, Some(true));
            assert_eq!(live.idle_exit_seconds, Some(600));
            assert_eq!(live.executable_current, Some(true));
        }
        Ok(())
    }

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
    if test -f "$0.fail-final-fence" && test "$(grep -c '^show ' "$0.calls")" -ge 3; then
      test ! -f "$(dirname "$0")/${3%.service}.resume" || exit 1
    fi
    if test -f "$0.slow-inspect" && grep -q '^start ' "$0.calls"; then
      echo "$$" > "$0.probe-pid"
      exec sleep 12
    fi
    printf 'LoadState=loaded\nActiveState=%s\nFragmentPath=%s/%s\nMainPID=%s\n' "$(cat "$0.state")" "$(dirname "$0")" "$3" "$(cat "$0.pid")"
    ;;
  daemon-reload) test "$#" = 1 && test ! -e "$0.fail-reload" ;;
  start|stop)
    test "$#" = 2
    test "$2" = "$(cat "$0.unit")"
    if test "$1" = start && test -f "$0.fail-start"; then exit 1; fi
    if test "$1" = start && test -f "$0.next-pid"; then cp "$0.next-pid" "$0.pid"; fi
    if test "$1" = start; then echo active; else echo inactive; fi > "$0.state"
    ;;
  *) exit 1 ;;
esac
"#,
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        fs::write(dir.join("systemctl.pid"), "42")?;
        Ok(Manager::fixture(Backend::Systemd, program))
    }

    pub(crate) struct FixtureWatcher {
        manager: Manager,
        registration: Registration,
        pub(crate) replacement_timeout: Duration,
    }

    impl FixtureWatcher {
        pub(crate) fn mark_resume(&mut self) -> TestResult {
            Ok(self.registration.mark_resume()?)
        }

        pub(crate) fn reopen(root: &Path) -> TestResult<Self> {
            Ok(Self {
                replacement_timeout: REPLACEMENT_STARTUP_TIMEOUT,
                manager: Manager::fixture(Backend::Systemd, root.join("systemctl")),
                registration: Registration::at(
                    root.to_owned(),
                    "/opt/example/current/bin/codevetra".into(),
                    Backend::Systemd,
                    root,
                )?,
            })
        }

        pub(crate) fn running(root: &Path, dir: &Path, pid: u32) -> TestResult<Self> {
            let manager = create_systemctl_fixture(dir)?;
            let registration =
                |exe: &str| Registration::at(root.to_owned(), exe.into(), Backend::Systemd, dir);
            let mut old = registration("/opt/example/older/bin/codevetra")?;
            old.install()?;
            fs::write(
                dir.join("systemctl.unit"),
                old.path
                    .file_name()
                    .ok_or("missing unit")?
                    .as_encoded_bytes(),
            )?;
            fs::write(dir.join("systemctl.state"), "active")?;
            fs::write(dir.join("systemctl.pid"), pid.to_string())?;
            Ok(Self {
                manager,
                registration: registration("/opt/example/current/bin/codevetra")?,
                replacement_timeout: REPLACEMENT_STARTUP_TIMEOUT,
            })
        }

        pub(crate) async fn repin(
            self,
            executable: &Path,
            installed: &str,
        ) -> Result<WatcherRepin, String> {
            repin_registered(
                self.registration,
                &self.manager,
                executable,
                installed,
                self.replacement_timeout,
            )
            .await
        }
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
            configure(running, manager, state, Intent::Upgrade)
                .await
                .is_err()
        );
        fs::remove_file(dir.join("systemctl.fail-start"))?;
        let retry = project_registration(dir, executable)?;
        assert!(retry.resume_pending);
        let state = manager.inspect(&retry).await?;
        let running = configure(retry, manager, state, Intent::Upgrade).await?;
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
        let parked = configure(parked, manager, state, Intent::Upgrade).await?;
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

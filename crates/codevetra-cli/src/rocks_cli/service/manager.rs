use std::{
    ffi::OsString,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::time::Instant;
use tokio::{io::AsyncReadExt as _, process::Command};

use super::registration::{Backend, Registration};

const MAX_OUTPUT: u64 = 64 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(305);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Inspect,
    Stop,
    Reload,
    Load,
    Start,
}

pub(super) struct Manager {
    backend: Backend,
    program: PathBuf,
    domain: String,
}

#[derive(Clone, Copy, Default)]
pub(super) struct State {
    pub(super) loaded: bool,
    pub(super) running: bool,
    pub(super) pid: Option<NonZeroU32>,
}

impl Manager {
    #[cfg(test)]
    pub(super) fn fixture(backend: Backend, program: PathBuf) -> Self {
        Self {
            program,
            ..Self::new(backend)
        }
    }
    pub(super) fn new(backend: Backend) -> Self {
        Self {
            backend,
            domain: format!("gui/{}", rustix::process::geteuid().as_raw()),
            program: PathBuf::from(match backend {
                Backend::Launchd => "/bin/launchctl",
                Backend::Systemd => "/usr/bin/systemctl",
            }),
        }
    }

    fn arguments(&self, op: Operation, registration: &Registration) -> Vec<OsString> {
        let target = format!("{}/{}", self.domain, registration.label);
        let unit = format!("{}.service", registration.label);
        let params: Vec<&std::ffi::OsStr> = match (self.backend, op) {
            (Backend::Systemd, Operation::Inspect) => vec![
                "--user".as_ref(),
                "show".as_ref(),
                "--property=LoadState,ActiveState,FragmentPath,MainPID".as_ref(),
                unit.as_ref(),
            ],
            (Backend::Systemd, Operation::Stop) => {
                vec!["--user".as_ref(), "stop".as_ref(), unit.as_ref()]
            }
            (Backend::Systemd, Operation::Reload) => {
                vec!["--user".as_ref(), "daemon-reload".as_ref()]
            }
            (Backend::Systemd, Operation::Start) => {
                vec!["--user".as_ref(), "start".as_ref(), unit.as_ref()]
            }
            (Backend::Launchd, Operation::Inspect) => vec!["print".as_ref(), target.as_ref()],
            (Backend::Launchd, Operation::Stop) => vec!["bootout".as_ref(), target.as_ref()],
            (Backend::Launchd, Operation::Load) => vec![
                "bootstrap".as_ref(),
                self.domain.as_ref(),
                registration.path.as_os_str(),
            ],
            (Backend::Launchd, Operation::Start) => vec!["kickstart".as_ref(), target.as_ref()],
            (Backend::Launchd, Operation::Reload) | (Backend::Systemd, Operation::Load) => {
                Vec::new()
            }
        };
        params.into_iter().map(OsString::from).collect()
    }

    pub(super) async fn inspect(&self, r: &Registration) -> Result<State, String> {
        self.inspect_until(r, Instant::now() + COMMAND_TIMEOUT)
            .await?
            .ok_or_else(|| "service manager exceeded its deadline".to_owned())
    }

    /// None means the observation expired and any spawned manager command was reaped.
    pub(super) async fn inspect_until(
        &self,
        r: &Registration,
        deadline: Instant,
    ) -> Result<Option<State>, String> {
        let Some((status, bytes)) = execute(
            &self.program,
            &self.arguments(Operation::Inspect, r),
            deadline.min(Instant::now() + COMMAND_TIMEOUT),
        )
        .await?
        else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid())?;
        match self.backend {
            Backend::Systemd => systemd_state(status.code(), text, &r.path),
            Backend::Launchd if !status.success() => {
                // launchctl's service-not-found and ESRCH exit codes.
                if matches!(status.code(), Some(113 | 3)) {
                    Ok(State::default())
                } else {
                    Err(invalid())
                }
            }
            Backend::Launchd => launchd_state(text, &r.path),
        }
        .map(Some)
    }

    pub(super) async fn apply(&self, op: Operation, r: &Registration) -> Result<(), String> {
        let args = self.arguments(op, r);
        if args.is_empty() {
            return Ok(());
        }
        let timeout = if op == Operation::Stop {
            STOP_TIMEOUT
        } else {
            COMMAND_TIMEOUT
        };
        let (status, _) = execute(&self.program, &args, Instant::now() + timeout)
            .await?
            .ok_or_else(|| "service manager exceeded its deadline".to_owned())?;
        if status.success() {
            Ok(())
        } else {
            Err("service manager rejected the watcher operation".to_owned())
        }
    }
}

fn invalid() -> String {
    "watcher manager state is unavailable or belongs to another registration".to_owned()
}

fn systemd_state(code: Option<i32>, text: &str, path: &Path) -> Result<State, String> {
    let property = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
    if property("LoadState=") == Some("not-found") && matches!(code, Some(0 | 4)) {
        return Ok(State::default());
    }
    if code != Some(0)
        || property("LoadState=") != Some("loaded")
        || property("FragmentPath=").map(Path::new) != Some(path)
    {
        return Err(invalid());
    }
    let running = match property("ActiveState=") {
        Some("active" | "activating" | "reloading" | "refreshing") => true,
        Some("inactive" | "failed") => false,
        _ => return Err(invalid()),
    };
    Ok(State {
        loaded: true,
        running,
        pid: property("MainPID=").and_then(|pid| pid.parse().ok()),
    })
}

fn launchd_state(text: &str, path: &Path) -> Result<State, String> {
    let field = |key: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix('\t')?.strip_prefix(key))
    };
    if field("path = ").map(Path::new) != Some(path) {
        return Err(invalid());
    }
    let state = field("state = ").ok_or_else(invalid)?;
    Ok(State {
        loaded: true,
        running: !matches!(state, "not running" | "waiting" | "exited"),
        pid: field("pid = ").and_then(|pid| pid.parse().ok()),
    })
}

async fn execute(
    program: &Path,
    args: &[OsString],
    deadline: Instant,
) -> Result<Option<(ExitStatus, Vec<u8>)>, String> {
    if Instant::now() >= deadline {
        return Ok(None);
    }
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "user service manager is unavailable")?;
    let result = tokio::time::timeout_at(deadline, async {
        let stdout = child.stdout.take().ok_or_else(invalid)?;
        let mut output = Vec::new();
        let size = stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| invalid())?;
        if u64::try_from(size).map_or(true, |n| n > MAX_OUTPUT) {
            return Err("service manager output exceeds its bound".to_owned());
        }
        Ok((child.wait().await.map_err(|_| invalid())?, output))
    })
    .await;
    if let Ok(Ok(output)) = result {
        return Ok(Some(output));
    }
    let _ = child.start_kill();
    child
        .wait()
        .await
        .map_err(|_| "service manager could not be reaped")?;
    result.map_or(Ok(None), |output| output.map(Some))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_reports_the_serving_pid_only_after_it_has_one() -> Result<(), String> {
        let path = Path::new("/srv/example.plist");
        let starting = "\tpath = /srv/example.plist\n\tstate = running\n";
        assert_eq!(launchd_state(starting, path)?.pid, None);
        assert_eq!(
            launchd_state(&format!("{starting}\tpid = 42\n"), path)?.pid,
            NonZeroU32::new(42)
        );
        Ok(())
    }

    #[test]
    fn systemctl_show_distinguishes_parked_missing_running_and_foreign_units() -> Result<(), String>
    {
        let path = Path::new("/srv/example.service");
        let report = "LoadState=loaded\nActiveState=inactive\nFragmentPath=/srv/example.service\n";
        let parked = systemd_state(Some(0), report, path)?;
        assert!(parked.loaded && !parked.running);
        assert!(systemd_state(Some(0), &report.replace("inactive", "active"), path)?.running);
        assert!(!systemd_state(Some(4), "LoadState=not-found\n", path)?.loaded);
        assert!(systemd_state(Some(1), "", path).is_err());
        assert!(systemd_state(Some(0), report, Path::new("/srv/foreign.service")).is_err());
        Ok(())
    }
}

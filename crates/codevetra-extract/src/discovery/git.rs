//! Bounded Git input with an owned child, an interruptible supervisor, and a
//! joined pipe reader. Quiet children must observe the same stop as noisy ones.

use super::SourceDiscoveryError;
use std::{
    io::{self, Read},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    time::Duration,
};

const POLL: Duration = Duration::from_millis(10);
type Result<T> = std::result::Result<T, SourceDiscoveryError>;

pub(super) fn git_output(
    root: &Path,
    arguments: &[&str],
    maximum: u64,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    let mut command = Command::new("git");
    command.arg("-C").arg(root).args(arguments);
    command_output(command, maximum, cancelled)
}

pub(super) fn proof_output(
    root: &Path,
    arguments: &[&str],
    maximum: u64,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    let mut command = Command::new("git");
    // An older Git that does not recognize these global options cannot certify
    // the tree. It exits before interpreting the object-reading subcommand.
    command
        .args([
            "--no-lazy-fetch",
            "--no-replace-objects",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
        ])
        .arg("-C")
        .arg(root)
        .args(arguments);
    command_output(command, maximum, cancelled)
}

fn read_output(mut stdout: impl Read, maximum: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = match stdout.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(size) => size,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(SourceDiscoveryError::Walk),
        };
        let next = bytes
            .len()
            .checked_add(read)
            .ok_or(SourceDiscoveryError::Limit)?;
        if u64::try_from(next).unwrap_or(u64::MAX) > maximum {
            return Err(SourceDiscoveryError::Limit);
        }
        bytes
            .try_reserve(read)
            .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
        bytes.extend_from_slice(&chunk[..read]);
    }
}

fn command_output(
    mut command: Command,
    maximum: u64,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Option<Vec<u8>>> {
    if cancelled() {
        return Err(SourceDiscoveryError::Cancelled);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let Ok(mut child) = command.spawn() else {
        return Ok(None);
    };
    let Some(stdout) = child.stdout.take() else {
        terminate(&mut child)?;
        return Ok(None);
    };
    std::thread::scope(|scope| {
        let (sender, receiver) = mpsc::sync_channel(1);
        let reader = std::thread::Builder::new()
            .name("codevetra-git-output".into())
            .spawn_scoped(scope, move || {
                let _ = sender.send(read_output(stdout, maximum));
            });
        let Ok(reader) = reader else {
            terminate(&mut child)?;
            return Err(SourceDiscoveryError::ResourceLimit);
        };
        let outcome = (|| {
            let bytes = loop {
                if cancelled() {
                    return Err(SourceDiscoveryError::Cancelled);
                }
                match receiver.recv_timeout(POLL) {
                    Ok(result) => break result?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Err(SourceDiscoveryError::Walk),
                }
            };
            wait_child(&mut child, cancelled).map(|status| status.success().then_some(bytes))
        })();
        if outcome.is_err() {
            terminate(&mut child)?;
        }
        reader.join().map_err(|_| SourceDiscoveryError::Walk)?;
        outcome
    })
}

fn wait_child(child: &mut Child, cancelled: &mut impl FnMut() -> bool) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait().map_err(|_| SourceDiscoveryError::Walk)? {
            return Ok(status);
        }
        if cancelled() {
            return Err(SourceDiscoveryError::Cancelled);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn terminate(child: &mut Child) -> Result<()> {
    #[cfg(unix)]
    {
        // The leader is unreaped here, so its process group cannot have been recycled.
        use rustix::process::{Pid, Signal, kill_process_group};
        let _ = kill_process_group(Pid::from_child(child), Signal::KILL);
    }
    #[cfg(windows)]
    if let Some(system) = std::env::var_os("SystemRoot") {
        let _ = Command::new(Path::new(&system).join("System32/taskkill.exe"))
            .args(["/F", "/T", "/PID"])
            .arg(child.id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    child.wait().map_err(|_| SourceDiscoveryError::Walk)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_quiet_git_process_and_its_pipe_holding_child_are_reaped_on_cancellation() {
        let start = Instant::now();
        let mut quiet = Command::new("sh");
        quiet.args(["-c", "sleep 30 & wait"]);
        let result = command_output(quiet, 128, &mut || {
            start.elapsed() >= Duration::from_millis(100)
        });
        assert_eq!(result, Err(SourceDiscoveryError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}

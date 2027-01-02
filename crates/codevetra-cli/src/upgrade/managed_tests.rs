//! Exercise upgrade ordering with a private service manager, authenticated
//! socket PIDs, and a replacement running the native server in a separate process.

use super::tests::{OTHER_GENERATION, fixture_codevetra, fixture_status};
use super::*;
use crate::rocks_cli::service::FixtureWatcher;
use clap::Parser as _;
use rustix::process::{Pid, WaitOptions, waitpid};
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixListener;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
const CHILD_ROOT: &str = "CODEVETRA_TEST_MANAGED_REPLACEMENT";
const TARGET: &str = env!("CARGO_PKG_VERSION");
const CI_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    executable: PathBuf,
}

impl Fixture {
    fn new(serving: &str, digest: &str) -> TestResult<Self> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let root = directory.path().canonicalize()?;
        fs::create_dir(root.join(".codevetra"))?;
        let mut old = fixture_status(true, "published-revision");
        old["version"] = serde_json::json!(serving);
        old["client"] = serde_json::json!({"version":TARGET, "generationDigestVersion":codevetra_domain::GenerationDigestVersion::CURRENT, "owner":{"pid":std::process::id()}});
        old["project"]["snapshot"]["current"]["digest_version"] = serde_json::json!(digest);
        fs::write(root.join("old-status.json"), serde_json::to_vec(&old)?)?;
        let executable = fixture_codevetra(
            &root,
            r#"#!/bin/sh
set -eu
case "$1" in
  doctor) exit 0 ;;
  index)
    echo index >> operations
    if grep -q '^start ' systemctl.calls 2>/dev/null; then
      echo '{"generation_id":"22222222-2222-4222-8222-222222222222","source_revision":"rebuilt","live_source":"matched"}'
      touch rebuilt
    else
      echo '{"generation_id":"11111111-1111-4111-8111-111111111111","source_revision":"published-revision","live_source":"matched"}'
    fi ;;
  status)
    if test -f slow-status && grep -q '^start ' systemctl.calls 2>/dev/null; then
      echo "$$" > systemctl.probe-pid
      exec sleep 12
    fi
    if test -f replacement-manager-pid; then mv replacement-manager-pid systemctl.pid; fi
    if test -f rebuilt; then cat new-status.json
    elif grep -q '^start ' systemctl.calls 2>/dev/null; then cat serving-status.json
    else cat old-status.json; fi ;;
  *) exit 1 ;;
esac
"#,
        )?;
        Ok(Self {
            _directory: directory,
            root,
            executable,
        })
    }

    fn root(&self) -> &Path {
        &self.root
    }
    fn socket(&self) -> PathBuf {
        self.root().join(".codevetra/owner.sock")
    }

    async fn upgrade(&self, watcher: FixtureWatcher) -> TestResult<ProjectReconciliation> {
        let (report, repin) = reconcile_project_and_watcher(
            Some(ProjectRegistrations::Local),
            self.root(),
            &self.executable,
            TARGET,
            &[],
            watcher.repin(&self.executable, TARGET),
        )
        .await;
        repin?;
        report.ok_or_else(|| "missing project reconciliation".into())
    }

    fn mutations(&self) -> TestResult<Vec<String>> {
        let calls = fs::read_to_string(self.root().join("systemctl.calls"))?;
        Ok(calls
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|operation| *operation != "show")
            .map(str::to_owned)
            .collect())
    }

    fn replacement_status(&self, pid: u32) -> TestResult {
        let mut status: serde_json::Value =
            serde_json::from_slice(&fs::read(self.root().join("old-status.json"))?)?;
        status["version"] = serde_json::json!(TARGET);
        status["client"]["owner"]["pid"] = serde_json::json!(pid);
        fs::write(
            self.root().join("serving-status.json"),
            serde_json::to_vec(&status)?,
        )?;
        status["project"]["snapshot"]["current"]["digest_version"] =
            status["client"]["generationDigestVersion"].clone();
        status["project"]["snapshot"]["current"]["generation_id"] =
            serde_json::json!(OTHER_GENERATION);
        status["project"]["snapshot"]["current"]["source_revision"] = serde_json::json!("rebuilt");
        status["project"]["live_source_revision"] = serde_json::json!("rebuilt");
        fs::write(
            self.root().join("new-status.json"),
            serde_json::to_vec(&status)?,
        )?;
        fs::write(self.root().join("systemctl.next-pid"), pid.to_string())?;
        Ok(())
    }
}

async fn wait_until(timeout: Duration, mut ready: impl FnMut() -> bool) -> TestResult {
    tokio::time::timeout(timeout, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

async fn check_managed_restart(delayed: bool) -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let old_socket = UnixListener::bind(fixture.socket())?;
    let mut watcher = FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
    if !delayed {
        // This case exercises a successful hand-off, including a real RocksDB open.
        watcher.replacement_timeout = CI_STARTUP_TIMEOUT;
    }
    let mut child = Command::new(env::current_exe()?)
        .args([
            "--exact",
            "upgrade::managed_tests::delayed_replacement_resumes_with_one_restart",
            "--nocapture",
        ])
        .env(CHILD_ROOT, fixture.root())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id().ok_or("missing replacement PID")?;
    assert_ne!(pid, std::process::id());
    fixture.replacement_status(pid)?;
    let mut input = child.stdin.take().ok_or("missing replacement stdin")?;
    let result: TestResult = async {
        let handoff = async {
            let stopped = fixture.root().join("systemctl.calls");
            wait_until(Duration::from_secs(15), || {
                fs::read_to_string(&stopped)
                    .is_ok_and(|calls| calls.lines().any(|line| line.starts_with("stop ")))
            })
            .await?;
            drop(old_socket);
            fs::remove_file(fixture.socket())?;
            if !delayed {
                input.write_all(b"S").await?;
            }
            Ok::<_, Box<dyn std::error::Error>>(())
        };
        let (mut report, ()) = tokio::try_join!(fixture.upgrade(watcher), handoff)?;
        if delayed {
            assert_eq!(report.state, "watcher_pending", "{report:?}");
            assert!(report.retryable && !fixture.root().join("operations").exists());
            input.write_all(b"S").await?;
            wait_until(CI_STARTUP_TIMEOUT, || fixture.socket().exists()).await?;
            report = fixture
                .upgrade(FixtureWatcher::reopen(fixture.root())?)
                .await?;
        }
        let client = OwnerClient::connect(fixture.root())
            .await?
            .ok_or("replacement socket unavailable")?;
        assert_eq!(
            client.peer().pid().map(std::num::NonZeroU32::get),
            Some(pid)
        );
        assert!(report.upgrade_completed() && report.fresh, "{report:?}");
        assert_eq!(report.generation_id.as_deref(), Some(OTHER_GENERATION));
        assert_eq!(
            fs::read_to_string(fixture.root().join("operations"))?,
            "index\n"
        );
        assert_eq!(fixture.mutations()?, ["stop", "daemon-reload", "start"]);
        Ok(())
    }
    .await;
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await??
            .success()
    );
    result
}

#[tokio::test]
async fn outdated_managed_watcher_restarts_before_one_reindex() -> TestResult {
    check_managed_restart(false).await
}

#[tokio::test]
async fn delayed_replacement_resumes_with_one_restart() -> TestResult {
    if let Some(root) = env::var_os(CHILD_ROOT) {
        if tokio::io::stdin().read_u8().await.is_ok() {
            let mut args = vec![
                "codevetra".into(),
                "serve".into(),
                "--mcp".into(),
                "--no-auto-sync".into(),
                "--project-path".into(),
            ];
            args.push(root);
            assert_eq!(
                crate::run(crate::Cli::try_parse_from(args)?).await?,
                std::process::ExitCode::SUCCESS
            );
        }
        return Ok(());
    }
    check_managed_restart(true).await
}

#[tokio::test]
async fn outdated_external_owner_is_preserved_when_a_watcher_is_registered() -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let _external = UnixListener::bind(fixture.socket())?;
    let watcher = FixtureWatcher::running(
        fixture.root(),
        fixture.root(),
        std::process::id().checked_add(1).ok_or("PID overflow")?,
    )?;
    let report = fixture.upgrade(watcher).await?;
    assert_eq!(report.index.state, OWNER_OUTDATED);
    assert!(report.retryable && !report.upgrade_completed());
    assert_eq!(fixture.mutations()?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn pending_watcher_preserves_external_graph_verification_and_clears_freshness() -> TestResult
{
    let contract = format!("{:?}", codevetra_domain::GenerationDigestVersion::CURRENT);
    for (fresh, live, state) in [
        (true, "published-revision", RECONCILED_FRESH),
        (false, "edited-revision", RECONCILED_SOURCE_CHANGED),
    ] {
        let fixture = Fixture::new(TARGET, &contract)?;
        let _external = UnixListener::bind(fixture.socket())?;
        let watcher = FixtureWatcher::running(
            fixture.root(),
            fixture.root(),
            std::process::id().checked_add(1).ok_or("PID overflow")?,
        )?;
        let file = fixture.root().join("old-status.json");
        let mut status: serde_json::Value = serde_json::from_slice(&fs::read(&file)?)?;
        status["project"]["fresh"] = serde_json::json!(fresh);
        status["project"]["live_source_revision"] = serde_json::json!(live);
        fs::write(file, serde_json::to_vec(&status)?)?;
        let graph = reconcile_project(&fixture.executable, fixture.root(), TARGET).await;
        assert_eq!(graph.state, state);
        assert!(graph.generation_id.is_some());

        let report = fixture.upgrade(watcher).await?;
        assert_eq!(report.state, WATCHER_PENDING);
        assert!(report.retryable);
        assert_eq!(report.index, graph.index);
        assert_eq!(report.generation_id, graph.generation_id);
        assert_eq!(report.verification.reason.as_deref(), Some(WATCHER_PENDING));
        assert!(!report.fresh, "{report:?}");
        let guidance = report
            .verification
            .message
            .strip_prefix(&graph.verification.message)
            .ok_or("watcher repair lost the graph verification message")?;
        assert!(
            guidance.starts_with(" Watcher registration repair is pending."),
            "{guidance}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn newer_managed_watcher_is_preserved() -> TestResult {
    for (version, contract) in [("99.0.0", "V37"), (TARGET, "V32000")] {
        let fixture = Fixture::new(version, contract)?;
        let _socket = UnixListener::bind(fixture.socket())?;
        let watcher = FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
        let report = fixture.upgrade(watcher).await?;
        assert_eq!(report.index.state, OWNER_MISMATCH, "{report:?}");
        assert_eq!(fixture.mutations()?, Vec::<String>::new());
        assert!(!fixture.root().join("operations").exists());
    }
    Ok(())
}

#[tokio::test]
async fn a_manager_pid_change_during_the_legacy_status_check_prevents_a_restart() -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let _socket = UnixListener::bind(fixture.socket())?;
    let pid = std::process::id();
    let watcher = FixtureWatcher::running(fixture.root(), fixture.root(), pid)?;
    fs::write(
        fixture.root().join("replacement-manager-pid"),
        pid.checked_add(1).ok_or("PID overflow")?.to_string(),
    )?;
    let report = fixture.upgrade(watcher).await?;
    assert!(report.retryable && !report.upgrade_completed());
    assert_eq!(fixture.mutations()?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn unsafe_owner_endpoint_blocks_a_managed_restart() -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let watcher = FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
    fs::write(fixture.socket(), "preserve")?;
    assert_eq!(
        watcher.repin(&fixture.executable, TARGET).await,
        Err("native project owner endpoint is unsafe".to_owned())
    );
    assert_eq!(fs::read_to_string(fixture.socket())?, "preserve");
    assert_eq!(fixture.mutations()?, Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn running_managed_watcher_without_a_socket_defers_database_and_index() -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let watcher = FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
    let report = fixture.upgrade(watcher).await?;
    assert_eq!(report.state, "watcher_pending");
    assert!(report.retryable && !report.upgrade_completed());
    assert_eq!(report.database.reason.as_deref(), Some("watcher_pending"));
    assert_eq!(report.index.reason.as_deref(), Some("watcher_pending"));
    assert_eq!(fixture.mutations()?, Vec::<String>::new());
    assert!(!fixture.root().join("operations").exists());
    Ok(())
}

async fn check_replacement_probe_timeout(slow: &str) -> TestResult {
    let fixture = Fixture::new("4.0.11", "V37")?;
    let _old = UnixListener::bind(fixture.socket())?;
    let watcher = FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
    fs::write(fixture.root().join(slow), "")?;
    let started = std::time::Instant::now();
    let report = fixture.upgrade(watcher).await?;
    assert_eq!(report.state, WATCHER_PENDING);
    assert!(
        report.retryable && started.elapsed() < Duration::from_secs(10),
        "elapsed {:?}",
        started.elapsed()
    );
    let raw_pid: u32 = fs::read_to_string(fixture.root().join("systemctl.probe-pid"))?
        .trim()
        .parse()?;
    let pid = Pid::from_raw(i32::try_from(raw_pid)?).ok_or("fixture wrote PID zero")?;
    // The fixture execs the sleeper in the direct child. NOHANG distinguishes
    // a running or waitable child from one the timeout handler already reaped.
    let child = waitpid(Some(pid), WaitOptions::NOHANG);
    assert!(
        matches!(child, Err(rustix::io::Errno::CHILD)),
        "timed-out probe {pid:?} was still a child: {child:?}"
    );
    assert!(!fixture.root().join("operations").exists());
    Ok(())
}

#[tokio::test]
async fn a_slow_manager_is_reaped_at_the_replacement_deadline() -> TestResult {
    check_replacement_probe_timeout("systemctl.slow-inspect").await
}

#[tokio::test]
async fn a_slow_legacy_status_is_reaped_at_the_replacement_deadline() -> TestResult {
    check_replacement_probe_timeout("slow-status").await
}

#[tokio::test]
async fn a_failed_final_pid_check_preserves_only_a_preexisting_resume_marker() -> TestResult {
    for already_pending in [false, true] {
        let fixture = Fixture::new("4.0.11", "V37")?;
        let old = UnixListener::bind(fixture.socket())?;
        let mut watcher =
            FixtureWatcher::running(fixture.root(), fixture.root(), std::process::id())?;
        if already_pending {
            watcher.mark_resume()?;
        }
        let unit = fs::read_to_string(fixture.root().join("systemctl.unit"))?;
        let marker = fixture.root().join(unit).with_extension("resume");
        let fault = fixture.root().join("systemctl.fail-final-fence");
        fs::write(&fault, "")?;
        assert!(watcher.repin(&fixture.executable, TARGET).await.is_err());
        assert_eq!(marker.exists(), already_pending);
        assert_eq!(fixture.mutations()?, Vec::<String>::new());
        if !already_pending {
            drop(old);
            fs::remove_file(fixture.socket())?;
            fs::remove_file(fault)?;
            fs::write(fixture.root().join("systemctl.state"), "inactive")?;
            let watcher = FixtureWatcher::reopen(fixture.root())?;
            assert_eq!(
                watcher.repin(&fixture.executable, TARGET).await?,
                WatcherRepin::Ready(None)
            );
            assert!(!fixture.mutations()?.iter().any(|op| op == "start"));
        }
    }
    Ok(())
}

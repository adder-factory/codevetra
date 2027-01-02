//! Isolate the watcher's resident set from the index seed, clients and test runner.
use super::{command, read_only::McpProcess};
use serde_json::{Value, json};
use std::{error::Error, fmt::Write as _, fs, path::Path, time::Duration};
use tokio::{process::Command, time::timeout};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;
const FILES: usize = 128;
const FILE_BYTES: usize = 512 * 1024;
const WATCHDOG: Duration = Duration::from_secs(180);
const LOG: &str = ".codevetra/logs/watch.log";

fn declarations(index: usize, revision: usize) -> Result<String> {
    let mut source = String::new();
    for item in 0..32 {
        writeln!(
            source,
            "pub fn engine_{index}_{item}_{revision}(n: u32) -> u32 {{ n.wrapping_add({item}) }}"
        )?;
    }
    Ok(source)
}

fn source(index: usize, revision: usize) -> Result<String> {
    let mut source = declarations(index, revision)?;
    source.reserve(FILE_BYTES - source.len());
    source.push_str("/*");
    let padding = "example source data ".repeat(25) + "\n";
    while source.len() + padding.len() + 3 < FILE_BYTES {
        source.push_str(&padding);
    }
    source.push_str(&" ".repeat(FILE_BYTES - source.len() - 3));
    source.push_str("*/\n");
    Ok(source)
}

async fn seed(root: &Path, generate: fn(usize, usize) -> Result<String>) -> Result {
    for index in 0..FILES {
        fs::write(root.join(format!("engine_{index}.rs")), generate(index, 0)?)?;
    }
    let output = timeout(
        WATCHDOG,
        command(root, &["index", "--format", "json"]).output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "seed failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn managed_watch(root: &Path) -> Result<tokio::process::Child> {
    managed_watch_in(root, root).await
}

async fn managed_watch_in(root: &Path, home: &Path) -> Result<tokio::process::Child> {
    let mut owner = command(root, &["watch", "--managed-log"])
        .env("HOME", home)
        .env_remove("CODEVETRA_OWNER_HEAVY_READS")
        .env_remove("CODEVETRA_HOST_INDEX_SLOTS")
        .spawn()?;
    timeout(Duration::from_secs(20), async {
        loop {
            if owner.try_wait()?.is_some() {
                return Err("managed watcher exited before readiness".into());
            }
            if fs::read_to_string(root.join(LOG))
                .is_ok_and(|log| log.contains(r#""event":"ready""#))
            {
                return Ok(owner);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn client(root: &Path) -> Result<McpProcess> {
    McpProcess::open(root, &["serve", "--mcp", "--profile", "full"]).await
}

async fn scan(client: &mut McpProcess) -> Result<Value> {
    let reply = client
        .call(
            "codevetra_find",
            json!({
                "by":"content", "query":r"engine_[0-9]+_0_0", "allowStale":true, "limit":5
            }),
        )
        .await?;
    if reply["result"]["isError"] == true {
        let error = &reply["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "owner_busy", "{reply}");
        assert_eq!(error["retryable"], true);
        assert_eq!(reply["result"]["_meta"]["code"], "unavailable");
        return Ok(Value::Null);
    }
    Ok(reply["result"]["structuredContent"]["evidence"]["report"].clone())
}

async fn scan_all(clients: &mut [McpProcess]) -> Result<usize> {
    let mut completed = 0;
    for result in futures_util::future::join_all(clients.iter_mut().map(scan)).await {
        let report = result?;
        if !report.is_null() {
            assert_eq!(report["bytesConsidered"], FILES * FILE_BYTES, "{report}");
            assert_eq!(report["filesScanned"], FILES);
            assert_eq!(report["totalMatchesInScannedFiles"], FILES);
            completed += 1;
        }
    }
    Ok(completed)
}

async fn wait_publication(client: &mut McpProcess) -> Result {
    timeout(WATCHDOG, async {
        loop {
            let reply = client.call("codevetra_status", json!({})).await?;
            let status = &reply["result"]["structuredContent"];
            assert_eq!(status["autoSync"]["errors"], 0, "{reply}");
            if status["autoSync"]["publications"]
                .as_u64()
                .is_some_and(|count| count > 0)
            {
                assert_eq!(status["project"]["fresh"], true);
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?
}

async fn rss_kib(pid: u32) -> Result<u64> {
    let output = timeout(
        Duration::from_secs(2),
        Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    assert!(output.status.success());
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

async fn measure<T>(pid: u32, phase: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let start = rss_kib(pid).await?;
    let mut peak = start;
    let mut samples = 1;
    tokio::pin!(work);
    let result = loop {
        tokio::select! {
            result = &mut work => break result?,
            _ = interval.tick() => {
                peak = peak.max(rss_kib(pid).await?);
                samples += 1;
            }
        }
    };
    peak = peak.max(rss_kib(pid).await?);
    println!("OWNER_RSS phase={phase} startKiB={start} peakKiB={peak} samples={samples}");
    Ok(result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "manual owner RSS measurement over a generated 64 MiB corpus"]
async fn concurrent_content_scans_and_auto_sync_peak_rss() -> Result {
    let count = std::env::var("CODEVETRA_RSS_CLIENTS")
        .ok()
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(5);
    assert!((1..=5).contains(&count));
    let project = tempfile::tempdir()?;
    let root = project.path();
    seed(root, source).await?;
    let mut owner = managed_watch(root).await?;
    let pid = owner.id().ok_or("watcher exited")?;
    let mut clients = Vec::with_capacity(count);
    for _ in 0..count {
        clients.push(client(root).await?);
    }
    let single = measure(pid, "single", scan_all(&mut clients[..1])).await?;
    assert_eq!(single, 1);
    let completed = measure(pid, "concurrent", scan_all(&mut clients)).await?;
    println!(
        "OWNER_SCANS requested={count} completed={completed} bytesPerScan={}",
        FILES * FILE_BYTES
    );
    assert_eq!(completed, count);
    measure(pid, "auto_sync", async {
        fs::write(root.join("engine_0.rs"), source(0, 1)?)?;
        wait_publication(&mut clients[0]).await
    })
    .await?;
    for client in clients {
        client.close().await?;
    }
    timeout(Duration::from_secs(10), owner.kill()).await??;
    for line in fs::read_to_string(root.join(LOG))?.lines() {
        if line.contains("peakRssKiB") {
            println!("{line}");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_owner_logs_bounded_read_and_publication_peaks_without_source() -> Result {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let mut owner = managed_watch(root).await?;
    let mut proxy = client(root).await?;
    fs::write(root.join("lib.rs"), "pub fn engine_0_0_0() {}\n")?;
    wait_publication(&mut proxy).await?;
    let report = scan(&mut proxy).await?;
    assert_eq!(report["filesScanned"], 1);
    proxy.close().await?;
    timeout(Duration::from_secs(10), owner.kill()).await??;
    let log = fs::read_to_string(root.join(LOG))?;
    assert!(!log.contains("engine_") && !log.contains(root.to_str().ok_or("root")?));
    let entries: Vec<Value> = log
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    for (event, stage) in [("owner_read", "scan"), ("auto_sync", "preparation")] {
        let start = entries
            .iter()
            .find(|entry| entry["event"] == event)
            .ok_or("missing start")?;
        assert_eq!(start["stage"], stage, "{start}");
        assert!(start["peakRssKiB"].is_null() && start["operationId"].is_u64());
        let peak = entries
            .iter()
            .find(|entry| entry["event"] == event && entry["peakRssKiB"].is_u64())
            .ok_or_else(|| format!("missing {event} in {log}"))?;
        assert!(
            peak["peakRssKiB"].as_u64().is_some_and(|rss| rss > 0),
            "{peak}"
        );
        assert_eq!(peak["operationId"], start["operationId"]);
        if event == "auto_sync" {
            for stage in ["parse", "resolve", "reduce", "publish", "finished"] {
                assert!(
                    entries
                        .iter()
                        .any(|entry| entry["event"] == event && entry["stage"] == stage),
                    "missing {stage} in {log}"
                );
            }
            assert!(
                peak["stagePeakRssKiB"]
                    .as_object()
                    .is_some_and(|stages| !stages.is_empty()),
                "{peak}"
            );
        } else {
            assert_eq!(peak["code"], "find_content");
        }
    }
    Ok(())
}

async fn mixed_lookup(client: &mut McpProcess, by: &str) -> Result {
    let reply = client
        .call(
            "codevetra_find",
            json!({"by":by,"query":"engine_0_0_0","allowStale":true}),
        )
        .await?;
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    let result = &reply["result"]["structuredContent"];
    assert!(
        result["evidence"].to_string().contains("engine_0_0_0"),
        "{reply}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "manual RSS measurement of one native owner serving twelve generated projects"]
async fn concurrent_project_lookups_peak_rss() -> Result {
    const PROJECTS: usize = 12;
    let mut projects = Vec::with_capacity(PROJECTS);
    for _ in 0..PROJECTS {
        let project = tempfile::tempdir()?;
        seed(project.path(), declarations).await?;
        projects.push(project);
    }
    // Only the primary stdio host can route to another project. Each proxy
    // then attaches to that project's already-held listener in the same PID.
    let mut host = McpProcess::open(
        projects[0].path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    let pid = host.child.id().ok_or("owner exited")?;
    let mut clients = Vec::with_capacity(PROJECTS);
    measure(pid, "open_projects", async {
        for project in &projects {
            let status = host
                .call("codevetra_status", json!({"projectPath":project.path()}))
                .await?;
            assert_eq!(
                status["result"]["structuredContent"]["project"]["fresh"], true,
                "{status}"
            );
            clients.push(client(project.path()).await?);
        }
        Ok(())
    })
    .await?;
    let start = std::time::Instant::now();
    measure(pid, "project_reads", async {
        for by in ["name", "bm25", "name", "bm25"] {
            // Stay inside the owner's eight shared IPC connection permits.
            for group in clients.chunks_mut(4) {
                let reads = group.iter_mut().map(|proxy| mixed_lookup(proxy, by));
                for read in futures_util::future::join_all(reads).await {
                    read?;
                }
            }
        }
        Ok(())
    })
    .await?;
    println!(
        "OWNER_PROJECTS projects={PROJECTS} filesPerProject={FILES} readsPerProject=4 concurrent=4 elapsedMs={}",
        start.elapsed().as_millis()
    );
    for proxy in clients {
        proxy.close().await?;
    }
    host.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn five_clients_can_mix_lookups_and_scans_on_default_settings() -> Result {
    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::write(root.join("lib.rs"), source(0, 0)?)?;
    super::cli(root, &["index", "--format", "json"]).await?;
    let mut owner = managed_watch(root).await?;
    let mut clients = [
        client(root).await?,
        client(root).await?,
        client(root).await?,
        client(root).await?,
        client(root).await?,
    ];
    let [first, exact, second, ranked, third] = &mut clients;
    let (one, two, three, four, five) = tokio::join!(
        scan(first),
        mixed_lookup(exact, "name"),
        scan(second),
        mixed_lookup(ranked, "bm25"),
        scan(third)
    );
    two?;
    four?;
    for value in [one?, three?, five?] {
        assert_eq!(value["filesScanned"], 1, "{value}");
        assert_eq!(value["totalMatchesInScannedFiles"], 1);
    }
    for client in clients {
        client.close().await?;
    }
    timeout(Duration::from_secs(10), owner.kill()).await??;
    Ok(())
}

async fn signal(child: &tokio::process::Child, signal: &str) -> Result {
    let pid = child.id().ok_or("owner exited")?;
    let status = timeout(
        Duration::from_secs(5),
        Command::new("/bin/kill")
            .args([signal, &pid.to_string()])
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    assert!(status.success());
    Ok(())
}

async fn wait_for_holder(home: &Path, client: &mut McpProcess) -> Result {
    let slot = home.join(".codevetra/index-slots/0.lock");
    timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(file) = fs::File::open(&slot)
                && matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
            {
                return Ok(());
            }
            let poll = client
                .call("codevetra_admin", json!({"action":"status","jobId":1}))
                .await?;
            assert_eq!(
                poll["result"]["structuredContent"]["status"], "running",
                "explicit job finished without taking the host slot: {poll}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await?
}

async fn wait_for_stage(root: &Path, event: &str, stage: &str) -> Result {
    timeout(Duration::from_secs(20), async {
        loop {
            let log = fs::read_to_string(root.join(LOG))?;
            if log
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|entry| entry["event"] == event && entry["stage"] == stage)
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

async fn assert_serialized_publications(crash: bool) -> Result {
    let home = tempfile::tempdir()?;
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    for index in 0..8 {
        fs::write(a.path().join(format!("file_{index}.rs")), source(index, 0)?)?;
    }
    fs::write(b.path().join("lib.rs"), "pub fn engine_0_0_0() {}\n")?;
    for root in [a.path(), b.path()] {
        super::cli(root, &["index", "--format", "json"]).await?;
    }
    let mut first = managed_watch_in(a.path(), home.path()).await?;
    let mut second = managed_watch_in(b.path(), home.path()).await?;
    let mut writer = client(a.path()).await?;
    let mut reader = client(b.path()).await?;
    let start = writer
        .call(
            "codevetra_admin",
            json!({"action":"index","force":true,"baseOnly":true}),
        )
        .await?;
    assert_eq!(start["result"]["structuredContent"]["jobId"], 1, "{start}");
    wait_for_holder(home.path(), &mut writer).await?;
    wait_for_stage(a.path(), "explicit_index", "preparation").await?;
    signal(&first, "-STOP").await?;
    fs::write(b.path().join("lib.rs"), "pub fn replacement() {}\n")?;
    wait_for_stage(b.path(), "auto_sync", "waiting").await?;
    mixed_lookup(&mut reader, "name").await?;
    let status = reader.call("codevetra_status", json!({})).await?;
    let sync = &status["result"]["structuredContent"]["autoSync"];
    assert_eq!(sync["errors"], 0, "{status}");
    assert_eq!(sync["publications"], 0, "{status}");
    assert_eq!(sync["failedRevisionAttempts"], 0, "{status}");
    assert_eq!(sync["hostIndexSlots"], 1);
    assert_eq!(sync["heavyReadLimit"], 1);
    if crash {
        timeout(Duration::from_secs(10), first.kill()).await??;
        let log = fs::read_to_string(a.path().join(LOG))?;
        assert!(
            log.contains("explicit_index") && !log.contains(r#""stage":"finished""#),
            "{log}"
        );
    } else {
        signal(&first, "-CONT").await?;
        wait_for_stage(a.path(), "explicit_index", "publish").await?;
    }
    wait_publication(&mut reader).await?;
    wait_for_stage(b.path(), "auto_sync", "publish").await?;
    writer.close().await?;
    reader.close().await?;
    if !crash {
        timeout(Duration::from_secs(10), first.kill()).await??;
    }
    timeout(Duration::from_secs(10), second.kill()).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_owners_serialize_explicit_and_automatic_publications() -> Result {
    assert_serialized_publications(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crashed_index_holder_releases_the_host_slot() -> Result {
    assert_serialized_publications(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminating_a_watcher_cancels_queued_publication_without_a_failure() -> Result {
    use std::os::unix::fs::OpenOptionsExt as _;
    let home = tempfile::tempdir()?;
    let slots = home.path().join(".codevetra/index-slots");
    fs::create_dir_all(&slots)?;
    let holder = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(slots.join("0.lock"))?;
    holder.try_lock()?;
    let project = tempfile::tempdir()?;
    let root = project.path();
    let mut owner = managed_watch_in(root, home.path()).await?;
    fs::write(root.join("example.rs"), "pub fn example() {}\n")?;
    wait_for_stage(root, "auto_sync", "waiting").await?;
    signal(&owner, "-TERM").await?;
    let status = timeout(Duration::from_secs(5), owner.wait()).await??;
    assert!(status.success());
    let log = fs::read_to_string(root.join(LOG))?;
    assert!(
        !log.contains("index_failure") && !log.contains("preparation"),
        "{log}"
    );
    drop(holder);
    Ok(())
}

async fn owner_memory_setting(setting: &str) -> Result<(Value, String)> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;

    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::write(root.join("example.rs"), "pub fn example() {}\n")?;
    super::cli(root, &["index", "--format", "json"]).await?;
    let mut child = command(root, &["serve", "--mcp", "--profile", "full"])
        .env("CODEVETRA_ROCKSDB_MEMORY_MIB", setting)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().ok_or("missing owner stderr")?;
    let mut owner = McpProcess::from_child(child)?;
    let first = owner.call("codevetra_status", json!({})).await?;
    let second = super::cli(root, &["status", "--json"]).await?;
    owner.close().await?;
    let mut log = String::new();
    timeout(
        Duration::from_secs(5),
        stderr.take(8192).read_to_string(&mut log),
    )
    .await??;
    let sync = &first["result"]["structuredContent"]["autoSync"];
    assert_eq!(sync["active"], true, "{first}");
    assert_eq!(
        sync["rocksdbMemoryMiB"],
        second["autoSync"]["rocksdbMemoryMiB"]
    );
    Ok((sync["rocksdbMemoryMiB"].clone(), log))
}

#[tokio::test]
async fn invalid_rocksdb_budget_warns_once_and_reports_the_fallback() -> Result {
    for setting in ["64MB", "8192"] {
        let (budget, log) = owner_memory_setting(setting).await?;
        assert_eq!(
            log.matches("CODEVETRA_ROCKSDB_MEMORY_MIB").count(),
            1,
            "{log}"
        );
        assert!(log.contains("warning") && log.contains("64 MiB"), "{log}");
        assert!(!log.contains(setting));
        assert_eq!(budget, 64);
    }
    Ok(())
}

#[tokio::test]
async fn status_reports_the_owners_configured_rocksdb_budget() -> Result {
    let (budget, log) = owner_memory_setting("16").await?;
    assert_eq!(budget, 16);
    assert!(!log.contains("CODEVETRA_ROCKSDB_MEMORY_MIB"));
    Ok(())
}

#[tokio::test]
async fn standalone_status_reports_the_rocksdb_budget_without_auto_sync() -> Result {
    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::write(root.join("example.rs"), "pub fn example() {}\n")?;
    super::cli(root, &["index", "--format", "json"]).await?;
    for arguments in [&["status", "--json"][..], &["status"][..]] {
        let output = timeout(
            Duration::from_secs(30),
            command(root, arguments)
                .env("CODEVETRA_ROCKSDB_MEMORY_MIB", "8")
                .output(),
        )
        .await??;
        assert!(output.status.success());
        if arguments.contains(&"--json") {
            let status: Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(status["autoSync"]["active"], false);
            assert_eq!(status["autoSync"]["rocksdbMemoryMiB"], 8);
        } else {
            assert!(
                std::str::from_utf8(&output.stdout)?
                    .contains("RocksDB cache target per process is 8 MiB")
            );
        }
    }
    Ok(())
}

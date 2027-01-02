use super::read_only::McpProcess;
use super::*;
use serde_json::json;
use std::os::unix::process::ExitStatusExt as _;

#[tokio::test]
async fn service_help_includes_registration_and_mount_controls() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let help = command(root.path(), &["service", "install", "--help"])
        .output()
        .await?;
    assert!(help.status.success(), "install subcommand is missing");
    let help = String::from_utf8(help.stdout)?;
    assert!(help.contains("--requires-mounts-for") && help.contains("--idle-exit"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_reuses_secondary_project_lease_and_reopens_after_mcp_exit()
-> Result<(), Box<dyn Error>> {
    let primary = tempfile::tempdir()?;
    let secondary = tempfile::tempdir()?;
    let root = secondary.path();
    std::fs::write(root.join("lib.rs"), "pub fn secondary_only() {}\n")?;
    cli(root, &["index", "--format", "json"]).await?;
    let mut host = McpProcess::open(
        primary.path(),
        &["serve", "--mcp", "--profile", "full", "--no-auto-sync"],
    )
    .await?;
    let routed = host
        .call("codevetra_status", json!({"projectPath":root}))
        .await?;
    let project = &routed["result"]["structuredContent"]["project"];
    assert_eq!(project["fresh"], true, "{routed}");
    let status = cli(root, &["status", "--json"]).await?;
    assert_eq!(status["project"], *project);
    std::fs::write(root.join("lib.rs"), "pub fn changed_secondary() {}\n")?;
    assert_eq!(
        cli(root, &["index", "--format", "json"]).await?["published"],
        true
    );
    let updated = host
        .call("codevetra_status", json!({"projectPath":root}))
        .await?;
    assert_eq!(
        updated["result"]["structuredContent"]["project"]["fresh"],
        true
    );
    let default = host.call("codevetra_status", json!({})).await?;
    assert!(default["result"]["structuredContent"]["project"]["snapshot"]["current"].is_null());
    let latest_b = host
        .call(
            "codevetra_admin",
            json!({"action":"status","projectPath":root}),
        )
        .await?;
    let b_id = latest_b["result"]["structuredContent"]["jobId"]
        .as_u64()
        .ok_or("secondary job missing")?;
    let a_job = host
        .call("codevetra_admin", json!({"action":"embed"}))
        .await?;
    let a_id = a_job["result"]["structuredContent"]["jobId"]
        .as_u64()
        .ok_or("default job missing")?;
    let mut proxy = McpProcess::open(root, &["serve", "--mcp", "--profile", "full"]).await?;
    for action in ["status", "cancel"] {
        let from_a = host
            .call("codevetra_admin", json!({"action":action,"jobId":b_id}))
            .await?;
        let from_b = proxy
            .call("codevetra_admin", json!({"action":action,"jobId":a_id}))
            .await?;
        for reply in [from_a, from_b] {
            assert!(
                reply.to_string().contains("admin job was not found"),
                "{reply}"
            );
        }
    }
    proxy.close().await?;
    host.close().await?;
    assert_eq!(
        cli(root, &["status", "--json"]).await?["project"]["fresh"],
        true
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_forwards_the_complete_affected_tool_error() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(
        root.join("lib.rs"),
        "pub fn leaf() {}\npub fn root() { leaf(); }\n",
    )?;
    cli(root, &["index", "--format", "json"]).await?;
    let args = &["serve", "--mcp", "--profile", "full", "--no-auto-sync"];
    let mut owner = McpProcess::open(root, args).await?;
    let mut proxy = McpProcess::open(root, args).await?;
    let query = json!({"files": ["lib.rs"], "maxNodes": 1});
    let direct = owner.call("codevetra_affected", query.clone()).await?;
    let forwarded = proxy.call("codevetra_affected", query).await?;
    proxy.close().await?;
    owner.close().await?;
    assert_eq!(direct["result"]["isError"], true, "{direct}");
    assert_eq!(direct["result"]["_meta"]["code"], "not_ready");
    assert_eq!(
        direct["result"]["structuredContent"]["error"]["code"],
        "truncated_before_any_result"
    );
    assert_eq!(forwarded, direct);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_socket_accepts_its_own_root_and_confines_nested_calls()
-> Result<(), Box<dyn Error>> {
    let primary = tempfile::tempdir()?;
    let secondary = tempfile::tempdir()?;
    let subdirectory = secondary.path().join("src");
    std::fs::create_dir(&subdirectory)?;
    std::fs::create_dir(primary.path().join(".codevetra"))?;
    let primary_root = primary.path().canonicalize()?;
    let secondary_root = secondary.path().canonicalize()?;
    let mapping = json!({"pathMap":{
        (primary_root.to_str().ok_or("primary path")?):"/client/primary",
        (secondary_root.to_str().ok_or("secondary path")?):"/client/secondary"
    }});
    std::fs::write(
        primary.path().join(".codevetra/config.json"),
        serde_json::to_vec(&mapping)?,
    )?;
    cli(secondary.path(), &["index", "--format", "json"]).await?;
    let args = &["serve", "--mcp", "--profile", "full", "--no-auto-sync"];
    let mut host = McpProcess::open(primary.path(), args).await?;
    let routed = host
        .call("codevetra_status", json!({"projectPath":secondary.path()}))
        .await?;
    let expected = &routed["result"]["structuredContent"]["project"]["snapshot"]["project_id"];
    assert!(expected.is_string());
    let mut proxy = McpProcess::open(secondary.path(), args).await?;
    let mut primary_proxy = McpProcess::open(primary.path(), args).await?;
    let denied = primary_proxy
        .call("codevetra_status", json!({"projectPath":secondary.path()}))
        .await?;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(denied.to_string().contains("project socket"));
    primary_proxy.close().await?;
    for path in [secondary.path(), &subdirectory] {
        let own = proxy
            .call("codevetra_status", json!({"projectPath":path}))
            .await?;
        assert_eq!(
            &own["result"]["structuredContent"]["project"]["snapshot"]["project_id"],
            expected
        );
    }
    let other = json!({"projectPath":primary.path()});
    check_socket_filesystem_arguments(&mut proxy, &subdirectory, primary.path()).await?;
    let denied = proxy.call("codevetra_status", other.clone()).await?;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(denied.to_string().contains("project socket"));
    let saved = proxy
        .call(
            "codevetra_session",
            json!({
                "action":"macro_save","name":"routing-check",
                "steps":[{"tool":"codevetra_status","args":other}]
            }),
        )
        .await?;
    assert!(saved["result"]["structuredContent"].is_object(), "{saved}");
    let replay = proxy
        .call(
            "codevetra_session",
            json!({"action":"macro_run","name":"routing-check"}),
        )
        .await?;
    assert_eq!(
        replay["result"]["structuredContent"]["failedSteps"], 1,
        "{replay}"
    );
    assert!(replay.to_string().contains("project socket"));
    let new_root = subdirectory.join("new-project");
    let init = proxy
        .call("codevetra_admin", json!({"action":"init","path":new_root}))
        .await?;
    assert_eq!(init["result"]["isError"], true, "{init}");
    assert!(!new_root.exists());
    proxy.close().await?;
    host.close().await
}

async fn check_socket_filesystem_arguments(
    proxy: &mut McpProcess,
    subdirectory: &Path,
    foreign: &Path,
) -> Result<(), Box<dyn Error>> {
    std::fs::write(foreign.join("lib.rs"), "pub fn foreign() {}")?;
    for (tool, args) in [
        ("codevetra_host", json!({"mode":"discover","path":foreign})),
        (
            "codevetra_files",
            json!({"format":"read","file":foreign.join("lib.rs")}),
        ),
        (
            "codevetra_host",
            json!({"mode":"discover","path":"/client/primary"}),
        ),
        ("codevetra_files", json!({"format":"flat","dir":foreign})),
        (
            "codevetra_admin",
            json!({"action":"llm-plan","preset":"local-llama-cpp","dir":foreign}),
        ),
    ] {
        let reply = proxy.call(tool, args).await?;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
        assert!(reply.to_string().contains("project socket"), "{reply}");
    }
    for path in [
        subdirectory.to_str().ok_or("subdirectory path")?,
        "/client/secondary/src",
        "src",
    ] {
        let own = proxy
            .call("codevetra_host", json!({"mode":"discover","path":path}))
            .await?;
        assert_eq!(
            own["result"]["structuredContent"]["discovery"]["root"], "/client/secondary/src",
            "{own}"
        );
    }
    let link = subdirectory.join("outside");
    std::os::unix::fs::symlink(foreign, &link)?;
    let denied = proxy
        .call("codevetra_host", json!({"mode":"discover","path":link}))
        .await?;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(denied.to_string().contains("project socket"), "{denied}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_watcher_serves_until_idle_when_its_log_is_unavailable()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    cli(root, &["index", "--format", "json"]).await?;
    std::fs::write(root.join(".codevetra/logs"), "preserve this entry")?;
    let mut child = command(root, &["watch", "--idle-exit", "3s", "--managed-log"]).spawn()?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while !root.join(".codevetra/owner.sock").exists() {
            if child.try_wait()?.is_some() {
                return Err("watch exited before serving".into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, Box<dyn Error>>(())
    })
    .await??;
    let mut proxy = McpProcess::open(root, &["serve", "--mcp", "--profile", "full"]).await?;
    let mcp = proxy
        .call("codevetra_admin", json!({"action":"doctor"}))
        .await?;
    let status = cli(root, &["status", "--json"]).await?;
    let doctor = cli(root, &["doctor", "--format", "json"]).await?;
    for observation in [&mcp["result"]["structuredContent"], &status, &doctor] {
        assert_eq!(
            observation["watcherService"]["logPath"],
            ".codevetra/logs/watch.log"
        );
        assert_eq!(
            observation["watcherService"]["logUnavailableReason"],
            "log_write_failed"
        );
    }
    assert_eq!(status["autoSync"]["active"], true);
    proxy.close().await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(20), child.wait())
            .await??
            .success()
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".codevetra/logs"))?,
        "preserve this entry"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_watcher_logs_idle_exit_and_releases_the_owner() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn observed() {}\n")?;
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        command(root, &["watch", "--idle-exit", "3s", "--managed-log"]).output(),
    )
    .await??;
    assert!(
        result.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let log = std::fs::read_to_string(root.join(".codevetra/logs/watch.log"))?;
    assert!(log.contains("ready") && log.contains("idle_exit"), "{log}");
    let status = cli(root, &["status", "--json"]).await?;
    assert_eq!(status["project"]["fresh"], true);
    assert_eq!(
        status["watcherService"]["logPath"],
        ".codevetra/logs/watch.log"
    );
    let doctor = cli(root, &["doctor", "--format", "json"]).await?;
    assert_eq!(
        doctor["watcherService"]["logPath"],
        status["watcherService"]["logPath"]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_cli_status_reports_a_restricted_current_owner() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let host = McpProcess::open(
        root,
        &[
            "serve",
            "--mcp",
            "--no-auto-sync",
            "--disable-tool",
            "codevetra_status",
        ],
    )
    .await?;
    let status = tokio::time::timeout(
        Duration::from_secs(30),
        command(root, &["status", "--json"]).output(),
    )
    .await??;
    host.close().await?;
    assert!(!status.status.success());
    let message = std::str::from_utf8(&status.stderr)?;
    assert!(message.contains("serving host's tool profile"), "{message}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_names_the_syncing_owner_and_exits_successfully() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let (mut host, stdin) = owner(
        project.path(),
        &[
            "serve",
            "--mcp",
            "--no-startup-sync",
            "--disable-tool",
            "codevetra_status",
        ],
    )
    .await?;
    let pid = host.id().ok_or("missing owner pid")?;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        command(project.path(), &["watch"]).output(),
    )
    .await??;
    assert!(
        result.status.success(),
        "watch failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stderr = std::str::from_utf8(&result.stderr)?;
    assert_eq!(stderr.lines().count(), 1, "{stderr:?}");
    for detail in ["owner", "sync", env!("CARGO_PKG_VERSION"), &pid.to_string()] {
        assert!(stderr.contains(detail), "{stderr:?}");
    }
    assert_eq!(result.stdout.as_slice(), b"");
    assert!(host.try_wait()?.is_none());
    drop(stdin);
    assert!(
        tokio::time::timeout(Duration::from_secs(20), host.wait())
            .await??
            .success()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_status_scopes_an_owner_biomarker_hint_to_the_selected_project()
-> Result<(), Box<dyn Error>> {
    let cwd = tempfile::tempdir()?;
    let project = "engine's repo";
    let root = cwd.path().join(project);
    std::fs::create_dir(&root)?;
    std::fs::write(
        root.join("example.ts"),
        "export function answer() { return 42; }\n",
    )?;
    cli(&root, &["index", "--format", "json"]).await?;
    let mut host = McpProcess::open(&root, &["serve", "--mcp", "--no-auto-sync"]).await?;
    let mcp = host
        .call("codevetra_status", json!({"verbose":true}))
        .await?;
    let status = cli(
        cwd.path(),
        &["status", "-p", project, "--verbose", "--json"],
    )
    .await?;
    host.close().await?;

    let hint = "/featureReadiness/biomarkers/nextAction";
    assert_eq!(
        mcp["result"]["structuredContent"]
            .pointer(hint)
            .and_then(Value::as_str),
        Some("Run codevetra admin biomarkers-refresh --no-dry-run --confirm")
    );
    assert!(status["client"]["owner"].is_object());
    assert_eq!(
        status.pointer(hint).and_then(Value::as_str),
        Some(
            r"codevetra admin biomarkers-refresh --project-path 'engine'\''s repo' --no-dry-run --confirm"
        )
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_waits_for_a_retiring_primary_to_release_storage() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    // A parking watcher has already removed its socket while native storage drains.
    let retiring = hold_storage(root).await?;
    let watcher = waiting_for_storage(root, &["watch", "--idle-exit", "1s"]).await?;
    retiring.shutdown().await?;
    drop(retiring);
    let output =
        tokio::time::timeout(Duration::from_secs(30), watcher.wait_with_output()).await??;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["owner"],
        "ready"
    );
    Ok(())
}

async fn hold_storage(
    root: &Path,
) -> Result<std::sync::Arc<codevetra_agent::RocksProjectRuntime>, Box<dyn Error>> {
    Ok(codevetra_agent::RocksProjectRuntime::open(
        root,
        &codevetra_db::rocks::StorageRequest::new(Duration::from_secs(30))?,
    )
    .await?)
}

async fn waiting_for_storage(root: &Path, args: &[&str]) -> Result<Child, Box<dyn Error>> {
    let mut child = command(root, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    wait_for_storage_notice(&mut child).await?;
    Ok(child)
}

async fn wait_for_storage_notice(child: &mut Child) -> Result<(), Box<dyn Error>> {
    let mut admission = String::new();
    let stderr = child.stderr.as_mut().ok_or("missing startup stderr")?;
    tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(stderr).read_line(&mut admission),
    )
    .await??;
    assert!(
        admission.contains("waiting for storage admission"),
        "{admission}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_waits_for_storage_then_serves_as_primary() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir_in("/tmp")?;
    let root = project.path();
    let retiring = hold_storage(root).await?;
    let child = waiting_for_storage(root, &["serve", "--mcp", "--no-auto-sync"]).await?;
    let pid = child.id().ok_or("missing MCP process")?;
    retiring.shutdown().await?;
    drop(retiring);

    let mut primary = McpProcess::from_child(child)?;
    let reply = primary.call("codevetra_status", json!({})).await?;
    assert!(
        reply["result"]["structuredContent"]["project"]["snapshot"].is_object(),
        "{reply}"
    );
    let status = cli(root, &["status", "--json"]).await?;
    assert_eq!(status["client"]["owner"]["pid"], pid);
    assert_eq!(
        sigterm(&mut primary.child).await?.signal(),
        Some(signal_hook::consts::SIGTERM)
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_waits_for_storage_then_calls_the_appearing_owner() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir_in("/tmp")?;
    let root = project.path();
    let mut watcher = command(root, &["watch", "--idle-exit", "10m"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut ready = String::new();
    tokio::time::timeout(
        Duration::from_secs(30),
        BufReader::new(watcher.stdout.take().ok_or("missing watcher stdout")?)
            .read_line(&mut ready),
    )
    .await??;
    assert_eq!(serde_json::from_str::<Value>(&ready)?["owner"], "ready");
    // Keep the real listener and its storage lease alive while its name is absent.
    let socket = root.join(".codevetra/owner.sock");
    let parked = socket.with_extension("parked");
    std::fs::rename(&socket, &parked)?;
    let child = waiting_for_storage(root, &["serve", "--mcp", "--no-auto-sync"]).await?;
    let waiting_watch = waiting_for_storage(root, &["watch"]).await?;
    std::fs::rename(parked, socket)?;

    let mut proxy = McpProcess::from_child(child)?;
    let reply = proxy.call("codevetra_status", json!({})).await?;
    assert_eq!(
        reply["result"]["structuredContent"]["autoSync"]["idleExitSeconds"], 600,
        "{reply}"
    );
    proxy.close().await?;
    let handoff =
        tokio::time::timeout(Duration::from_secs(5), waiting_watch.wait_with_output()).await??;
    assert!(handoff.status.success() && handoff.stdout.is_empty());
    let stderr = std::str::from_utf8(&handoff.stderr)?;
    assert!(
        stderr.contains("already serving this project")
            && stderr.contains(&watcher.id().ok_or("watcher exited")?.to_string()),
        "{stderr}"
    );
    assert!(sigterm(&mut watcher).await?.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_stops_watch_and_mcp_while_waiting_for_storage() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let retiring = hold_storage(project.path()).await?;
    for args in [&["watch"][..], &["serve", "--mcp"]] {
        let mut child = waiting_for_storage(project.path(), args).await?;
        let _input = child.stdin.take().ok_or("missing startup stdin")?;
        assert!(sigterm(&mut child).await?.success());
    }
    retiring.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn uncontended_mcp_preserves_an_inherited_ignored_sigint() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let child = mcp_ignoring_sigint(project.path())?;
    verify_mcp_survives_sigint(child).await
}

#[tokio::test]
async fn contended_mcp_preserves_an_inherited_ignored_sigint() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let retiring = hold_storage(project.path()).await?;
    let mut child = mcp_ignoring_sigint(project.path())?;
    wait_for_storage_notice(&mut child).await?;
    retiring.shutdown().await?;
    drop(retiring);
    verify_mcp_survives_sigint(child).await
}

#[tokio::test]
async fn sigint_drains_the_mcp_admission_wait_even_when_inherited_as_ignored()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let retiring = hold_storage(project.path()).await?;
    let mut child = mcp_ignoring_sigint(project.path())?;
    wait_for_storage_notice(&mut child).await?;
    let _stdin = child.stdin.take().ok_or("missing MCP stdin")?;
    send_signal(&child, "-INT").await?;
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await??;
    retiring.shutdown().await?;
    assert!(status.success(), "{status}");
    Ok(())
}

fn mcp_ignoring_sigint(root: &Path) -> std::io::Result<Child> {
    Command::new("/bin/sh")
        .args([
            "-c",
            r#"trap '' INT; exec "$0" "$@""#,
            env!("CARGO_BIN_EXE_codevetra"),
            "serve",
            "--mcp",
            "--no-auto-sync",
        ])
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn verify_mcp_survives_sigint(child: Child) -> Result<(), Box<dyn Error>> {
    let mut mcp = McpProcess::from_child(child)?;
    assert!(mcp.request("server/discover", json!({})).await?["result"].is_object());
    send_signal(&mcp.child, "-INT").await?;
    let reply = mcp.call("codevetra_status", json!({})).await?;
    assert!(
        reply["result"]["structuredContent"]["project"].is_object(),
        "{reply}"
    );
    mcp.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_mcp_accepts_sigterm_after_stdout_fails_with_stdin_open()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let retiring = hold_storage(project.path()).await?;
    let mut child =
        waiting_for_storage(project.path(), &["serve", "--mcp", "--no-auto-sync"]).await?;
    let mut input = child.stdin.take().ok_or("missing MCP stdin")?;
    drop(child.stdout.take().ok_or("missing MCP stdout")?);
    retiring.shutdown().await?;
    drop(retiring);
    // Tokio stdout reports the first failed blocking write on the next write.
    for id in [1, 2] {
        let ping = json!({"jsonrpc":"2.0","id":id,"method":"ping"});
        input.write_all(format!("{ping}\n").as_bytes()).await?;
    }
    let mut failure = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(child.stderr.take().ok_or("missing MCP stderr")?).read_line(&mut failure),
    )
    .await
    .map_err(|_| "no MCP output failure on stderr")??;
    assert!(failure.contains("MCP output stream failed"), "{failure}");
    assert_eq!(
        sigterm(&mut child).await?.signal(),
        Some(signal_hook::consts::SIGTERM)
    );
    Ok(())
}

async fn sigterm(child: &mut Child) -> Result<std::process::ExitStatus, Box<dyn Error>> {
    send_signal(child, "-TERM").await?;
    Ok(tokio::time::timeout(Duration::from_secs(5), child.wait()).await??)
}

async fn send_signal(child: &Child, signal: &str) -> Result<(), Box<dyn Error>> {
    let pid = child
        .id()
        .ok_or("process exited before signal")?
        .to_string();
    assert!(
        Command::new("/bin/kill")
            .args([signal, &pid])
            .status()
            .await?
            .success()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_watch_handoffs_let_the_serving_watcher_exit_when_idle()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    // Hold the same shared session lock as an attached MCP proxy until two
    // handoffs finish, even when child startup takes longer than the idle window.
    let state = root.join(".codevetra");
    std::fs::create_dir(&state)?;
    let session = std::fs::File::open(state)?;
    session.try_lock_shared()?;
    let mut primary = command(root, &["watch", "--idle-exit", "2s"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut ready = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(primary.stdout.take().ok_or("missing readiness pipe")?)
            .read_line(&mut ready),
    )
    .await??;
    assert_eq!(serde_json::from_str::<Value>(&ready)?["owner"], "ready");
    for _ in 0..2 {
        let probe = watch_probe(root).await?;
        assert_eq!(probe.stdout.as_slice(), b"");
        assert!(std::str::from_utf8(&probe.stderr)?.contains("already serving this project"));
    }
    drop(session);

    let while_probed = tokio::time::timeout(Duration::from_secs(30), async {
        let mut probes = tokio::time::interval(Duration::from_millis(150));
        probes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                status = primary.wait() => return Ok::<_, Box<dyn Error>>(status?),
                _ = probes.tick() => { watch_probe(root).await?; }
            }
        }
    })
    .await;
    if while_probed.is_err() {
        primary.kill().await?;
    }
    assert!(while_probed??.success());
    Ok(())
}

async fn watch_probe(root: &Path) -> Result<std::process::Output, Box<dyn Error>> {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        command(root, &["watch", "--idle-exit", "1s"]).output(),
    )
    .await??;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

async fn wait_fresh(root: &Path, name: &str) -> Result<(), Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = cli(root, &["status", "--json"]).await?;
            if status["project"]["fresh"] == true {
                let found = cli(root, &["find", name, "--format", "json", "--allow-stale"]).await?;
                if found["evidence"]["rows"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["name"] == name))
                {
                    return Ok::<_, Box<dyn Error>>(());
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await?
}

pub(super) async fn start_watch(root: &Path) -> Result<Child, Box<dyn Error>> {
    start_watch_with(root, &["watch"]).await
}

async fn start_watch_with(root: &Path, args: &[&str]) -> Result<Child, Box<dyn Error>> {
    let mut child = command(root, args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut ready = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(child.stdout.take().ok_or("watch output missing")?).read_line(&mut ready),
    )
    .await??;
    assert_eq!(serde_json::from_str::<Value>(&ready)?["owner"], "ready");
    Ok(child)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_recovers_after_watch_restart_without_adopting_old_continuations()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn example() {}\n")?;
    cli(root, &["index", "--format", "json"]).await?;
    let mut first = start_watch(root).await?;
    let args = &["serve", "--mcp", "--profile", "full"];
    let mut proxy = McpProcess::open(root, args).await?;
    let find = json!({"query":"example", "by":"name"});
    let original = proxy.call("codevetra_find", find.clone()).await?;
    let cursor = original["result"]["structuredContent"]["cursor"]["callId"]
        .as_str()
        .ok_or("cursor missing")?;
    let job = json!({"action":"embed"});
    let old = proxy.call("codevetra_admin", job.clone()).await?;
    assert_eq!(old["result"]["structuredContent"]["jobId"], 1, "{old}");
    tokio::time::timeout(Duration::from_secs(20), first.kill()).await??;
    let mut second = start_watch(root).await?;
    let mut other = McpProcess::open(root, args).await?;
    let new = other.call("codevetra_admin", job).await?;
    assert_eq!(new["result"]["structuredContent"]["jobId"], 1, "{new}");
    let status = proxy.call("codevetra_status", json!({})).await?;
    assert_eq!(
        status["result"]["structuredContent"]["project"]["fresh"], true,
        "{status}"
    );
    assert_eq!(status["result"]["_meta"]["ownerChanged"], "true");
    let current = proxy.call("codevetra_find", find.clone()).await?;
    assert_eq!(
        current["result"]["structuredContent"]["evidence"]["rows"][0]["name"], "example",
        "{current}"
    );
    assert!(current["result"]["_meta"]["ownerChanged"].is_null());
    for action in ["status", "cancel"] {
        let rejected = proxy
            .call("codevetra_admin", json!({"action":action,"jobId":1}))
            .await?;
        assert_eq!(
            rejected["result"]["_meta"]["code"], "conflict",
            "{rejected}"
        );
        assert!(
            rejected
                .to_string()
                .contains("prior job outcome is unverified")
        );
    }
    let mut delta = find;
    delta["since"] = json!(cursor);
    let stale = proxy.call("codevetra_find", delta.clone()).await?;
    assert_eq!(stale["result"]["_meta"]["code"], "conflict", "{stale}");
    delta["since"] = current["result"]["structuredContent"]["cursor"]["callId"].clone();
    let fresh = proxy.call("codevetra_find", delta).await?;
    assert_eq!(
        fresh["result"]["structuredContent"]["cursor"]["applied"], true,
        "{fresh}"
    );
    other.close().await?;
    proxy.close().await?;
    assert!(sigterm(&mut second).await?.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_owner_survives_mcp_eof_and_termination_drains_storage()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    std::fs::write(root.join("lib.rs"), "pub fn original() {}\n")?;
    let mut child = start_watch(root).await?;
    wait_fresh(root, "original").await?;
    assert_eq!(
        cli(root, &["status", "--json"]).await?["autoSync"]["active"],
        true
    );
    let (mut proxy, input) = owner(root, &["serve", "--mcp"]).await?;
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(20), proxy.wait())
            .await??
            .success()
    );
    assert!(
        child.try_wait()?.is_none(),
        "MCP disconnect stopped the headless owner"
    );
    std::fs::write(root.join("lib.rs"), "pub fn replacement() {}\n")?;
    wait_fresh(root, "replacement").await?;
    let pid = child.id().ok_or("headless process exited")?.to_string();
    assert!(
        tokio::process::Command::new("/bin/kill")
            .args(["-TERM", &pid])
            .status()
            .await?
            .success()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(30), child.wait())
            .await??
            .success()
    );
    assert_eq!(
        cli(root, &["status", "--json"]).await?["project"]["fresh"],
        true
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_project_ipc_preserves_the_serving_hosts_write_gate() -> Result<(), Box<dyn Error>>
{
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    std::fs::write(b.path().join("lib.rs"), "pub fn secondary() {}\n")?;
    cli(b.path(), &["index", "--format", "json"]).await?;
    // A server that only reads does not create the index it serves.
    cli(a.path(), &["index", "--format", "json"]).await?;
    let mut host = McpProcess::open(
        a.path(),
        &[
            "serve",
            "--mcp",
            "--profile",
            "full",
            "--no-write-tools",
            "--no-auto-sync",
        ],
    )
    .await?;
    let status = host
        .call("codevetra_status", json!({"projectPath":b.path()}))
        .await?;
    assert_eq!(
        status["result"]["structuredContent"]["project"]["fresh"], true,
        "{status}"
    );
    let mut proxy = McpProcess::open(b.path(), &["serve", "--mcp", "--profile", "full"]).await?;
    let denied = proxy
        .call("codevetra_note", json!({"action":"add","text":"example"}))
        .await?;
    assert!(
        denied.to_string().contains("read-only write gate"),
        "{denied}"
    );
    proxy.close().await?;
    host.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_proxy_remains_usable_across_idle_deadline_then_watcher_parks()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    let mut child = command(root, &["watch", "--idle-exit", "2s"])
        .stdout(Stdio::piped())
        .spawn()?;
    let mut ready = String::new();
    tokio::time::timeout(
        Duration::from_secs(20),
        BufReader::new(child.stdout.take().ok_or("readiness missing")?).read_line(&mut ready),
    )
    .await??;
    let mut proxy = McpProcess::open(root, &["serve", "--mcp"]).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        child.try_wait()?.is_none(),
        "parked with an attached MCP proxy"
    );
    let reply = proxy.call("codevetra_status", json!({})).await?;
    assert_eq!(
        reply["result"]["structuredContent"]["autoSync"]["idleExitSeconds"],
        2
    );
    proxy.close().await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(15), child.wait())
            .await??
            .success()
    );
    Ok(())
}

async fn restart_with_reused_job(
    root: &Path,
) -> Result<(Child, McpProcess, McpProcess), Box<dyn Error>> {
    std::fs::write(root.join("lib.rs"), "pub fn example() {}\n")?;
    cli(root, &["index", "--format", "json"]).await?;
    let mut first = start_watch(root).await?;
    let args = &["serve", "--mcp", "--profile", "full"];
    let mut proxy = McpProcess::open(root, args).await?;
    let old = proxy
        .call("codevetra_admin", json!({"action":"embed"}))
        .await?;
    assert_eq!(old["result"]["structuredContent"]["jobId"], 1, "{old}");
    let saved = proxy
        .call(
            "codevetra_session",
            json!({
                "action":"macro_save","name":"job-control","steps":[
                    {"tool":"codevetra_admin","args":{"action":"cancel","jobId":1}},
                    {"tool":"codevetra_admin","args":{"action":"status","jobId":"${0}"}},
                    {"tool":"codevetra_admin","args":{"action":"cancel"}},
                    {"tool":"codevetra_admin","args":{"action":"status"}}
                ]
            }),
        )
        .await?;
    assert!(saved["result"]["structuredContent"].is_object(), "{saved}");
    tokio::time::timeout(Duration::from_secs(20), first.kill()).await??;
    let second = start_watch(root).await?;
    let mut other = McpProcess::open(root, args).await?;
    let new = other
        .call("codevetra_admin", json!({"action":"index","force":true}))
        .await?;
    assert_eq!(new["result"]["structuredContent"]["jobId"], 1, "{new}");
    Ok((second, proxy, other))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn macro_after_restart_cannot_cancel_or_claim_another_clients_job()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let (mut watcher, mut proxy, mut other) = restart_with_reused_job(project.path()).await?;
    let run = json!({"action":"macro_run","name":"job-control","args":[1]});
    for _ in 0..2 {
        let report = proxy.call("codevetra_session", run.clone()).await?;
        let fields = &report["result"]["structuredContent"];
        assert_eq!(fields["failedSteps"], 3, "{report}");
        for index in 0..3 {
            let step = &fields["steps"][index];
            assert_eq!(step["success"], false);
            assert!(
                step["output"]
                    .to_string()
                    .contains("prior job outcome is unverified"),
                "{step}"
            );
        }
        let output: Value = serde_json::from_str(
            fields["steps"][3]["output"]
                .as_str()
                .ok_or("missing output")?,
        )?;
        let job = output["jobId"].as_u64().ok_or("missing job ID")?;
        assert!(job > 1);
        let poll = proxy
            .call("codevetra_admin", json!({"action":"status","jobId":job}))
            .await?;
        assert_eq!(poll["result"]["structuredContent"]["jobId"], job, "{poll}");
        let nested = proxy
            .call(
                "codevetra_session",
                json!({"action":"macro_run","name":"job-control","args":[job]}),
            )
            .await?;
        assert_eq!(
            nested["result"]["structuredContent"]["failedSteps"], 2,
            "{nested}"
        );
    }
    let poll = other
        .call("codevetra_admin", json!({"action":"status","jobId":1}))
        .await?;
    let view = &poll["result"]["structuredContent"];
    assert_eq!(view["jobId"], 1);
    assert!(
        !matches!(view["status"].as_str(), Some("cancelled" | "cancelling")),
        "{poll}"
    );
    other.close().await?;
    proxy.close().await?;
    assert!(sigterm(&mut watcher).await?.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_without_id_is_refused_before_and_after_repin() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let (mut watcher, mut proxy, other) = restart_with_reused_job(project.path()).await?;
    for _ in 0..2 {
        let cancel = proxy
            .call("codevetra_admin", json!({"action":"cancel"}))
            .await?;
        assert_eq!(cancel["result"]["_meta"]["code"], "conflict", "{cancel}");
        assert!(
            cancel
                .to_string()
                .contains("prior job outcome is unverified")
        );
        let status = proxy.call("codevetra_status", json!({})).await?;
        assert_eq!(
            status["result"]["structuredContent"]["project"]["fresh"], true,
            "{status}"
        );
    }
    other.close().await?;
    proxy.close().await?;
    assert!(sigterm(&mut watcher).await?.success());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_registration_reports_a_live_unmanaged_owner_to_cli_and_read_only_mcp()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    cli(root, &["index", "--format", "json"]).await?;
    let mut child = start_watch_with(root, &["watch", "--idle-exit", "2h"]).await?;
    let pid = child.id().ok_or("watcher exited early")?;
    let mut proxy = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "read-only", "--no-auto-sync"],
    )
    .await?;
    let mcp = proxy.call("codevetra_status", json!({})).await?;
    proxy.close().await?;
    let status = cli(root, &["status", "--json"]).await?;
    let doctor = cli(root, &["doctor", "--format", "json"]).await?;
    let service = cli(root, &["service", "status", "--format", "json"]).await?;
    let text = tokio::time::timeout(Duration::from_secs(30), command(root, &["status"]).output())
        .await??;
    assert!(sigterm(&mut child).await?.success());
    assert_eq!(status["autoSync"]["active"], true);
    assert_eq!(service["registered"], false);
    assert_eq!(service["ownerAvailable"], true);
    for observation in [
        &mcp["result"]["structuredContent"],
        &status,
        &doctor,
        &service,
    ] {
        let watcher = &observation["watcherService"];
        assert_eq!(watcher["registration"], "unmanaged", "{watcher}");
        assert_eq!(watcher["running"], true);
        assert_eq!(watcher["pid"], pid);
        assert_eq!(watcher["idleExitSeconds"], 7200);
        assert!(watcher["executableCurrent"].is_null());
    }
    let line = std::str::from_utf8(&text.stdout)?
        .lines()
        .next()
        .ok_or("missing status")?;
    assert!(
        line.contains("unmanaged") && line.contains("running"),
        "{line}"
    );
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_registration_ignores_a_stale_lock_and_an_owner_without_auto_sync()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let root = project.path();
    cli(root, &["index", "--format", "json"]).await?;
    let lock = root.join(".codevetra/native-primary.lock");
    assert!(lock.is_file());
    let dormant = cli(root, &["status", "--json"]).await?;
    let mut owner = McpProcess::open(
        root,
        &["serve", "--mcp", "--profile", "read-only", "--no-auto-sync"],
    )
    .await?;
    let read_only = owner.call("codevetra_status", json!({})).await?;
    let service = cli(root, &["service", "status", "--format", "json"]).await?;
    owner.close().await?;
    assert_eq!(service["ownerAvailable"], true);
    for observation in [
        &dormant,
        &read_only["result"]["structuredContent"],
        &service,
    ] {
        let watcher = &observation["watcherService"];
        assert_eq!(watcher["registration"], "absent", "{watcher}");
        assert_eq!(watcher["running"], false);
        assert!(watcher["pid"].is_null());
    }
    assert!(lock.is_file());
    Ok(())
}

async fn wait_for_capacity_attempts(root: &Path, attempts: u64) -> Result<Value, Box<dyn Error>> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tick.tick().await;
            let status = cli(root, &["status", "--json"]).await?;
            if status["autoSync"]["capacityFailureAttempts"] == attempts {
                return Ok(status);
            }
        }
    })
    .await?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capacity_suspension_does_not_follow_a_restarted_watch_process()
-> Result<(), Box<dyn Error>> {
    use std::fmt::Write as _;

    let project = tempfile::tempdir()?;
    let root = project.path();
    let file = root.join("engine.rs");
    std::fs::write(&file, "pub fn original() {}")?;
    cli(root, &["index", "--format", "json"]).await?;
    let mut source = String::new();
    for item in 0..64 {
        writeln!(source, "pub fn example_{item}() {{}}")?;
    }
    for number in 0..16 {
        std::fs::write(root.join(format!("sample_{number}.rs")), &source)?;
    }
    let config = root.join(".codevetra/config.json");
    std::fs::write(&config, r#"{"maxGenerationBytes":524288}"#)?;
    let mut first = start_watch(root).await?;
    for attempt in 1..5 {
        wait_for_capacity_attempts(root, attempt).await?;
        std::fs::write(&file, format!("pub fn edit_{attempt}() {{}}"))?;
    }
    let suspended = wait_for_capacity_attempts(root, 5).await?;
    let job = tokio::time::timeout(
        Duration::from_secs(30),
        command(root, &["index", "--format", "json"]).output(),
    )
    .await??;
    assert!(sigterm(&mut first).await?.success());

    let mut second = start_watch(root).await?;
    let restarted = wait_for_capacity_attempts(root, 1).await?;
    std::fs::write(config, "{}")?;
    let fresh = wait_fresh(root, "edit_4").await;
    let recovered = cli(root, &["status", "--json"]).await?;
    assert!(sigterm(&mut second).await?.success());
    fresh?;
    assert_eq!(suspended["autoSync"]["capacityRetrySuppressed"], true);
    assert!(suspended["autoSyncSuspension"]["nextRetryAt"].is_u64());
    assert_eq!(restarted["autoSync"]["capacityRetrySuppressed"], false);
    assert!(restarted["autoSync"]["nextRetryAt"].is_u64());
    assert!(recovered["autoSyncSuspension"].is_null());
    assert_eq!(recovered["project"]["fresh"], true);

    assert!(!job.status.success());
    let report: Value = serde_json::from_slice(&job.stderr)?;
    let detail = &report["failureDetail"];
    assert_eq!(detail["stage"], "parse");
    assert!(
        detail["message"]
            .as_str()
            .is_some_and(|message| message.contains("bytes of 524288"))
    );
    assert_eq!(detail["capacity"]["limitBytes"], 524_288);
    assert!(
        detail["capacity"]["neededBytes"]
            .as_u64()
            .is_some_and(|n| n > 524_288)
    );
    assert!(report["fileFailure"]["path"].is_string());
    Ok(())
}

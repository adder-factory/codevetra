//! Reconcile through the real CLI against a native owner with an older generation contract.

use super::{Value, fs, json, upgrade_with_isolated_release};
use codevetra_agent::RocksProjectRuntime;
use codevetra_db::rocks::StorageRequest;
use codevetra_mcp::ToolResult;
use std::{error::Error, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixListener,
    process::Command,
};

type TestResult = Result<(), Box<dyn Error>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Setup {
    Serving,
    ReadOnly,
    PreviousProtocol,
}

/// Only the project owner knows its version. Its no-op index and status agree
/// about this generation, including freshness under the owner's contract.
async fn serve_older_generation(
    listener: &UnixListener,
    version: Option<&str>,
    setup: Setup,
) -> TestResult {
    let current = json!({
        "generation_id":"11111111-1111-4111-8111-111111111111",
        "source_revision":"published-revision", "digest_version":"V37"
    });
    let mut status = json!({
        "project":{"fresh":true,"snapshot":{"current":current},"live_source_revision":"published-revision"}
    });
    if let Some(version) = version {
        status["version"] = json!(version);
    }
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Ok(size) = stream.read_u32().await else {
            continue; // Owner discovery can connect and close without sending a frame.
        };
        assert!(size <= 64 * 1024);
        let mut bytes = vec![0; usize::try_from(size)?];
        stream.read_exact(&mut bytes).await?;
        let request: Value = serde_json::from_slice(&bytes)?;
        let protocol = if setup == Setup::PreviousProtocol {
            4
        } else {
            5
        };
        if request["version"] != protocol {
            continue; // The released listener closes an incompatible request before dispatch.
        }
        if setup == Setup::PreviousProtocol {
            assert_eq!(request["tool"], "codevetra_status");
            assert_eq!(request["arguments"], json!({}));
        }
        let payload = match (
            request["tool"].as_str(),
            request["arguments"]["action"].as_str(),
        ) {
            (Some("codevetra_status"), _) | (Some("codevetra_admin"), Some("doctor")) => {
                status.clone()
            }
            (Some("codevetra_admin"), Some("index")) if setup == Setup::ReadOnly => json!({
                "status":"failed","error":{"code":"unavailable"}
            }),
            (Some("codevetra_admin"), Some("index")) => json!({
                "jobId":1, "status":"succeeded", "report":{"report":{
                    "generation_id":current["generation_id"], "source_revision":"published-revision",
                    "published":false,"live_source":"matched"
                }}
            }),
            _ => return Err("unexpected owner request".into()),
        };
        let result = ToolResult::text(serde_json::to_string_pretty(&payload)?)
            .with_structured_content(payload.as_object().ok_or("fixture object missing")?.clone());
        let reply = serde_json::to_vec(
            &json!({"status":"ok","owner_instance":"older-owner","result":result}),
        )?;
        stream.write_u32(u32::try_from(reply.len())?).await?;
        stream.write_all(&reply).await?;
    }
}

async fn check_owner_upgrade(version: Option<&str>, setup: Setup) -> TestResult {
    let project = tempfile::tempdir_in("/tmp")?;
    let root = project.path().canonicalize()?;
    let home = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    fs::write(root.join("lib.rs"), "pub fn example() {}\n")?;
    let runtime =
        RocksProjectRuntime::open(&root, &StorageRequest::new(Duration::from_secs(30))?).await?;
    let socket = root.join(".codevetra/owner.sock");
    let listener = UnixListener::bind(&socket)?;
    let mut upgrade = Command::from(upgrade_with_isolated_release(&root, bin.path())?);
    upgrade.env("HOME", home.path()).kill_on_drop(true);
    let output = tokio::select! {
        served = serve_older_generation(&listener, version, setup) => return served,
        output = tokio::time::timeout(Duration::from_secs(30), upgrade.output()) => output??,
    };
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout)?;
    let project = &report["projectReconciliation"];
    assert_eq!(project["index"]["state"], "owner_outdated", "{project}");
    assert_eq!(project["retryable"], true);
    assert_eq!(project["fresh"], false);
    assert_eq!(report["completed"], false);
    assert_eq!(project["verification"]["state"], "blocked");
    for message in [
        &project["index"]["message"],
        &project["verification"]["message"],
    ] {
        let message = message.as_str().ok_or("owner message missing")?;
        assert!(
            message.contains(&std::process::id().to_string()),
            "{message}"
        );
        assert!(message.contains(version.unwrap_or("unknown")), "{message}");
        assert!(message.contains("V37"), "{message}");
    }
    let guidance = report["nextSteps"].to_string();
    assert!(
        guidance.contains("agent host") && guidance.contains("upgrade --apply"),
        "{guidance}"
    );
    // The operator releases the original owner. The identical command can now finish locally.
    drop(listener);
    fs::remove_file(socket)?;
    runtime.shutdown().await?;
    let resumed = tokio::time::timeout(Duration::from_secs(30), upgrade.output()).await??;
    let report: Value = serde_json::from_slice(&resumed.stdout)?;
    assert!(
        resumed.status.success() && report["completed"] == true,
        "{report}"
    );
    assert_eq!(report["projectReconciliation"]["fresh"], true);
    Ok(())
}

#[tokio::test]
async fn older_owner_cannot_certify_the_installed_generation_contract() -> TestResult {
    check_owner_upgrade(Some("4.0.11"), Setup::PreviousProtocol).await
}

#[tokio::test]
async fn unversioned_owner_cannot_certify_the_installed_generation_contract() -> TestResult {
    check_owner_upgrade(None, Setup::PreviousProtocol).await
}

#[tokio::test]
async fn matching_owner_version_cannot_certify_an_older_generation_contract() -> TestResult {
    check_owner_upgrade(Some(env!("CARGO_PKG_VERSION")), Setup::Serving).await
}

#[tokio::test]
async fn older_owner_that_denies_indexing_still_reports_its_version() -> TestResult {
    check_owner_upgrade(Some("4.0.11"), Setup::ReadOnly).await
}

#[tokio::test]
async fn plain_cli_status_preserves_v4_owner_and_new_client_evidence() -> TestResult {
    let project = tempfile::tempdir_in("/tmp")?;
    let root = project.path().canonicalize()?;
    // An owner opens its storage before it listens, so its project is initialized.
    fs::create_dir_all(root.join(".codevetra/data"))?;
    fs::write(root.join(".codevetra/data/CURRENT"), "")?;
    let listener = UnixListener::bind(root.join(".codevetra/owner.sock"))?;
    let expected = format!(
        r#"{{
  "client": {{
    "generationDigestVersion": "{:?}",
    "owner": {{
      "pid": {}
    }},
    "version": "{}"
  }},
  "project": {{
    "fresh": true,
    "live_source_revision": "published-revision",
    "snapshot": {{
      "current": {{
        "digest_version": "V37",
        "generation_id": "11111111-1111-4111-8111-111111111111",
        "source_revision": "published-revision"
      }}
    }}
  }},
  "version": "4.0.11"
}}
"#,
        codevetra_domain::GenerationDigestVersion::CURRENT,
        std::process::id(),
        env!("CARGO_PKG_VERSION")
    );
    for flags in [&["--json"][..], &["--format", "json"][..]] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codevetra"));
        command
            .current_dir(&root)
            .arg("status")
            .args(flags)
            .kill_on_drop(true);
        let output = tokio::select! {
            served = serve_older_generation(&listener, Some("4.0.11"), Setup::PreviousProtocol) => return served,
            result = tokio::time::timeout(Duration::from_secs(10), command.output()) => result??,
        };
        assert!(output.status.success());
        assert_eq!(std::str::from_utf8(&output.stdout)?, expected);
    }
    Ok(())
}

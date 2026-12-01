//! End-to-end managed SSH installation and preservation using isolated host configuration.

mod dependency_ownership;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "remote_install/owner_upgrade.rs"]
mod owner_upgrade;

use std::{error::Error, fs, path::Path, process::Command};

use serde_json::{Value, json};

fn install(project: &Path, home: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_codevetra"))
        .env("HOME", home)
        .env("USERPROFILE", home)
        .current_dir(project)
        .arg("install")
        .args(["--yes", "--target", "cursor"])
        .args(args)
        .output()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn upgrade_with_isolated_release(project: &Path, bin: &Path) -> std::io::Result<Command> {
    use std::os::unix::fs::PermissionsExt as _;
    let git = bin.join("git");
    fs::write(
        &git,
        format!(
            "#!/bin/sh\ntest \"$1\" = ls-remote || exit 1\necho 'fixture refs/tags/v{}'\n",
            env!("CARGO_PKG_VERSION")
        ),
    )?;
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700))?;
    let mut upgrade = Command::new(env!("CARGO_BIN_EXE_codevetra"));
    upgrade
        .current_dir(project)
        .env("PATH", bin)
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .env_remove("XDG_CONFIG_HOME")
        .args(["upgrade", "--apply", "--json"]);
    Ok(upgrade)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn missing_home_keeps_local_watcher_handling_for_a_visible_ssh_registration()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    fs::create_dir(project.path().join(".cursor"))?;
    let registration = project.path().join(".cursor/mcp.json");
    fs::write(
        &registration,
        r#"{"mcpServers":{"codevetra":{"command":"ssh","args":["mirror","codevetra","serve","--mcp"]}}}"#,
    )?;
    let output = upgrade_with_isolated_release(project.path(), bin.path())?.output()?;
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert!(
        output.status.success() && report["completed"] == true,
        "{report}"
    );
    let steps = report["nextSteps"].to_string();
    assert!(
        steps.contains("HOME") && steps.contains("USERPROFILE"),
        "{report}"
    );
    assert!(steps.contains("watcher registration directory"), "{report}");
    assert!(!project.path().join(".codevetra/data").exists());
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn upgrade_without_a_watcher_completes_with_an_uninspectable_service_directory()
-> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let mut upgrade = upgrade_with_isolated_release(project.path(), bin.path())?;
    for missing_home in [true, false] {
        if !missing_home {
            // The parent exists as a regular file. This gives ENOTDIR even for root.
            fs::write(
                home.path().join(if cfg!(target_os = "macos") {
                    "Library"
                } else {
                    ".config"
                }),
                "keep",
            )?;
            upgrade.env("HOME", home.path());
        }
        let output = upgrade.output()?;
        let report: Value = serde_json::from_slice(&output.stdout)?;
        assert!(
            output.status.success() && report["completed"] == true,
            "{report}"
        );
        assert!(
            report["nextSteps"]
                .as_array()
                .is_some_and(|steps| steps.iter().any(|step| step
                    .as_str()
                    .is_some_and(|s| s.contains("watcher registration directory")))),
            "{report}"
        );
    }
    let clean_home = tempfile::tempdir()?;
    upgrade.env("HOME", clean_home.path());
    let output = upgrade.output()?;
    let clean: Value = serde_json::from_slice(&output.stdout)?;
    assert!(
        output.status.success() && clean["completed"] == true,
        "{clean}"
    );
    assert!(
        !clean["nextSteps"]
            .to_string()
            .contains("watcher registration directory")
    );

    let unit = watcher_unit(clean_home.path(), project.path())?;
    fs::write(&unit, "foreign definition")?;
    fs::set_permissions(&unit, fs::Permissions::from_mode(0o600))?;
    let denied = upgrade.output()?;
    let blocked: Value = serde_json::from_slice(&denied.stdout)?;
    assert!(
        !denied.status.success() && blocked["completed"] == false,
        "{blocked}"
    );
    assert!(
        blocked["nextSteps"]
            .to_string()
            .contains("Watcher registration repair failed")
    );
    assert_eq!(fs::read_to_string(unit)?, "foreign definition");
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn watcher_unit(home: &Path, project: &Path) -> std::io::Result<std::path::PathBuf> {
    let (relative_dir, extension) = if cfg!(target_os = "macos") {
        ("Library/Application Support/CodeVetra/Watchers", "plist")
    } else {
        (".config/systemd/user", "service")
    };
    let unit_dir = home.join(relative_dir);
    fs::create_dir_all(&unit_dir)?;
    let root = project.canonicalize()?;
    let hash = blake3::hash(root.as_os_str().as_encoded_bytes()).to_hex();
    Ok(unit_dir.join(format!(
        "com.adder-factory.codevetra.{}.{extension}",
        &hash[..32]
    )))
}

#[test]
fn ssh_install_and_reinstall_keep_the_index_and_hooks_on_the_server() -> Result<(), Box<dyn Error>>
{
    let parent = tempfile::tempdir()?;
    let project = parent.path().join("example's app");
    let home = tempfile::tempdir()?;
    fs::create_dir(&project)?;
    fs::create_dir(project.join(".cursor"))?;
    let initialized = Command::new("git")
        .env("HOME", home.path())
        .args(["init", "--quiet"])
        .arg(&project)
        .output()?;
    assert!(initialized.status.success());

    let entry = project.join(".cursor/mcp.json");
    let prior = json!({"mcpServers":{"codevetra":{"command":"codevetra","args":["serve","--mcp","--profile","coding","--no-auto-sync"],"env":{"EXAMPLE":"keep"}}}});
    fs::write(&entry, serde_json::to_vec(&prior)?)?;
    let args = [
        "--remote",
        "index-server",
        "--remote-project-path",
        "/srv/mirror/example's app",
    ];
    let installed = install(&project, home.path(), &args)?;
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let bytes = fs::read(&entry)?;
    let actual: Value = serde_json::from_slice(&bytes)?;
    let server = &actual["mcpServers"]["codevetra"];
    assert_eq!(server["command"], "ssh");
    assert_eq!(
        server["args"],
        json!([
            "-T",
            "-o",
            "BatchMode=yes",
            "--",
            "index-server",
            "codevetra",
            "serve",
            "--mcp",
            "--project-path",
            "'/srv/mirror/example'\\''s app'",
            "--profile",
            "coding",
            "--no-auto-sync"
        ])
    );
    assert_eq!(server["env"], prior["mcpServers"]["codevetra"]["env"]);
    for repeat in [&args[..], &["--location", "local"][..]] {
        assert!(install(&project, home.path(), repeat)?.status.success());
        assert_eq!(fs::read(&entry)?, bytes);
    }
    assert!(!project.join(".codevetra/data").exists());
    for hook in ["post-merge", "post-checkout", "post-rewrite"] {
        assert!(!project.join(".git/hooks").join(hook).exists());
    }
    Ok(())
}

#[test]
fn invalid_remote_options_fail_before_writing_registration() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    for args in [
        &["--remote", "-invalid"][..],
        &["--remote", "invalid host"],
        &[
            "--remote",
            "index-server",
            "--remote-project-path",
            "/srv/../other",
        ],
        &["--remote", "index-server", "--location", "global"],
        &["--remote", "index-server", "--command", "alternative"],
        &["--remote-project-path", "/srv/app"],
    ] {
        assert!(!install(project.path(), home.path(), args)?.status.success());
        assert!(!project.path().join(".cursor/mcp.json").exists());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn toml_and_command_array_registrations_retarget_the_mapped_mirror() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let local = project.path().canonicalize()?;
    fs::create_dir(local.join(".codevetra"))?;
    let config =
        json!({"pathMap":{"/srv/mirror/example":(local.to_str().ok_or("invalid fixture path")?)}});
    fs::write(
        local.join(".codevetra/config.json"),
        serde_json::to_vec(&config)?,
    )?;
    fs::create_dir(local.join(".codex"))?;
    let codex = local.join(".codex/config.toml");
    fs::write(
        &codex,
        "[mcp_servers.codevetra]\ncommand='codevetra'\nargs=['serve','--mcp','--no-write-tools']\nenabled=false\n",
    )?;
    let opencode = local.join("opencode.json");
    fs::write(
        &opencode,
        serde_json::to_vec(&json!({"mcp":{"codevetra":{
            "type":"local","enabled":false,"command":["codevetra","serve","--mcp","--no-write-tools"]
        }}}))?,
    )?;
    for host in ["first-server", "second-server"] {
        let run = Command::new(env!("CARGO_BIN_EXE_codevetra"))
            .env("HOME", home.path())
            .current_dir(&local)
            .args([
                "install",
                "--yes",
                "--remote",
                host,
                "--target",
                "codex,opencode",
            ])
            .output()?;
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let toml = fs::read_to_string(&codex)?.parse::<toml_edit::DocumentMut>()?;
        let table = &toml["mcp_servers"]["codevetra"];
        assert_eq!(table["command"].as_str(), Some("ssh"));
        assert_eq!(table["enabled"].as_bool(), Some(false));
        let codex_args = table["args"]
            .as_array()
            .ok_or("missing SSH args")?
            .iter()
            .map(|arg| arg.as_str())
            .collect::<Option<Vec<_>>>()
            .ok_or("invalid SSH args")?;
        assert_eq!(
            codex_args,
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "--",
                host,
                "codevetra",
                "serve",
                "--mcp",
                "--project-path",
                "/srv/mirror/example",
                "--no-write-tools"
            ]
        );
        let packed: Value = serde_json::from_slice(&fs::read(&opencode)?)?;
        assert_eq!(packed["mcp"]["codevetra"]["enabled"], false);
        let command = packed["mcp"]["codevetra"]["command"]
            .as_array()
            .ok_or("missing command")?;
        assert_eq!(command.first(), Some(&json!("ssh")));
        assert_eq!(
            command[1..],
            serde_json::to_value(codex_args)?
                .as_array()
                .ok_or("invalid arguments")?[..]
        );
    }
    assert!(!local.join(".codevetra/data").exists());
    Ok(())
}

#[test]
fn explicit_remote_keeps_an_unrecognized_serve_wrapper_intact() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    fs::create_dir(project.path().join(".cursor"))?;
    let path = project.path().join(".cursor/mcp.json");
    let original = br#"{"mcpServers":{"codevetra":{"command":"permission-wrapper","args":["serve","--mcp","--no-write-tools"]}}}"#;
    fs::write(&path, original)?;
    let result = install(
        project.path(),
        home.path(),
        &[
            "--remote",
            "index-server",
            "--remote-project-path",
            "/srv/app",
        ],
    )?;
    assert!(!result.status.success());
    assert_eq!(fs::read(path)?, original);
    Ok(())
}

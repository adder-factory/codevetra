//! Read-only commands leave a directory without `CodeVetra` state untouched.

use super::{TestResult, cli, json, project};
use std::{fs, path::Path, process::Command};

/// Documented exit status of a read-only command outside an initialized project.
const NOT_INITIALIZED: i32 = 3;

const READ_ONLY_COMMANDS: &[&[&str]] = &[
    &["status"],
    &["status", "--format", "json"],
    &["context", "target"],
    &["find", "target", "--by", "name"],
    &["node", "target"],
    &["graph", "target"],
    &["files"],
    &["affected", "src/lib.rs"],
    &["review", "context", "--ref", "HEAD"],
    &["embedding-status"],
    &["export"],
    &["similar", "target"],
    &["admin", "llm-plan"],
    &["session", "list"],
];

/// Maintenance of an existing index, which has nothing to maintain here.
const MAINTENANCE_COMMANDS: &[&[&str]] = &[
    &["embed"],
    &["db", "prune", "--confirm", "prune-old-generations"],
    &["admin", "sync"],
];

fn repository() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let root = project()?;
    let initialized = Command::new("git")
        .arg("-C")
        .arg(root.path())
        .args(["init", "--quiet"])
        .status()?;
    assert!(initialized.success());
    Ok(root)
}

fn assert_not_initialized(directory: &Path, arguments: &[&str]) -> TestResult {
    let output = cli(directory, arguments)?;
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(NOT_INITIALIZED),
        "{arguments:?}: {diagnostic}"
    );
    assert!(
        diagnostic.contains("not initialized") && diagnostic.contains("codevetra admin init -i"),
        "{arguments:?}: {diagnostic}"
    );
    assert!(
        !directory.join(".codevetra/data").exists(),
        "{arguments:?} created project storage"
    );
    Ok(())
}

#[test]
fn read_only_commands_report_an_uninitialized_repository_without_creating_state() -> TestResult {
    let root = repository()?;
    for arguments in READ_ONLY_COMMANDS {
        assert_not_initialized(root.path(), arguments)?;
        assert!(
            !root.path().join(".codevetra").exists(),
            "{arguments:?} created project state"
        );
    }
    Ok(())
}

#[test]
fn maintenance_commands_never_create_the_index_they_maintain() -> TestResult {
    let root = repository()?;
    for arguments in MAINTENANCE_COMMANDS {
        assert_not_initialized(root.path(), arguments)?;
        assert!(
            !root.path().join(".codevetra").exists(),
            "{arguments:?} created project state"
        );
    }
    Ok(())
}

#[test]
fn a_read_only_server_reports_an_uninitialized_repository_without_creating_state() -> TestResult {
    let root = repository()?;
    for profile in [
        &["--profile", "read-only"][..],
        &["--profile", "full", "--no-write-tools"],
    ] {
        let arguments = [&["serve", "--mcp", "--no-auto-sync"][..], profile].concat();
        assert_not_initialized(root.path(), &arguments)?;
        assert!(!root.path().join(".codevetra").exists(), "{arguments:?}");
    }
    Ok(())
}

#[test]
fn doctor_repairs_an_uninitialized_project_directory_without_creating_an_index() -> TestResult {
    let root = repository()?;
    let output = cli(root.path(), &["doctor", "--fix", "--format", "json"])?;
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report["projectReadiness"]["index"], "not_indexed",
        "{report}"
    );
    assert!(root.path().join(".codevetra").is_dir());
    assert!(!root.path().join(".codevetra/data").exists());
    Ok(())
}

#[test]
fn a_configuration_without_an_index_is_still_reported_as_not_initialized() -> TestResult {
    let root = repository()?;
    fs::create_dir(root.path().join(".codevetra"))?;
    fs::write(root.path().join(".codevetra/config.json"), "{}")?;
    assert_not_initialized(root.path(), &["status"])?;
    assert_not_initialized(root.path(), &["find", "target", "--by", "name"])
}

#[test]
fn doctor_reports_an_uninitialized_repository_without_creating_state() -> TestResult {
    let root = repository()?;
    let report = json(root.path(), &["doctor", "--format", "json"])?;
    assert_eq!(
        report["projectReadiness"]["index"], "not_indexed",
        "{report}"
    );
    assert!(!root.path().join(".codevetra").exists());
    Ok(())
}

#[test]
fn a_subdirectory_resolves_to_its_initialized_project() -> TestResult {
    let root = repository()?;
    json(root.path(), &["index", "--format", "json"])?;
    let source = root.path().join("src");
    let expected = json(root.path(), &["status", "--format", "json"])?;
    let nested = json(&source, &["status", "--format", "json"])?;
    assert_eq!(
        nested["project"]["snapshot"]["project_id"],
        expected["project"]["snapshot"]["project_id"]
    );
    let found = json(
        &source,
        &["find", "target", "--by", "name", "--format", "json"],
    )?;
    assert_eq!(found["evidence"]["rows"][0]["name"], "target");
    assert!(!source.join(".codevetra").exists());
    Ok(())
}

#[test]
fn indexing_an_uninitialized_repository_still_creates_its_state() -> TestResult {
    let root = repository()?;
    assert_not_initialized(root.path(), &["status"])?;
    json(root.path(), &["index", "--format", "json"])?;
    assert!(root.path().join(".codevetra/data").is_dir());
    json(root.path(), &["status", "--format", "json"])?;
    Ok(())
}

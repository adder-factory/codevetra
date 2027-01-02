//! Black-box native CLI proof. Invalid PostgreSQL/Docker settings catch cross-routing.

#[path = "rocks_cli/cli_surface.rs"]
mod cli_surface;
mod dependency_ownership;
#[path = "rocks_cli/linked_worktree.rs"]
mod linked_worktree;
#[path = "rocks_cli/newer_state.rs"]
mod newer_state;
#[path = "rocks_cli/uninitialized.rs"]
mod uninitialized;

use serde_json::Value;
use std::{
    error::Error,
    fs,
    path::Path,
    process::{Command, Output},
};

type TestResult = Result<(), Box<dyn Error>>;

fn cli(root: &Path, arguments: &[&str]) -> Result<Output, Box<dyn Error>> {
    Ok(Command::new(env!("CARGO_BIN_EXE_codevetra"))
        .args(arguments)
        .current_dir(root)
        .env(
            "CODEVETRA_DATABASE_URL",
            "invalid-postgresql-must-not-be-used",
        )
        .env("DOCKER_HOST", "unix:///codevetra-rocks-cli-no-docker.sock")
        .output()?)
}

fn json(root: &Path, arguments: &[&str]) -> Result<Value, Box<dyn Error>> {
    let output = cli(root, arguments)?;
    assert!(
        output.status.success(),
        "CLI failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn project() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    fs::create_dir(root.path().join("src"))?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = \"native_cli_probe\"\nversion = \"0.1.0\"\n",
    )?;
    fs::write(
        root.path().join("src/lib.rs"),
        "mod provider; pub fn caller() { provider::target(); }\n",
    )?;
    fs::write(root.path().join("src/provider.rs"), "pub fn target() {}\n")?;
    Ok(root)
}

fn traced_output(root: &Path, arguments: &[&str]) -> Result<(Output, usize), Box<dyn Error>> {
    let traces = tempfile::tempdir()?;
    let trace = traces.path().join("git-events.jsonl");
    let output = Command::new(env!("CARGO_BIN_EXE_codevetra"))
        .args(arguments)
        .current_dir(root)
        .env("GIT_TRACE2_EVENT", &trace)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Discovery enumerates tracked paths once per repository. This fixture has
    // one root and no nested repositories, and only the query is traced.
    let mut discoveries = 0;
    for line in fs::read_to_string(trace)?.lines() {
        let event: Value = serde_json::from_str(line)?;
        if event["event"] == "start"
            && event["argv"].as_array().is_some_and(|args| {
                args.windows(3)
                    .any(|args| args == ["ls-files", "-z", "--cached"])
            })
        {
            discoveries += 1;
        }
    }
    Ok((output, discoveries))
}

fn traced_query(root: &Path, arguments: &[&str]) -> Result<(Value, usize), Box<dyn Error>> {
    let (output, count) = traced_output(root, arguments)?;
    Ok((
        serde_json::from_slice(&output.stdout)
            .map_err(|error| format!("invalid JSON for {}: {error}", arguments[0]))?,
        count,
    ))
}

#[test]
fn exact_name_find_reports_live_freshness_with_one_discovery() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    let (report, discoveries) = traced_query(
        root.path(),
        &["find", "target", "--by", "name", "--format", "json"],
    )?;
    assert_eq!(report["freshness"], "current");
    assert_eq!(report["evidence"]["rows"][0]["name"], "target");
    eprintln!("exact name find discoveries = {discoveries}");
    assert_eq!(discoveries, 1);
    Ok(())
}

#[test]
fn file_read_derives_freshness_from_its_single_source_capture() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    let (report, discoveries) = traced_query(
        root.path(),
        &[
            "files",
            "--format",
            "read",
            "--file",
            "src/lib.rs",
            "--json",
        ],
    )?;
    assert_eq!(report["freshness"], "current");
    assert_eq!(report["evidence"]["source"]["fresh"], true);
    assert_eq!(discoveries, 1);
    Ok(())
}

#[test]
fn single_node_cli_uses_scope_kind_and_actionable_ambiguity() -> TestResult {
    let root = project()?;
    let root = root.path();
    fs::write(root.join("src/other.rs"), "pub fn target() {}\n")?;
    fs::write(root.join("paths.txt"), "src/provider.rs\n")?;
    json(root, &["index", "--format", "json"])?;
    for args in [&["node", "target"][..], &["node", "--symbol", "target"]] {
        let failure = cli(root, args)?;
        assert!(!failure.status.success());
        let error = String::from_utf8(failure.stderr)?;
        for field in ["symbolId", "src/other.rs", "src/provider.rs", "startLine"] {
            assert!(error.contains(field), "{error}");
        }
    }
    let report = json(
        root,
        &[
            "node",
            "target",
            "--kind",
            "function",
            "--scope-changed-paths-file",
            "paths.txt",
        ],
    )?;
    let symbol = &report["evidence"]["results"][0]["symbol"];
    assert_eq!(symbol["path"], "src/provider.rs");
    assert_eq!(symbol["scope"], "changed");
    Ok(())
}

#[test]
fn node_cli_exact_case_precedes_changed_paths_for_single_and_batch_names() -> TestResult {
    let root = project()?;
    let root = root.path();
    fs::write(root.join("src/types.rs"), "pub struct Config {}\n")?;
    fs::write(root.join("src/main.rs"), "pub fn config() {}\n")?;
    json(root, &["index", "--format", "json"])?;
    for (name, changed, expected) in [
        ("Config", "src/main.rs", "src/types.rs"),
        ("config", "src/types.rs", "src/main.rs"),
    ] {
        fs::write(root.join("paths.txt"), format!("{changed}\n"))?;
        for names in [vec![name], vec![name, "caller"]] {
            let mut args = vec!["node"];
            args.extend(names);
            args.extend(["--scope-changed-paths-file", "paths.txt"]);
            let result = json(root, &args)?;
            let symbol = &result["evidence"]["results"][0]["symbol"];
            assert_eq!(symbol["qualified_name"], name, "{result}");
            assert_eq!(symbol["path"], expected);
        }
    }
    Ok(())
}

#[test]
fn single_symbol_tools_return_candidate_locations_on_the_cli() -> TestResult {
    let root = project()?;
    let root = root.path();
    fs::write(root.join("src/other.rs"), "pub fn target() {}\n")?;
    json(root, &["index", "--format", "json"])?;
    for tool in ["graph", "blame", "tests-for"] {
        let result = cli(root, &[tool, "target"])?;
        assert!(!result.status.success());
        let message = String::from_utf8(result.stderr)?;
        for field in ["symbolId", "src/other.rs", "src/provider.rs", "startLine"] {
            assert!(message.contains(field), "{tool} {message}");
        }
    }
    Ok(())
}

#[test]
fn node_cli_help_explains_that_exact_case_precedes_scope_and_missing_names_fail() -> TestResult {
    let root = project()?;
    let help = cli(root.path(), &["node", "--help"])?;
    assert!(help.status.success());
    let output = String::from_utf8(help.stdout)?;
    let words = output.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(words.contains("--kind"));
    assert!(words.contains("exact case before"), "{words}");
    assert!(words.contains("missing or ambiguous"), "{words}");
    Ok(())
}

#[test]
fn missing_single_node_cli_fails_while_batch_keeps_the_other_result() -> TestResult {
    let root = project()?;
    let root = root.path();
    json(root, &["index", "--format", "json"])?;
    let missing = cli(root, &["node", "missing"])?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8(missing.stderr)?.contains("Symbol was not found"));
    let report = json(root, &["node", "caller", "missing"])?;
    assert_eq!(report["evidence"]["unresolved"][0]["requested"], "missing");
    assert_eq!(
        report["evidence"]["results"][0]["symbol"]["qualified_name"],
        "caller"
    );
    Ok(())
}

#[test]
fn find_cli_reports_lexical_term_budget_without_query_text() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    let query = (0..33)
        .map(|i| format!("needle{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let failure = cli(root.path(), &["find", "--by", "bm25", "--query", &query])?;
    assert!(!failure.status.success());
    let message = String::from_utf8(failure.stderr)?;
    assert!(message.contains("lexical_query_terms"), "{message}");
    assert!(!message.contains("needle"));
    assert!(!message.contains("src/"));
    Ok(())
}

#[test]
fn node_batch_shares_one_source_discovery_for_all_requested_symbols() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    let (report, discoveries) = traced_query(root.path(), &["node", "caller", "target", "--code"])?;
    assert_eq!(report["freshness"], "current");
    let rows = report["evidence"]["results"]
        .as_array()
        .ok_or("missing node rows")?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["source"]["fresh"] == true));
    assert_eq!(discoveries, 1);
    Ok(())
}

#[test]
fn source_queries_report_freshness_from_the_evidence_they_read() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    let mut counts = Vec::new();
    for args in [
        &[
            "context",
            "caller",
            "--exact-name",
            "caller",
            "--code",
            "--format",
            "json",
            "--mode",
            "deterministic",
        ][..],
        &[
            "explore",
            "caller",
            "--decision",
            "native",
            "--mode",
            "deterministic",
        ][..],
        &["imports", "--source", "all"][..],
        &["propose-rename", "target", "replacement"][..],
    ] {
        let (report, discoveries) = traced_query(root.path(), args)?;
        assert_eq!(report["freshness"], "current", "{report}");
        counts.push((args[0], discoveries));
    }
    assert_eq!(
        counts,
        [
            ("context", 1),
            ("explore", 1),
            ("imports", 1),
            ("propose-rename", 1)
        ]
    );
    Ok(())
}

#[test]
fn git_review_shares_its_source_observation_with_selected_windows() -> TestResult {
    let root = project()?;
    for args in [
        &["init", "--quiet"][..],
        &["add", "src", "Cargo.toml"][..],
        &[
            "-c",
            "user.name=Example",
            "-c",
            "user.email=example@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ][..],
    ] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(root.path())
                .args(args)
                .status()?
                .success()
        );
    }
    fs::write(
        root.path().join("src/provider.rs"),
        "pub fn target() -> u32 { 4 }\n",
    )?;
    json(root.path(), &["index", "--format", "json"])?;
    let (report, discoveries) = traced_query(root.path(), &["review", "context", "--ref", "HEAD"])?;
    assert_eq!(report["packet"]["freshness"], "current", "{report}");
    assert!(
        report["sourceAllocation"]["windows"]
            .as_array()
            .is_some_and(|windows| !windows.is_empty())
    );
    assert_eq!(discoveries, 1);
    let (audit, discoveries) = traced_query(root.path(), &["imports", "--source", "all"])?;
    assert_eq!(audit["freshness"], "current");
    assert_eq!(discoveries, 1);
    Ok(())
}

#[test]
fn static_trace_and_configured_layer_queries_observe_one_namespace() -> TestResult {
    let root = project()?;
    fs::create_dir(root.path().join(".codevetra"))?;
    fs::write(
        root.path().join(".codevetra/config.json"),
        r#"{"enableBiomarkers":true,"layers":[{"name":"application","paths":["src/**"]}]}"#,
    )?;
    fs::write(
        root.path().join("src/helper.ts"),
        "export function helper(): number { return 3; }\n",
    )?;
    fs::write(
        root.path().join("src/entry.ts"),
        "import { helper } from './helper';\nexport function entry(): number { return helper(); }\n",
    )?;
    json(root.path(), &["index", "--format", "json"])?;
    let found = json(
        root.path(),
        &["find", "entry", "--by", "name", "--format", "json"],
    )?;
    let id = found["evidence"]["rows"][0]["id"]
        .as_str()
        .ok_or("missing entry id")?;
    let (trace, count) = traced_output(
        root.path(),
        &["navigate", "trace", "--symbol-id", id, "--max-depth", "2"],
    )?;
    let summary = String::from_utf8(trace.stdout)?;
    assert!(summary.contains("fresh=true"), "{summary}");
    let definitions = summary
        .split_once("paths: ")
        .and_then(|(_, rest)| rest.split_once(" definitions"))
        .ok_or("missing trace size")?
        .0
        .parse::<usize>()?;
    assert!(definitions >= 2, "{summary}");
    assert_eq!(count, 1);
    json(
        root.path(),
        &[
            "admin",
            "biomarkers-refresh",
            "--no-dry-run",
            "--confirm",
            "--format",
            "json",
        ],
    )?;
    let (markers, count) = traced_query(
        root.path(),
        &["biomarkers", "--mode", "coverage", "--format", "json"],
    )?;
    assert_eq!(
        markers["evidence"]["projectLayerAnalysis"]["state"], "evaluated",
        "{markers}"
    );
    assert!(
        markers["evidence"]["projectLayerAnalysis"]["importsEvaluated"]
            .as_u64()
            .is_some_and(|n| n > 0)
    );
    assert_eq!(count, 1);
    let (risk, count) = traced_query(root.path(), &["review", "risk"])?;
    assert_eq!(risk["freshness"], "current", "{risk}");
    assert_eq!(count, 1);
    let (status, count) = traced_query(root.path(), &["status", "--format", "json"])?;
    assert_eq!(status["project"]["fresh"], true, "{status}");
    assert_eq!(count, 1);
    Ok(())
}

#[test]
fn unindexed_queries_preserve_the_missing_publication_diagnostic() -> TestResult {
    let root = project()?;
    // An initialized project without a generation; `uninitialized` covers a fresh directory.
    json(root.path(), &["admin", "init"])?;
    for args in [
        &["find", "target", "--by", "name"][..],
        &["files", "--format", "read", "--file", "src/lib.rs"][..],
        &["node", "target"][..],
        &["context", "target"][..],
        &["explore", "target"][..],
        &["imports", "--source", "all"][..],
        &["propose-rename", "target", "replacement"][..],
    ] {
        let result = cli(root.path(), args)?;
        assert!(!result.status.success(), "{args:?}");
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(
            diagnostic.contains("published project index"),
            "{args:?}: {diagnostic}"
        );
    }
    Ok(())
}

#[test]
fn host_discovery_prints_unmapped_path_warning_to_stderr() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    fs::write(
        root.path().join(".codevetra/config.json"),
        r#"{"pathMap":{"relative":"/client"}}"#,
    )?;
    let result = cli(root.path(), &["host", "--mode", "discover"])?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(
        report["discovery"]["root"],
        serde_json::json!(root.path().canonicalize()?)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stderr)
            .lines()
            .filter(|line| line.starts_with("pathMapping unavailable."))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn cold_full_rebuild_reports_changed_version_bytes_for_one_added_function() -> TestResult {
    use std::fmt::Write as _;
    let root = tempfile::tempdir()?;
    let path = root.path().join("functions.py");
    let mut source = String::new();
    for n in 0..256 {
        write!(source, "def worker_{n}(value):\n    return value + {n}\n\n")?;
    }
    fs::write(&path, &source)?;
    let args = ["index", "--workers", "1", "--force", "--format", "json"];
    json(root.path(), &args)?;
    source.push_str("def one_more(value):\n    return worker_0(value)\n");
    fs::write(&path, source)?;
    let edit = json(root.path(), &args)?;
    assert_eq!(edit["incremental_files"], 0);
    let bytes = edit["changed_bytes"]
        .as_u64()
        .ok_or("missing version-byte count")?;
    eprintln!("cold rebuild after one added function: {bytes} encoded version bytes");
    // The captured V36 publication wrote 157,538 bytes for these identical sources.
    assert!((1..=32 * 1024).contains(&bytes));
    let status = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(
        status["project"]["snapshot"]["current"]["changed_bytes"],
        bytes
    );
    assert_eq!(json(root.path(), &args)?["changed_bytes"], 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejected_storage_paths_keep_valid_files_and_fence_skipped_source_changes() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("1:sample.py"), "def ignored(): pass\n")?;
    fs::write(root.path().join("ordinary.py"), "def retained(): pass\n")?;
    let initial = json(root.path(), &["index", "--format", "json"])?;
    let skipped = &initial["skipped_items"];
    assert_eq!(skipped["unindexable_files"], 1);
    assert_eq!(skipped["items"][0]["path"], "1:sample.py");
    assert_eq!(skipped["items"][0]["field"], "normalized_path");
    let status = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(status["project"]["fresh"], true);
    assert_eq!(status["project"]["complete"], false);
    assert_eq!(status["project"]["unindexable_file_count"], 1);
    let doctor = json(root.path(), &["doctor", "--format", "json"])?;
    assert_eq!(doctor["unindexableFileCount"], 1);
    assert_eq!(doctor["failedParseCount"], 0);
    assert_eq!(doctor["skippedParseCount"], 0);
    assert_eq!(
        status["project"]["snapshot"]["current"]["counts"]["files"],
        1
    );
    fs::write(root.path().join("1:sample.py"), "def edited(): pass\n")?;
    let stale = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(stale["project"]["fresh"], false);
    let next = json(root.path(), &["index", "--format", "json"])?;
    assert_ne!(next["source_revision"], initial["source_revision"]);
    assert_eq!(next["skipped_items"]["items"], skipped["items"]);
    assert_ne!(
        next["skipped_items"]["observed_source_manifest"],
        skipped["observed_source_manifest"]
    );
    Ok(())
}

#[test]
fn oversized_ignore_marker_reports_its_relative_path_and_preserves_publication() -> TestResult {
    let root = project()?;
    let initial = json(root.path(), &["index", "--format", "json"])?;
    let parent = root.path().join("sources");
    fs::create_dir(&parent)?;
    for marker in [".codevetraignore", ".cartographignore"] {
        let file = parent.join(marker);
        fs::File::create(&file)?.set_len(1_048_577)?;
        let result = cli(root.path(), &["index", "--format", "json"])?;
        assert!(!result.status.success(), "oversized {marker} accepted");
        let diagnostic: Value = serde_json::from_slice(&result.stderr)?;
        let error = &diagnostic["error"];
        let local = format!("sources/{marker}");
        assert_eq!(error["stage"], "discover");
        assert_eq!(error["code"], "ignore_marker_too_large");
        assert_eq!(error["file_failure"]["path"], local);
        assert_eq!(error["previous_generation_visible"], true);
        let message = error["message"]
            .as_str()
            .ok_or("missing marker diagnostic")?;
        assert!(
            message.contains(&local) && message.contains("1 MiB") && message.contains("shorten"),
            "{message}"
        );
        assert!(!message.contains(&*root.path().to_string_lossy()));
        let find = cli(root.path(), &["find", "target", "--by", "name"])?;
        assert!(!find.status.success());
        let result = String::from_utf8_lossy(&find.stderr);
        assert!(
            result.contains(&local) && result.contains("1 MiB"),
            "{result}"
        );
        fs::remove_file(&file)?;
        let status = json(root.path(), &["status", "--format", "json"])?;
        assert_eq!(
            status["project"]["snapshot"]["current"]["generation_id"],
            initial["generation_id"]
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn oversized_marker_names_the_physical_unix_spelling_when_paths_alias() -> TestResult {
    let root = project()?;
    fs::create_dir_all(root.path().join("a/b"))?;
    fs::write(root.path().join("a/b/.codevetraignore"), "unused.rs\n")?;
    let alias = root.path().join(r"a\b");
    fs::create_dir(&alias)?;
    fs::File::create(alias.join(".codevetraignore"))?.set_len(1_048_577)?;
    let output = cli(root.path(), &["index", "--format", "json"])?;
    assert!(!output.status.success());
    let json: Value = serde_json::from_slice(&output.stderr)?;
    let error = &json["error"];
    assert_eq!(error["file_failure"]["path"], r"a\b/.codevetraignore");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains(r"a\\b/.codevetraignore"))
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn long_marker_paths_keep_an_actionable_query_error_within_the_wire_limit() -> TestResult {
    let root = project()?;
    json(root.path(), &["index", "--format", "json"])?;
    // The physical component fits NAME_MAX. Its escaped spelling exceeds the
    // MCP message limit, so the CLI can provide the full path in index JSON.
    let dir = root.path().join("\u{1}".repeat(220));
    fs::create_dir(&dir)?;
    fs::File::create(dir.join(".cartographignore"))?.set_len(1_048_577)?;
    let output = cli(root.path(), &["find", "target", "--by", "name"])?;
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(
        text.contains(".cartographignore")
            && text.contains("1 MiB")
            && text.contains("--format json"),
        "{text}"
    );
    Ok(())
}

#[test]
fn persistent_source_policy_failure_keeps_the_last_receipt_visible() -> TestResult {
    let root = project()?;
    let initial = json(root.path(), &["index", "--format", "json"])?;
    fs::write(
        root.path().join(".codevetra/config.json"),
        r#"{"maxFileSize":0}"#,
    )?;
    let failed = cli(root.path(), &["index", "--format", "json"])?;
    assert!(!failed.status.success());
    let status = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(status["project"]["freshness_state"], "unavailable");
    let snapshot = &status["project"]["snapshot"];
    assert_eq!(
        snapshot["current"]["generation_id"],
        initial["generation_id"]
    );
    assert!(snapshot["last_failed_generation"]["code"].is_string());
    let output = Command::new(env!("CARGO_BIN_EXE_codevetra"))
        .current_dir(root.path())
        .args(["doctor", "--format", "json"])
        .env("CODEVETRA_CHAT_ENDPOINT", "invalid-endpoint")
        .env("CODEVETRA_CHAT_MODEL", "example")
        .output()?;
    let doctor: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        doctor["lastFailedGeneration"],
        snapshot["last_failed_generation"]
    );
    assert_eq!(doctor["projectReadiness"]["freshness"], "unavailable");
    Ok(())
}

#[test]
fn a_split_sql_query_publishes_and_an_invalid_reference_keeps_its_location() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("counts.py"),
        "def counts(db):\n    return db.sql(\n        \"SELECT n FROM \"\n        \"t AS r\"\n    )\n",
    )?;
    let first = json(root.path(), &["index", "--force", "--format", "json"])?;
    assert_eq!(first["published"], true);
    assert_eq!(first["skipped_items"]["items"], serde_json::json!([]));
    fs::write(
        root.path().join("neighbor.py"),
        "def f(db):\n    return db.sql('SELECT n FROM \" \" JOIN t')\n",
    )?;
    let next = json(root.path(), &["index", "--format", "json"])?;
    assert_ne!(next["generation_id"], first["generation_id"]);
    let item = &next["skipped_items"]["items"][0];
    assert_eq!(item["field"], "reference_name");
    assert_eq!(item["symbol_kind"], "function");
    assert_eq!(item["value"], " ");
    assert_eq!(item["path"], "neighbor.py");
    assert_eq!(item["line"], 2);
    assert_eq!(item["column"], 33);
    Ok(())
}

#[test]
fn embed_requires_a_published_generation_before_model_configuration() -> TestResult {
    let root = tempfile::tempdir()?;
    // `admin init` without an index leaves storage that holds no generation yet.
    assert!(cli(root.path(), &["admin", "init"])?.status.success());
    let output = cli(root.path(), &["embed", "--format", "json"])?;
    assert!(!output.status.success());
    let job: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(job["failure"], "no_published_generation");
    Ok(())
}

#[test]
fn rejected_symbols_publish_their_valid_neighbors_and_persist_the_skip() -> TestResult {
    let root = tempfile::tempdir()?;
    let signature = "T".repeat(65_537);
    fs::write(
        root.path().join("fields.ts"),
        format!(
            "export function valid(): void {{}}\nexport function bounded(value: {signature}): void {{}}\n"
        ),
    )?;
    let report = json(root.path(), &["index", "--format", "json"])?;
    assert_eq!(report["published"], true);
    let skipped = &report["skipped_items"];
    let items = skipped["items"].as_array().ok_or("missing skipped items")?;
    assert_eq!(items.len(), 1, "{items:?}");
    let item = &items[0];
    assert_eq!(item["path"], "fields.ts");
    assert_eq!(item["line"], 2);
    assert_eq!(item["column"], 7);
    assert_eq!(item["symbol_kind"], "function");
    assert_eq!(item["field"], "signature");
    assert!(item["value"].as_str().is_some_and(|s| s.len() <= 80));
    assert_eq!(skipped["omitted"], 0);
    assert!(
        skipped["hint"]
            .as_str()
            .is_some_and(|s| s.contains(".codevetraignore"))
    );
    let repeated = json(root.path(), &["index", "--format", "json"])?;
    assert_eq!(&repeated["skipped_items"], skipped);
    let status = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(status["project"]["fresh"], true);
    assert_eq!(status["project"]["complete"], false);
    assert_eq!(status["project"]["skipped_item_count"], 1);
    assert_eq!(
        &status["project"]["snapshot"]["current"]["skipped_items"],
        skipped
    );
    let doctor = json(root.path(), &["doctor", "--format", "json"])?;
    assert_eq!(&doctor["skippedItems"], skipped);
    assert_eq!(doctor["fresh"], true);
    assert_eq!(doctor["complete"], false);
    assert_eq!(doctor["skippedItemCount"], 1);
    assert!(doctor["checks"].as_array().is_some_and(|checks| {
        checks
            .iter()
            .any(|check| check["id"] == "project-index" && check["status"] == "warn")
    }));
    fs::write(
        root.path().join("fields.ts"),
        "export function valid(): void {}\n",
    )?;
    json(root.path(), &["index", "--format", "json"])?;
    let repaired = json(root.path(), &["status", "--format", "json"])?;
    assert_eq!(repaired["project"]["complete"], true);
    assert_eq!(repaired["project"]["skipped_item_count"], 0);
    Ok(())
}

#[test]
fn invalid_reference_names_are_reported_even_when_their_owner_is_rejected() -> TestResult {
    let root = tempfile::tempdir()?;
    let long_type = "T".repeat(65_537);
    fs::write(
        root.path().join("fields.ts"),
        format!(
            "export function retained(): void {{}}\nexport function bounded(value: {long_type}): void {{\n    db.sql('SELECT n FROM \" \"');\n}}\n"
        ),
    )?;
    let report = json(root.path(), &["index", "--format", "json"])?;
    assert_eq!(report["published"], true);
    let skipped = &report["skipped_items"];
    let items = skipped["items"].as_array().ok_or("missing skipped items")?;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0]["field"], "signature");
    assert_eq!(items[0]["line"], 2);
    assert_eq!(items[1]["field"], "reference_name");
    assert_eq!(items[1]["line"], 3);
    assert_eq!(items[1]["column"], 26);
    assert_eq!(items[1]["symbol_kind"], "function");
    assert_eq!(items[1]["value"], " ");
    assert_eq!(skipped["omitted"], 0);
    Ok(())
}

#[test]
fn rocksdb_is_default_and_a_legacy_marker_cannot_select_postgresql() -> TestResult {
    let project = project()?;
    let root = project.path();
    let indexed = json(root, &["index", "--format", "json"])?;
    assert!(indexed["generation_id"].is_string());
    assert_eq!(indexed["live_source"], "matched");
    assert!(!root.join(".codevetra/config.json").exists());
    fs::write(
        root.join(".codevetra/config.json"),
        r#"{"storageBackend":"postgresql","custom":{"preserve":true}}"#,
    )?;
    assert_eq!(json(root, &["status", "--json"])?["storage"], "rocksdb");
    assert!(!cli(root, &["db", "start"])?.status.success());
    let migrated = json(
        root,
        &["db", "migrate", "--to", "rocksdb", "--format", "json"],
    )?;
    assert_eq!(migrated["storage"], "rocksdb");
    let config: Value = serde_json::from_slice(&fs::read(root.join(".codevetra/config.json"))?)?;
    assert_eq!(config["storageBackend"], "rocksdb");
    assert_eq!(config["custom"]["preserve"], true);
    Ok(())
}

#[test]
fn native_index_tracks_oversized_files_without_extracting_them() -> TestResult {
    let project = project()?;
    let root = project.path();
    fs::create_dir(root.join(".codevetra"))?;
    fs::write(
        root.join(".codevetra/config.json"),
        r#"{"maxFileSize":1024}"#,
    )?;
    fs::write(root.join("src/oversized.rs"), "// oversized\n".repeat(512))?;
    let indexed = json(root, &["index", "--format", "json"])?;
    assert_eq!(indexed["live_source"], "matched");
    assert_eq!(indexed["native"]["files"], 3);
    assert_eq!(
        json(root, &["index", "--format", "json"])?["published"],
        false
    );
    fs::write(root.join("src/oversized.rs"), "// larger\n".repeat(1024))?;
    assert_eq!(
        json(root, &["status", "--json"])?["project"]["fresh"],
        false
    );
    assert_eq!(
        json(root, &["index", "--format", "json"])?["live_source"],
        "matched"
    );
    Ok(())
}

#[test]
fn installer_initializes_native_graph_without_a_postgresql_service() -> TestResult {
    let project = project()?;
    let root = project.path();
    let output = Command::new(env!("CARGO_BIN_EXE_codevetra"))
        .args([
            "install",
            "--yes",
            "--target",
            "codex",
            "--location",
            "local",
            "--no-hooks",
        ])
        .current_dir(root)
        .env_remove("CODEVETRA_DATABASE_URL")
        .env("DOCKER_HOST", "unix:///codevetra-rocks-cli-no-docker.sock")
        .output()?;
    assert!(
        output.status.success(),
        "native install failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(json(root, &["status", "--json"])?["storage"], "rocksdb");
    assert_eq!(json(root, &["status", "--json"])?["project"]["fresh"], true);
    let host = fs::read_to_string(root.join(".codex/config.toml"))?;
    assert!(!host.contains("managed-database-port"));
    assert!(
        cli(root, &["llm", "install", "--no-models"])?
            .status
            .success()
    );
    let failure = cli(
        root,
        &[
            "llm",
            "install",
            "--no-models",
            "--database-url",
            "invalid-retired-database",
        ],
    )?;
    assert!(!failure.status.success());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("unexpected argument"));
    Ok(())
}

#[test]
fn migrated_cli_reopens_current_graph_rejects_stale_and_replaces_cross_file_calls() -> TestResult {
    let project = project()?;
    let root = project.path();
    let migration = json(
        root,
        &["db", "migrate", "--to", "rocksdb", "--format", "json"],
    )?;
    assert_eq!(migration["completed"], true);
    assert_eq!(migration["storage"], "rocksdb");
    let status = json(root, &["status", "--json"])?;
    assert_eq!(status["storage"], "rocksdb");
    assert_eq!(status["project"]["fresh"], true);
    let original_generation = status["project"]["snapshot"]["current"]["generation_id"].clone();
    let caller = json(
        root,
        &["find", "caller", "--by", "name", "--format", "json"],
    )?;
    let symbol = caller["evidence"]["rows"][0]["id"]
        .as_str()
        .ok_or("caller missing")?;
    let graph = json(root, &["graph", symbol, "--direction", "callees"])?;
    let nodes = graph["evidence"]["graph"]["nodes"]
        .as_array()
        .ok_or("graph nodes missing")?;
    assert_eq!(
        nodes.iter().filter(|node| node["depth"] == 1).count(),
        1,
        "{graph}"
    );
    let noop = json(root, &["index", "--format", "json"])?;
    assert_eq!(noop["published"], false);
    assert_eq!(noop["generation_id"], original_generation);
    fs::write(root.join("src/provider.rs"), "pub fn replacement() {}\n")?;
    assert_eq!(
        json(root, &["status", "--json"])?["project"]["fresh"],
        false
    );
    assert!(
        !cli(
            root,
            &["find", "target", "--by", "name", "--format", "json"]
        )?
        .status
        .success()
    );
    let stale = json(
        root,
        &[
            "find",
            "target",
            "--by",
            "name",
            "--allow-stale",
            "--format",
            "json",
        ],
    )?;
    assert_eq!(stale["freshness"], "stale");
    assert_eq!(
        stale["evidence"]["rows"]
            .as_array()
            .ok_or("stale results missing")?
            .len(),
        1
    );
    let updated = json(root, &["index", "--format", "json"])?;
    assert_eq!(updated["live_source"], "matched");
    assert_ne!(updated["generation_id"], original_generation);
    let removed = json(
        root,
        &["find", "target", "--by", "name", "--format", "json"],
    )?;
    assert_eq!(
        removed["evidence"]["rows"]
            .as_array()
            .ok_or("removed results missing")?
            .len(),
        0
    );
    let graph = json(root, &["graph", symbol, "--direction", "callees"])?;
    let nodes = graph["evidence"]["graph"]["nodes"]
        .as_array()
        .ok_or("updated graph nodes missing")?;
    assert_eq!(
        nodes.iter().filter(|node| node["depth"] == 1).count(),
        0,
        "{graph}"
    );
    verify_native_retrieval(root)
}

fn verify_native_retrieval(root: &Path) -> TestResult {
    let lexical = json(
        root,
        &["find", "replacement", "--by", "bm25", "--format", "json"],
    )?;
    assert!(
        lexical["evidence"]
            .as_array()
            .ok_or("lexical hits missing")?
            .iter()
            .any(|hit| hit["qualified_name"] == "replacement"),
        "the native BM25 response omitted the newly published function: {lexical}"
    );
    assert_eq!(lexical["freshness"], "current");
    let context = json(
        root,
        &["context", "replacement function", "--format", "json"],
    )?;
    assert_eq!(context["freshness"], "current");
    let hybrid = json(
        root,
        &["find", "replacement", "--by", "hybrid", "--format", "json"],
    )?;
    assert_eq!(hybrid["freshness"], "current");
    assert_eq!(
        json(root, &["doctor", "--json"])?["capabilitiesReady"],
        true
    );
    Ok(())
}

#[test]
fn failed_native_migration_preserves_original_backend_and_unrelated_config() -> TestResult {
    let project = project()?;
    let root = project.path();
    fs::create_dir(root.join(".codevetra"))?;
    fs::write(
        root.join(".codevetra/config.json"),
        r#"{"maxFileSize":0,"custom":{"preserve":true}}"#,
    )?;
    let output = cli(
        root,
        &["db", "migrate", "--to", "rocksdb", "--format", "json"],
    )?;
    assert!(!output.status.success());
    let config: Value = serde_json::from_slice(&fs::read(root.join(".codevetra/config.json"))?)?;
    assert_eq!(config["custom"]["preserve"], true);
    assert!(config.get("storageBackend").is_none());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(root.to_string_lossy().as_ref()));
    Ok(())
}

#[test]
fn biomarker_cli_labels_historical_evidence_after_reopening_the_project() -> TestResult {
    let project = project()?;
    let root = project.path();
    let file = root.join("src/engine.ts");
    fs::write(
        &file,
        "export function previous(input: string) { return eval(input); }",
    )?;
    json(root, &["index", "--format", "json"])?;
    let original = json(root, &["status", "--json"])?;
    let generation = &original["project"]["snapshot"]["current"]["generation_id"];
    json(
        root,
        &[
            "admin",
            "biomarkers-refresh",
            "--no-dry-run",
            "--confirm",
            "--format",
            "json",
        ],
    )?;
    fs::write(&file, "export function replacement() { return 0; }")?;
    json(root, &["index", "--format", "json"])?;
    let status = json(root, &["status", "--json"])?;
    assert_eq!(
        status["featureReadiness"]["biomarkers"]["generationId"],
        *generation
    );
    assert_eq!(status["featureReadiness"]["biomarkers"]["stale"], true);
    let symbol = json(
        root,
        &[
            "biomarkers",
            "--mode",
            "symbol",
            "--symbol",
            "previous",
            "--format",
            "json",
        ],
    )?;
    assert_eq!(symbol["freshness"], "stale");
    assert_eq!(
        symbol["evidence"]["findings"][0]["qualifiedName"],
        "previous"
    );
    assert_eq!(
        symbol["evidence"]["projectLayerAnalysis"]["state"],
        "not_included"
    );
    let totals = json(root, &["biomarkers", "--mode", "stats", "--format", "json"])?;
    assert_eq!(totals["evidence"]["stats"]["state"], "stale");
    assert!(
        totals["evidence"]["nextAction"]
            .as_str()
            .is_some_and(|command| command.contains("--project-path"))
    );
    assert_eq!(
        totals["evidence"]["nextAction"],
        totals["evidence"]["stats"]["nextAction"]
    );
    let text = cli(root, &["biomarkers", "--low-tokens"])?;
    assert!(text.status.success());
    let rendered = String::from_utf8(text.stdout)?;
    assert!(rendered.contains("STALE biomarkers"));
    assert!(rendered.contains("src/engine.ts"));
    assert!(rendered.contains(generation.as_str().ok_or("generation missing")?));
    Ok(())
}

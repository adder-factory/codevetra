//! A linked Git worktree reads the main checkout's index and its own live changes.

use super::{TestResult, cli, json, project};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git(directory: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Example",
            "-c",
            "user.email=example@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(arguments)
        .output()?;
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// An indexed main checkout and a linked worktree next to it.
struct Checkouts {
    root: tempfile::TempDir,
}

impl Checkouts {
    fn new() -> Result<Self, Box<dyn Error>> {
        let checkouts = Self::unindexed(&[])?;
        json(&checkouts.main(), &["index", "--format", "json"])?;
        Ok(checkouts)
    }

    /// The same checkouts before anything is indexed, with more committed files.
    fn unindexed(committed: &[(&str, &str)]) -> Result<Self, Box<dyn Error>> {
        let checkouts = Self { root: project()? };
        let main = checkouts.main();
        fs::create_dir(&main)?;
        for entry in ["Cargo.toml", "src"] {
            fs::rename(checkouts.root.path().join(entry), main.join(entry))?;
        }
        for (path, text) in committed {
            let path = main.join(path);
            fs::create_dir_all(path.parent().ok_or("committed file directory")?)?;
            fs::write(path, text)?;
        }
        git(&main, &["init", "--quiet"])?;
        git(&main, &["add", "."])?;
        git(&main, &["commit", "--quiet", "-m", "fixture"])?;
        let worktree = checkouts.worktree();
        let path = worktree.to_str().ok_or("worktree path")?;
        git(
            &main,
            &["worktree", "add", "--quiet", "-b", "topic", path, "HEAD"],
        )?;
        Ok(checkouts)
    }

    fn main(&self) -> PathBuf {
        self.root.path().join("app")
    }

    fn worktree(&self) -> PathBuf {
        self.root.path().join("topic")
    }

    /// Commit an edit and leave a new file untracked, as an agent's work in progress.
    fn change_worktree(&self) -> TestResult {
        let worktree = self.worktree();
        fs::write(
            worktree.join("src/lib.rs"),
            "mod added; mod provider;\npub fn caller() { provider::target(); edited_helper(); }\nfn edited_helper() {}\n",
        )?;
        git(&worktree, &["commit", "--quiet", "-am", "edit"])?;
        fs::write(
            worktree.join("src/added.rs"),
            "pub fn overlay_only() { crate::provider::target(); }\n",
        )?;
        Ok(())
    }
}

/// Every file below `root` with its content, to prove that a command wrote nothing.
fn contents(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.clone(), fs::read(&path)?);
            }
        }
    }
    Ok(files)
}

fn file_state<'a>(report: &'a Value, path: &str) -> Option<&'a str> {
    report["worktreeOverlay"]["files"]
        .as_array()?
        .iter()
        .find(|file| file["path"] == path)?["state"]
        .as_str()
}

fn names<'a>(report: &'a Value, pointer: &str) -> Vec<&'a str> {
    report["worktreeOverlay"]["evidence"]
        .pointer(pointer)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row["name"].as_str())
        .collect()
}

#[test]
fn a_linked_worktree_answers_from_the_main_index_and_its_own_live_files() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let (main, worktree) = (checkouts.main(), checkouts.worktree());
    let before = contents(&worktree)?;
    let indexed = json(&main, &["status", "--format", "json"])?;
    assert!(indexed.get("worktreeOverlay").is_none());

    let status = json(&worktree, &["status", "--format", "json"])?;
    let overlay = &status["worktreeOverlay"];
    assert_eq!(overlay["state"], "live", "{overlay}");
    assert_eq!(
        overlay["index"]["generationId"],
        indexed["project"]["snapshot"]["current"]["generation_id"]
    );
    assert_eq!(overlay["relation"]["kind"], "linked_worktree");
    assert_eq!(
        overlay["relation"]["worktree"].as_str(),
        worktree.canonicalize()?.to_str()
    );
    assert_eq!(
        overlay["relation"]["indexedCheckout"].as_str(),
        main.canonicalize()?.to_str()
    );
    assert_eq!(
        overlay["relation"]["comparedWithCommit"],
        git(&main, &["rev-parse", "HEAD"])?
    );
    assert_eq!(
        overlay["relation"]["indexedCommit"],
        overlay["relation"]["comparedWithCommit"]
    );
    assert_eq!(overlay["differencesComplete"], true);
    assert!(overlay.get("uncertainty").is_none());
    assert_eq!(
        overlay["relation"]["worktreeCommit"],
        git(&worktree, &["rev-parse", "HEAD"])?
    );
    assert_eq!(file_state(&status, "src/lib.rs"), Some("fresh"));
    assert_eq!(file_state(&status, "src/added.rs"), Some("fresh"));
    assert_eq!(file_state(&status, "src/provider.rs"), None);

    let added = json(&worktree.join("src"), &["node", "overlay_only"])?;
    assert_eq!(names(&added, "/symbols"), ["overlay_only"], "{added}");
    let found = json(
        &worktree,
        &["find", "edited_helper", "--by", "name", "--format", "json"],
    )?;
    assert_eq!(names(&found, "/symbols"), ["edited_helper"], "{found}");
    let callers = json(&worktree, &["graph", "target", "--direction", "callers"])?;
    let references = callers["worktreeOverlay"]["evidence"]["references"]
        .as_array()
        .ok_or("overlay references")?;
    let mut sources = references
        .iter()
        .filter(|row| row["evidence"] == "overlay")
        .filter_map(|row| row["from"]["name"].as_str())
        .collect::<Vec<_>>();
    sources.sort_unstable();
    sources.dedup();
    assert_eq!(sources, ["caller", "overlay_only"], "{callers}");

    let text = cli(&worktree, &["status"])?;
    let text = String::from_utf8(text.stdout)?;
    assert!(
        text.contains("Linked worktree") && text.contains("[fresh] src/added.rs"),
        "{text}"
    );
    assert_eq!(contents(&worktree)?, before);
    Ok(())
}

/// Each reported test as its path, its name and the changed declaration it calls.
fn affected_tests(report: &Value) -> Vec<(&str, &str, &str)> {
    fn text<'a>(row: &'a Value, pointer: &str) -> &'a str {
        row.pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
    report["worktreeOverlay"]["affectedTests"]["tests"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            assert_eq!(row["evidence"], "overlay", "{row}");
            (
                text(row, "/path"),
                text(row, "/name"),
                text(row, "/calls/name"),
            )
        })
        .collect()
}

#[test]
fn affected_finds_the_worktree_test_that_calls_a_new_file() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let worktree = checkouts.worktree();
    fs::create_dir(worktree.join("tests"))?;
    fs::write(
        worktree.join("tests/overlay.rs"),
        "#[test]\nfn covers_the_new_file() { native_cli_probe::added::overlay_only(); }\n",
    )?;
    fs::write(worktree.join("src/alone.rs"), "pub fn untested() {}\n")?;

    let covered = json(&worktree, &["affected", "src/added.rs"])?;
    assert_eq!(covered["indexed"]["state"], "not_found", "{covered}");
    assert_eq!(
        affected_tests(&covered),
        [("tests/overlay.rs", "covers_the_new_file", "overlay_only")],
        "{covered}"
    );
    assert_eq!(
        covered["worktreeOverlay"]["affectedTests"]["state"],
        "direct"
    );

    let untested = json(&worktree, &["affected", "src/alone.rs"])?;
    let tests = &untested["worktreeOverlay"]["affectedTests"];
    assert_eq!(tests["state"], "abstained", "{untested}");
    assert_eq!(
        tests["withoutEvidence"],
        serde_json::json!([{"path": "src/alone.rs", "reason": "no_direct_test"}])
    );
    assert_eq!(tests["tests"], serde_json::json!([]));

    let filtered = json(
        &worktree,
        &["affected", "src/added.rs", "--filter", "e2e/**"],
    )?;
    assert!(affected_tests(&filtered).is_empty(), "{filtered}");

    // Without a file the call is about every change, including the test itself.
    let every = json(&worktree, &["affected"])?;
    assert!(
        affected_tests(&every).contains(&("tests/overlay.rs", "covers_the_new_file", "")),
        "{every}"
    );
    let without = every["worktreeOverlay"]["affectedTests"]["withoutEvidence"].to_string();
    assert!(
        without.contains("src/alone.rs") && !without.contains("src/added.rs"),
        "{every}"
    );
    Ok(())
}

#[test]
fn review_starts_from_the_worktree_changes() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let worktree = checkouts.worktree();
    let review = json(&worktree, &["review", "context"])?;
    for symbol in ["overlay_only", "edited_helper"] {
        assert!(names(&review, "/symbols").contains(&symbol), "{review}");
    }
    assert!(!worktree.join(".codevetra").exists());
    Ok(())
}

#[test]
fn an_explicit_overlay_path_must_be_a_worktree_of_the_same_repository() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let main = checkouts.main();
    let worktree = checkouts.worktree();
    let found = json(
        &main,
        &[
            "find",
            "overlay_only",
            "--by",
            "name",
            "--format",
            "json",
            "--overlay-path",
            worktree.to_str().ok_or("worktree path")?,
        ],
    )?;
    assert_eq!(names(&found, "/symbols"), ["overlay_only"], "{found}");

    let foreign = Checkouts::new()?;
    for path in [foreign.worktree(), main.clone()] {
        let refused = cli(
            &main,
            &[
                "status",
                "--format",
                "json",
                "--overlay-path",
                path.to_str().ok_or("foreign path")?,
            ],
        )?;
        assert!(!refused.status.success());
        let output = [refused.stdout, refused.stderr].concat();
        assert!(
            String::from_utf8_lossy(&output).contains("linked Git worktree of this project"),
            "{}",
            String::from_utf8_lossy(&output)
        );
    }
    Ok(())
}

#[test]
fn a_linked_worktree_never_changes_the_index_or_starts_a_watcher() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let worktree = checkouts.worktree();
    let before = contents(&worktree)?;
    for arguments in [
        &["watch"][..],
        &["embed"],
        &["db", "prune", "--confirm", "prune-old-generations"],
        &["admin", "sync"],
        &["admin", "biomarkers-refresh", "--no-dry-run", "--confirm"],
    ] {
        let refused = cli(&worktree, arguments)?;
        let diagnostic = String::from_utf8_lossy(&refused.stderr);
        assert_eq!(
            refused.status.code(),
            Some(1),
            "{arguments:?}: {diagnostic}"
        );
        assert!(
            diagnostic.contains("main checkout"),
            "{arguments:?}: {diagnostic}"
        );
    }
    // Shared Git hooks run this in every worktree, so it must neither fail nor index.
    let skipped = cli(&worktree, &["sync-if-dirty"])?;
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert_eq!(contents(&worktree)?, before);
    Ok(())
}

#[test]
fn a_worktree_without_any_index_is_refused_and_left_unchanged() -> TestResult {
    // A committed configuration is not an index and must not count as one.
    for committed in [&[][..], &[(".codevetra/config.json", "{}")]] {
        let checkouts = Checkouts::unindexed(committed)?;
        let worktree = checkouts.worktree();
        let (before, main_before) = (contents(&worktree)?, contents(&checkouts.main())?);
        for arguments in [
            &["status"][..],
            &["biomarkers", "--mode", "stats"],
            &["admin", "biomarkers-refresh", "--no-dry-run", "--confirm"],
            &["find", "target", "--by", "name"],
            &["serve", "--mcp"],
            &["watch"],
            &["sync-if-dirty"],
            &["embed"],
        ] {
            let refused = cli(&worktree, arguments)?;
            let diagnostic = String::from_utf8_lossy(&refused.stderr);
            assert_eq!(
                refused.status.code(),
                Some(3),
                "{arguments:?}: {diagnostic}"
            );
            assert!(
                diagnostic.contains("in the main checkout")
                    && diagnostic.contains("codevetra index"),
                "{arguments:?}: {diagnostic}"
            );
        }
        assert_eq!(contents(&worktree)?, before);
        assert_eq!(contents(&checkouts.main())?, main_before);

        json(&worktree, &["index", "--format", "json"])?;
        assert!(worktree.join(".codevetra/data").is_dir());
        json(&worktree, &["status", "--format", "json"])?;
    }
    Ok(())
}

#[test]
fn a_reply_states_when_the_indexed_commit_is_unknown() -> TestResult {
    let root = project()?;
    let main = root.path();
    json(main, &["index", "--format", "json"])?;
    git(main, &["init", "--quiet"])?;
    git(main, &["add", "Cargo.toml", "src"])?;
    git(main, &["commit", "--quiet", "-m", "fixture"])?;
    let parent = tempfile::tempdir()?;
    let worktree = parent.path().join("topic");
    let path = worktree.to_str().ok_or("worktree path")?;
    git(
        main,
        &["worktree", "add", "--quiet", "-b", "topic", path, "HEAD"],
    )?;
    let find = ["find", "target", "--by", "name", "--format", "json"];
    let uncertain = json(&worktree, &find)?;
    let overlay = &uncertain["worktreeOverlay"];
    assert_eq!(overlay["differencesComplete"], false, "{overlay}");
    assert_eq!(overlay["uncertainty"], "indexed_commit_unknown");
    assert_eq!(overlay["relation"]["indexedCommit"], Value::Null);
    assert_eq!(uncertain["scope"]["markingIncomplete"], true);

    json(main, &["index", "--format", "json"])?;
    let known = json(&worktree, &find)?;
    assert_eq!(known["worktreeOverlay"]["differencesComplete"], true);
    assert!(known["scope"].get("markingIncomplete").is_none(), "{known}");
    Ok(())
}

/// Files at the project root have no directory that could stand for them.
#[test]
fn changes_over_the_scope_limit_are_marked_as_incomplete() -> TestResult {
    const MAXIMUM_ENTRIES: u64 = 2_000;
    let checkouts = Checkouts::new()?;
    let worktree = checkouts.worktree();
    for index in 0..=MAXIMUM_ENTRIES {
        fs::write(worktree.join(format!("generated_{index}.rs")), "")?;
    }
    let found = json(
        &worktree,
        &["find", "caller", "--by", "name", "--format", "json"],
    )?;
    assert_eq!(found["scope"]["changedPathCount"], MAXIMUM_ENTRIES);
    assert_eq!(found["scope"]["markingIncomplete"], true);
    assert_eq!(found["worktreeOverlay"]["state"], "scope_only");
    Ok(())
}

#[test]
fn a_worktree_over_the_file_bound_is_only_marked() -> TestResult {
    let checkouts = Checkouts::new()?;
    checkouts.change_worktree()?;
    let worktree = checkouts.worktree();
    for index in 0..=codevetra_agent::WORKTREE_OVERLAY_MAXIMUM_FILES {
        fs::write(
            worktree.join(format!("src/generated_{index}.rs")),
            format!("pub fn generated_{index}() {{}}\n"),
        )?;
    }
    let found = json(
        &worktree,
        &["find", "caller", "--by", "name", "--format", "json"],
    )?;
    let overlay = &found["worktreeOverlay"];
    assert_eq!(overlay["state"], "scope_only", "{overlay}");
    assert_eq!(overlay["limit"], "file_limit");
    assert_eq!(overlay["filesTruncated"], true);
    assert!(overlay.get("evidence").is_none());
    let row = &found["evidence"]["rows"][0];
    assert_eq!(row["path"], "src/lib.rs", "{found}");
    assert_eq!(row["scope"], "changed");
    assert!(
        found["scope"]["changedPathCount"]
            .as_u64()
            .is_some_and(|count| count > 200)
    );
    assert!(!worktree.join(".codevetra").exists());
    Ok(())
}

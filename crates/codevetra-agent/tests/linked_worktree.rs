//! A linked worktree is compared with the index and parsed within explicit bounds.

mod dependency_ownership;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

use codevetra_agent::{
    GitChangeKind, IndexOptions, ProjectCancellation, ProjectRuntime, WorkingTreeOverlayRequest,
    WorktreeFileState, WorktreeOverlay, WorktreeOverlayError, WorktreeOverlayLimits,
    WorktreeOverlayState,
};
use codevetra_config::{LinkedWorktree, linked_worktree_of};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn git(directory: &Path, arguments: &[&str]) -> TestResult<String> {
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
    assert!(output.status.success(), "git {arguments:?}");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// Index a checkout that has an uncommitted edit, then change a worktree of it.
async fn fixture(root: &Path) -> TestResult<(ProjectRuntime, LinkedWorktree)> {
    let root = root.canonicalize()?;
    let (main, worktree) = (root.join("app"), root.join("topic"));
    std::fs::create_dir(&main)?;
    for (path, text) in [
        ("edited.rs", "pub fn edited() {}\n"),
        ("removed.rs", "pub fn removed() {}\n"),
        ("shared.rs", "pub fn shared() {}\n"),
        ("checkout.rs", "pub fn checkout() {}\n"),
    ] {
        std::fs::write(main.join(path), text)?;
    }
    git(&main, &["init", "--quiet"])?;
    git(&main, &["add", "."])?;
    git(&main, &["commit", "--quiet", "-m", "fixture"])?;
    let path = worktree.to_str().ok_or("worktree path")?;
    git(
        &main,
        &["worktree", "add", "--quiet", "-b", "topic", path, "HEAD"],
    )?;
    let shared = "pub fn shared() {}\npub fn in_both() {}\n";
    std::fs::write(main.join("shared.rs"), shared)?;
    std::fs::write(main.join("checkout.rs"), "pub fn only_in_checkout() {}\n")?;
    std::fs::write(worktree.join("shared.rs"), shared)?;
    std::fs::write(worktree.join("edited.rs"), "pub fn edited_again() {}\n")?;
    std::fs::write(worktree.join("added.rs"), "pub fn added() { edited(); }\n")?;
    std::fs::write(worktree.join("image.bin"), [0_u8, 159, 146, 150])?;
    std::fs::remove_file(worktree.join("removed.rs"))?;
    let runtime = ProjectRuntime::open(&main).await?;
    runtime
        .index(IndexOptions::default().with_history_refresh(false))
        .await?;
    let linked = linked_worktree_of(&main, &worktree).ok_or("worktree is not linked")?;
    Ok((runtime, linked))
}

async fn read(
    runtime: &ProjectRuntime,
    linked: &LinkedWorktree,
    limits: WorktreeOverlayLimits,
) -> Result<WorktreeOverlay, WorktreeOverlayError> {
    runtime
        .linked_worktree_overlay(linked, limits, ProjectCancellation::new())
        .await
}

fn paths(paths: &[codevetra_domain::NormalizedPath]) -> Vec<&str> {
    paths
        .iter()
        .map(codevetra_domain::NormalizedPath::as_str)
        .collect()
}

fn states(overlay: &WorktreeOverlay) -> BTreeMap<&str, (GitChangeKind, WorktreeFileState)> {
    overlay
        .files
        .iter()
        .map(|file| (file.path.as_str(), (file.change, file.state)))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_changed_file_reports_its_own_freshness() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let overlay = runtime
        .linked_worktree_overlay(
            &linked,
            WorktreeOverlayLimits::default(),
            ProjectCancellation::new(),
        )
        .await?;
    assert_eq!(overlay.state, WorktreeOverlayState::Live);
    assert_eq!(
        states(&overlay),
        BTreeMap::from([
            (
                "added.rs",
                (GitChangeKind::Untracked, WorktreeFileState::Fresh)
            ),
            (
                "edited.rs",
                (GitChangeKind::Modified, WorktreeFileState::Fresh)
            ),
            (
                "image.bin",
                (GitChangeKind::Untracked, WorktreeFileState::NotIndexed)
            ),
            (
                "removed.rs",
                (GitChangeKind::Deleted, WorktreeFileState::Deleted)
            ),
            (
                "shared.rs",
                (GitChangeKind::Modified, WorktreeFileState::SameAsIndex)
            ),
        ])
    );
    let added = overlay
        .files
        .iter()
        .find(|file| file.path.as_str() == "added.rs")
        .and_then(|file| file.source.as_ref())
        .ok_or("added file was not parsed")?;
    assert_eq!(added.extracted.symbols[0].name, "added");
    assert!(
        added
            .extracted
            .references
            .iter()
            .any(|reference| reference.name == "edited")
    );
    assert_eq!(paths(&overlay.checkout_only), ["checkout.rs"]);
    assert!(overlay.listed && overlay.differences_complete);
    assert!(!linked.worktree.join(".codevetra").exists());
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_over_any_bound_keeps_only_the_changed_paths() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let limits = WorktreeOverlayLimits::default();
    for (limits, expected) in [
        (
            WorktreeOverlayLimits {
                maximum_files: 4,
                ..limits
            },
            WorktreeOverlayState::FileLimit,
        ),
        (
            WorktreeOverlayLimits {
                // The two files that differ from the index fit. `shared.rs`, which the
                // index already holds, has to be read to find that out.
                maximum_source_bytes: 60,
                ..limits
            },
            WorktreeOverlayState::ByteLimit,
        ),
    ] {
        let overlay = runtime
            .linked_worktree_overlay(&linked, limits, ProjectCancellation::new())
            .await?;
        assert_eq!(overlay.state, expected);
        assert_eq!(overlay.files.len(), 5);
        assert!(overlay.listed);
        assert!(overlay.files.iter().all(|file| {
            file.source.is_none()
                && file.content_hash.is_none()
                && matches!(
                    file.state,
                    WorktreeFileState::NotRead | WorktreeFileState::Deleted
                )
        }));
    }
    let cancellation = ProjectCancellation::new();
    cancellation.cancel();
    assert!(matches!(
        runtime
            .linked_worktree_overlay(&linked, limits, cancellation)
            .await,
        Err(WorktreeOverlayError::Cancelled)
    ));
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_without_time_for_git_says_that_no_change_is_listed() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let limits = WorktreeOverlayLimits {
        maximum_duration: Duration::ZERO,
        ..WorktreeOverlayLimits::default()
    };
    let overlay = read(&runtime, &linked, limits).await?;
    assert_eq!(overlay.state, WorktreeOverlayState::TimeLimit);
    assert!(overlay.files.is_empty() && overlay.checkout_only.is_empty());
    assert!(!overlay.listed && !overlay.differences_complete);
    assert!(overlay.base_commit.is_none());
    runtime.close().await?;
    Ok(())
}

/// A path that no project can hold makes the listing unusable, like a listing over the
/// output limit does. The request still gets an answer that says so.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_that_cannot_be_used_does_not_fail_the_request() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    std::fs::write(
        linked.worktree.join("C:outside.rs"),
        "pub fn outside() {}\n",
    )?;
    let overlay = read(&runtime, &linked, WorktreeOverlayLimits::default()).await?;
    assert_eq!(overlay.state, WorktreeOverlayState::ListingUnavailable);
    assert!(!overlay.listed && !overlay.differences_complete);
    assert!(overlay.files.is_empty());
    assert!(overlay.indexed_commit.is_some() && overlay.worktree_commit.is_some());
    runtime.close().await?;
    Ok(())
}

/// The size comes from the directory entry, so a file over the bound is never opened.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_over_the_byte_bound_is_not_opened() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let large = linked.worktree.join("large.rs");
    std::fs::write(&large, "// filler\n".repeat(100))?;
    std::fs::set_permissions(&large, std::fs::Permissions::from_mode(0o000))?;
    let limits = WorktreeOverlayLimits {
        maximum_source_bytes: 500,
        ..WorktreeOverlayLimits::default()
    };
    let overlay = read(&runtime, &linked, limits).await?;
    assert_eq!(overlay.state, WorktreeOverlayState::ByteLimit);
    runtime.close().await?;
    Ok(())
}

/// The main checkout can move on, or back, without the index. The comparison describes
/// the indexed sources, not what the main checkout holds now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_comparison_starts_at_the_commit_the_index_was_built_from() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let main = linked.project.clone();
    let branched = git(&main, &["rev-parse", "HEAD"])?;
    std::fs::write(main.join("edited.rs"), "pub fn edited_in_checkout() {}\n")?;
    git(&main, &["commit", "--quiet", "-am", "checkout"])?;
    let indexed = git(&main, &["rev-parse", "HEAD"])?;
    std::fs::write(main.join("removed.rs"), "pub fn uncommitted() {}\n")?;
    runtime
        .index(IndexOptions::default().with_history_refresh(false))
        .await?;
    // Both checkouts now hold the same commit, and the uncommitted edit is gone.
    git(
        &main,
        &["checkout", "--quiet", "--force", "--detach", &branched],
    )?;
    let clean = root.path().canonicalize()?.join("clean");
    let path = clean.to_str().ok_or("clean worktree path")?;
    git(
        &main,
        &["worktree", "add", "--quiet", "--detach", path, &branched],
    )?;
    let linked = linked_worktree_of(&main, &clean).ok_or("worktree is not linked")?;

    let overlay = read(&runtime, &linked, WorktreeOverlayLimits::default()).await?;
    assert_eq!(overlay.indexed_commit.as_deref(), Some(indexed.as_str()));
    assert_eq!(overlay.base_commit.as_deref(), Some(branched.as_str()));
    assert!(overlay.files.is_empty() && overlay.differences_complete);
    assert_eq!(
        paths(&overlay.checkout_only),
        ["checkout.rs", "edited.rs", "removed.rs", "shared.rs"]
    );
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_without_a_known_commit_leaves_the_comparison_uncertain() -> TestResult {
    let root = tempfile::tempdir()?;
    let parent = root.path().canonicalize()?;
    let (main, worktree) = (parent.join("app"), parent.join("topic"));
    std::fs::create_dir(&main)?;
    std::fs::write(main.join("lib.rs"), "pub fn entry() {}\n")?;
    let runtime = ProjectRuntime::open(&main).await?;
    let index = async || {
        runtime
            .index(IndexOptions::default().with_history_refresh(false))
            .await
    };
    index().await?;
    git(&main, &["init", "--quiet"])?;
    git(&main, &["add", "lib.rs"])?;
    git(&main, &["commit", "--quiet", "-m", "fixture"])?;
    let path = worktree.to_str().ok_or("worktree path")?;
    git(
        &main,
        &["worktree", "add", "--quiet", "-b", "topic", path, "HEAD"],
    )?;
    std::fs::write(worktree.join("added.rs"), "pub fn added() {}\n")?;
    let linked = linked_worktree_of(&main, &worktree).ok_or("worktree is not linked")?;

    let uncertain = read(&runtime, &linked, WorktreeOverlayLimits::default()).await?;
    assert_eq!(uncertain.indexed_commit, None);
    assert_eq!(uncertain.base_commit, uncertain.worktree_commit);
    assert!(uncertain.listed && !uncertain.differences_complete);
    assert_eq!(uncertain.state, WorktreeOverlayState::Live);
    assert_eq!(uncertain.files.len(), 1);

    // The next index records the commit, even when no source changed.
    index().await?;
    let known = read(&runtime, &linked, WorktreeOverlayLimits::default()).await?;
    assert!(known.indexed_commit.is_some() && known.differences_complete);
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_context_reuses_the_files_this_request_has_read() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let added = linked.worktree.join("added.rs");
    std::fs::write(&added, "pub fn captured_marker() {}\n")?;
    let overlay = read(&runtime, &linked, WorktreeOverlayLimits::default()).await?;
    std::fs::write(&added, "pub fn later_marker() {}\n")?;
    let live = runtime
        .with_change_checkout(&linked, Arc::new(overlay))
        .working_tree_overlay(WorkingTreeOverlayRequest::new(
            "captured_marker later_marker",
            ProjectCancellation::new(),
        ))
        .await?;
    let live = serde_json::to_string(&live)?;
    assert!(
        live.contains("captured_marker()") && !live.contains("later_marker()"),
        "{live}"
    );
    runtime.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_reports_both_names_and_an_unchanged_worktree_reports_none() -> TestResult {
    let root = tempfile::tempdir()?;
    let (runtime, linked) = fixture(root.path()).await?;
    let clean: PathBuf = root.path().canonicalize()?.join("clean");
    let path = clean.to_str().ok_or("clean worktree path")?;
    git(
        &linked.project,
        &["worktree", "add", "--quiet", "-b", "clean", path, "HEAD"],
    )?;
    let linked = linked_worktree_of(&linked.project, &clean).ok_or("worktree is not linked")?;
    let overlay = async || {
        runtime
            .linked_worktree_overlay(
                &linked,
                WorktreeOverlayLimits::default(),
                ProjectCancellation::new(),
            )
            .await
    };
    let unchanged = overlay().await?;
    assert_eq!(unchanged.state, WorktreeOverlayState::Live);
    assert!(unchanged.files.is_empty());
    git(&clean, &["mv", "removed.rs", "renamed.rs"])?;
    let renamed = overlay().await?;
    assert_eq!(
        states(&renamed),
        BTreeMap::from([
            (
                "removed.rs",
                (GitChangeKind::Deleted, WorktreeFileState::Deleted)
            ),
            (
                "renamed.rs",
                (GitChangeKind::Added, WorktreeFileState::Fresh)
            ),
        ])
    );
    runtime.close().await?;
    Ok(())
}

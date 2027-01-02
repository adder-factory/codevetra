use std::{collections::BTreeMap, fmt, path::Path, process::Stdio, time::Duration};

use codevetra_domain::NormalizedPath;
use codevetra_search::{
    DeterministicRetriever, IndexFreshness, ReviewBudget, ReviewPacket, ReviewRequest,
    ReviewRequestOptions,
};
use serde::Serialize;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    time::{Instant, timeout_at},
};

use crate::ProjectCancellation;

const DEFAULT_MAX_CHANGED_FILES: u16 = 200;
const MAX_CHANGED_FILES: u16 = 512;
const MAX_REF_BYTES: usize = 256;
const MAX_GIT_OUTPUT_BYTES: usize = 4 * 1_048_576;
const HARD_MAX_GIT_OUTPUT_BYTES: usize = 128 * 1_048_576;
const GIT_READ_CHUNK_BYTES: usize = 8 * 1_024;
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_REAP_TIMEOUT: Duration = Duration::from_secs(1);
const HARD_MAX_GIT_COMMAND_TIMEOUT: Duration = Duration::from_mins(2);

/// Bounded deterministic options for comparison against one Git revision.
#[derive(Clone, PartialEq, Eq)]
pub struct ReviewOptions {
    base_ref: String,
    max_changed_files: u16,
    evidence_budget: ReviewBudget,
    path_filter: Option<NormalizedPath>,
}

impl ReviewOptions {
    /// Validate a revision expression before it reaches Git.
    /// # Errors
    ///
    /// Returns [`ReviewError::InvalidRef`] when `base_ref` is empty,
    /// option-shaped, oversized, or contains whitespace or control bytes.
    pub fn new(base_ref: impl Into<String>) -> Result<Self, ReviewError> {
        let base_ref = base_ref.into();
        if !valid_git_ref(&base_ref) {
            return Err(ReviewError::InvalidRef);
        }
        Ok(Self {
            base_ref,
            max_changed_files: DEFAULT_MAX_CHANGED_FILES,
            evidence_budget: ReviewBudget::default(),
            path_filter: None,
        })
    }

    /// Bound the number of changed files retained in the response.
    /// # Errors
    ///
    /// Returns [`ReviewError::InvalidOptions`] when `limit` is zero or exceeds
    /// the retained changed-file ceiling.
    pub fn with_max_changed_files(mut self, limit: u16) -> Result<Self, ReviewError> {
        if limit == 0 || limit > MAX_CHANGED_FILES {
            return Err(ReviewError::InvalidOptions);
        }
        self.max_changed_files = limit;
        Ok(self)
    }

    /// Restrict changed paths to one canonical project-relative prefix.
    /// # Errors
    ///
    /// Returns [`ReviewError::InvalidOptions`] when the filter is empty,
    /// absolute, parent-escaping, contains NUL, or exceeds the path bound.
    pub fn with_path_filter(mut self, filter: Option<&str>) -> Result<Self, ReviewError> {
        self.path_filter = filter
            .map(NormalizedPath::parse)
            .transpose()
            .map_err(|_| ReviewError::InvalidOptions)?;
        Ok(self)
    }

    /// Validated Git revision expression.
    #[must_use]
    pub fn base_ref(&self) -> &str {
        &self.base_ref
    }

    /// Maximum changed-file records retained after deterministic ordering.
    #[must_use]
    pub const fn max_changed_files(&self) -> u16 {
        self.max_changed_files
    }

    /// Override the validated deterministic evidence budget.
    #[must_use]
    pub fn with_evidence_budget(mut self, budget: ReviewBudget) -> Self {
        self.evidence_budget = budget;
        self
    }

    /// Active graph/evidence limits.
    #[must_use]
    pub const fn evidence_budget(&self) -> ReviewBudget {
        self.evidence_budget
    }
}

impl fmt::Debug for ReviewOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReviewOptions")
            .field("base_ref", &"<redacted>")
            .field("max_changed_files", &self.max_changed_files)
            .field("evidence_budget", &self.evidence_budget)
            .field(
                "path_filter",
                &self.path_filter.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Git-level classification for one changed project-relative path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChangeKind {
    /// Tracked path added relative to `HEAD`.
    Added,
    /// Tracked path modified relative to `HEAD`.
    Modified,
    /// Tracked path deleted relative to `HEAD`.
    Deleted,
    /// Tracked path changed filesystem type.
    TypeChanged,
    /// Path has unresolved merge state.
    Unmerged,
    /// Path is not tracked by Git.
    Untracked,
}

impl GitChangeKind {
    /// Stable human/wire label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::TypeChanged => "type_changed",
            Self::Unmerged => "unmerged",
            Self::Untracked => "untracked",
        }
    }
}

/// One deterministically ordered changed path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GitChangedFile {
    path: NormalizedPath,
    kind: GitChangeKind,
}

impl GitChangedFile {
    const fn new(path: NormalizedPath, kind: GitChangeKind) -> Self {
        Self { path, kind }
    }

    /// Canonical path relative to the reviewed project root.
    #[must_use]
    pub const fn path(&self) -> &NormalizedPath {
        &self.path
    }

    /// Git-level change classification.
    #[must_use]
    pub const fn kind(&self) -> GitChangeKind {
        self.kind
    }
}

/// Bounded Git comparison used as input to deterministic graph review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GitComparison {
    base_ref: String,
    base_commit: String,
    files: Vec<GitChangedFile>,
    worktree_dirty: bool,
    truncated: bool,
}

/// Complete compare-to-ref report for CLI and MCP adapters.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ReviewReport {
    comparison: GitComparison,
    packet: ReviewPacket,
}

impl ReviewReport {
    /// Bounded Git provenance and changed paths.
    #[must_use]
    pub const fn comparison(&self) -> &GitComparison {
        &self.comparison
    }

    /// Current-generation context, impact, tests, freshness, and abstention.
    #[must_use]
    pub const fn packet(&self) -> &ReviewPacket {
        &self.packet
    }
}

impl GitComparison {
    /// Validated user-facing base revision expression.
    #[must_use]
    pub fn base_ref(&self) -> &str {
        &self.base_ref
    }

    /// Resolved immutable SHA-1 or SHA-256 commit identity.
    #[must_use]
    pub fn base_commit(&self) -> &str {
        &self.base_commit
    }

    /// Changed files ordered by canonical path and status.
    #[must_use]
    pub fn files(&self) -> &[GitChangedFile] {
        &self.files
    }

    /// Whether staged, unstaged, or untracked work differs from `HEAD`.
    #[must_use]
    pub const fn worktree_dirty(&self) -> bool {
        self.worktree_dirty
    }

    /// Whether the changed-file response bound omitted a stable suffix.
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }
}

/// Credential-, path-, and revision-safe review failure.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum ReviewError {
    /// A native evidence request exceeded a named allowance or deadline.
    #[error(transparent)]
    Budget(codevetra_db::NativeBudgetError),
    /// The revision is empty, option-shaped, contains whitespace/control bytes, or is too long.
    #[error("Git comparison ref is invalid")]
    InvalidRef,
    /// A configured result bound is zero or exceeds the hard ceiling.
    #[error("Git comparison options are invalid")]
    InvalidOptions,
    /// The selected project is not inside a Git worktree.
    #[error("CodeVetra review requires a Git worktree")]
    NotGitRepository,
    /// Git could not resolve the validated revision to a commit.
    #[error("Git comparison ref was not found")]
    GitRefNotFound,
    /// Git could not be started in the current runtime environment.
    #[error("Git is unavailable for CodeVetra review")]
    GitUnavailable,
    /// Git exceeded the hard execution deadline.
    #[error("Git comparison exceeded its deadline")]
    GitDeadlineExceeded,
    /// Git emitted more bytes than the hard transport bound.
    #[error("Git comparison output exceeded its byte limit")]
    GitOutputLimitExceeded,
    /// Git returned malformed, non-UTF-8, or unsafe project paths.
    #[error("Git comparison output is invalid")]
    GitOutputInvalid,
    /// The caller cancelled the request.
    #[error("Git comparison was cancelled")]
    Cancelled,
    /// A bounded Git operation failed without exposing command output or paths.
    #[error("Git comparison failed")]
    GitCommandFailed,
    /// The project root is missing, inaccessible, or not a directory.
    #[error("CodeVetra review project root is unavailable")]
    ProjectRootUnavailable,
    /// Current project/generation state could not be read.
    #[error("CodeVetra review project state is unavailable")]
    ProjectStateUnavailable,
    /// Deterministic index or graph retrieval failed.
    #[error("CodeVetra review evidence is unavailable")]
    RetrievalUnavailable,
}

impl From<codevetra_search::RetrievalError> for ReviewError {
    fn from(error: codevetra_search::RetrievalError) -> Self {
        crate::RetrievalFailureCause::from_retrieval_error(&error)
            .native_budget()
            .map_or(Self::RetrievalUnavailable, Self::Budget)
    }
}

impl From<crate::ProjectError> for ReviewError {
    fn from(error: crate::ProjectError) -> Self {
        error
            .native_budget()
            .map_or(Self::ProjectStateUnavailable, Self::Budget)
    }
}

impl super::ProjectRuntime {
    /// Inspect Git dirtiness through the existing bounded asynchronous Git owner.
    /// An unavailable or oversized observation conservatively requests sync;
    /// only a successful empty status can prove that Git is clean.
    pub async fn git_worktree_is_dirty(&self) -> bool {
        git_worktree_is_dirty(&self.root).await
    }

    /// Compare the live checkout to a Git ref and attach deterministic current-generation
    /// exact-path, reverse-impact, and affected-test evidence.
    /// # Errors
    ///
    /// Returns an error when the checkout/ref or bounded Git output is invalid
    /// or unavailable, project freshness cannot be established, or deterministic
    /// review evidence cannot be retrieved.
    pub async fn review(&self, options: &ReviewOptions) -> Result<ReviewReport, ReviewError> {
        self.review_with_cancellation(options, ProjectCancellation::new())
            .await
    }

    /// Compare to a Git ref while keeping the source-freshness scan cancellable.
    /// # Errors
    ///
    /// Returns an error when the checkout/ref or bounded Git output is invalid
    /// or unavailable, the cancellable freshness scan fails, or deterministic
    /// review evidence cannot be retrieved.
    pub async fn review_with_cancellation(
        &self,
        options: &ReviewOptions,
        cancellation: ProjectCancellation,
    ) -> Result<ReviewReport, ReviewError> {
        let git = GitReader::cancellable(self.change_root(), &cancellation);
        let comparison = compare_with_ref(git, options).await?;
        let (snapshot, fresh) = self.query_snapshot(cancellation).await?;
        let (project_id, freshness) = match snapshot {
            Some(snapshot) if snapshot.current.is_some() => (
                Some(snapshot.project_id),
                if fresh {
                    IndexFreshness::Current
                } else {
                    IndexFreshness::Stale
                },
            ),
            _ => (None, IndexFreshness::Unknown),
        };
        let request = ReviewRequest::new(
            project_id,
            comparison.files.iter().map(|file| file.path.clone()),
            ReviewRequestOptions::new(freshness, options.evidence_budget)
                .with_changed_files_truncated(comparison.truncated),
        )
        .map_err(|_| ReviewError::RetrievalUnavailable)?;
        let packet = DeterministicRetriever::new(self.database.clone())
            .review_packet(&request)
            .await?;
        Ok(ReviewReport { comparison, packet })
    }
}

/// Discover committed, staged, unstaged, and untracked changes without a shell.
/// # Errors
///
/// Returns an error when `project_root` is unavailable or not a Git worktree,
/// the validated base ref cannot be resolved, or a bounded Git subprocess
/// fails, times out, exceeds its output ceiling, or returns unsafe output.
pub async fn discover_git_comparison(
    project_root: impl AsRef<Path>,
    options: &ReviewOptions,
) -> Result<GitComparison, ReviewError> {
    compare_with_ref(GitReader::new(project_root.as_ref()), options).await
}

async fn compare_with_ref(
    git: GitReader<'_>,
    options: &ReviewOptions,
) -> Result<GitComparison, ReviewError> {
    let root = validated_repository_root(git).await?;
    let git = GitReader { root: &root, ..git };
    let base_commit = git.commit_of(&options.base_ref).await?;
    let mut changed = git.changes_since(&base_commit).await?;
    let status = git
        .run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--",
            ".",
            ":(exclude).codevetra",
            ":(exclude).cartograph",
        ])
        .await?;
    if !status.success {
        return Err(ReviewError::GitCommandFailed);
    }

    if let Some(filter) = options.path_filter.as_ref() {
        changed.retain(|path, _| path_matches_filter(path, filter));
    }
    let truncated = changed.len() > usize::from(options.max_changed_files);
    let files = changed
        .into_iter()
        .take(usize::from(options.max_changed_files))
        .map(|(path, kind)| GitChangedFile::new(path, kind))
        .collect();
    Ok(GitComparison {
        base_ref: options.base_ref.clone(),
        base_commit,
        files,
        worktree_dirty: !status.stdout.is_empty(),
        truncated,
    })
}

/// One checkout together with the limits of the request that asks Git about it.
#[derive(Clone, Copy)]
pub(super) struct GitReader<'request> {
    root: &'request Path,
    deadline: Option<Instant>,
    cancellation: Option<&'request ProjectCancellation>,
}

impl<'request> GitReader<'request> {
    /// Bound each command on its own, for callers without a request deadline.
    pub(super) const fn new(root: &'request Path) -> Self {
        Self {
            root,
            deadline: None,
            cancellation: None,
        }
    }

    /// Bound each command on its own and stop when the request is cancelled.
    const fn cancellable(
        root: &'request Path,
        cancellation: &'request ProjectCancellation,
    ) -> Self {
        Self {
            root,
            deadline: None,
            cancellation: Some(cancellation),
        }
    }

    /// Share one deadline and cancellation between every command of a request.
    pub(super) const fn within(
        root: &'request Path,
        deadline: Instant,
        cancellation: &'request ProjectCancellation,
    ) -> Self {
        Self {
            root,
            deadline: Some(deadline),
            cancellation: Some(cancellation),
        }
    }

    async fn run(&self, arguments: &[&str]) -> Result<GitOutput, ReviewError> {
        let timeout = self.deadline.map_or(GIT_COMMAND_TIMEOUT, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .min(GIT_COMMAND_TIMEOUT)
        });
        if timeout.is_zero() {
            return Err(ReviewError::GitDeadlineExceeded);
        }
        let bounds = GitCommandBounds::new(MAX_GIT_OUTPUT_BYTES, timeout);
        let cancelled = async {
            match self.cancellation {
                Some(cancellation) => cancellation.cancelled().await,
                None => std::future::pending().await,
            }
        };
        run_git_until(self.root, arguments, bounds, cancelled).await
    }

    /// Resolve a validated revision expression to its commit.
    pub(super) async fn commit_of(&self, reference: &str) -> Result<String, ReviewError> {
        let expression = format!("{reference}^{{commit}}");
        let resolved = self
            .run(&["rev-parse", "--verify", "--end-of-options", &expression])
            .await?;
        if !resolved.success {
            return Err(ReviewError::GitRefNotFound);
        }
        parse_commit(&resolved.stdout)
    }

    /// Best common ancestor of two commits, or `None` for unrelated histories.
    pub(super) async fn merge_base(
        &self,
        left: &str,
        right: &str,
    ) -> Result<Option<String>, ReviewError> {
        let output = self
            .run(&["merge-base", "--end-of-options", left, right])
            .await?;
        output
            .success
            .then(|| parse_commit(&output.stdout))
            .transpose()
    }

    /// Tracked changes since `commit` plus untracked files that Git does not ignore.
    /// Rename detection is off, so a rename lists both of its paths.
    pub(super) async fn changes_since(
        &self,
        commit: &str,
    ) -> Result<BTreeMap<NormalizedPath, GitChangeKind>, ReviewError> {
        let mut changed = self.tracked_changes(&[commit]).await?;
        let untracked = self
            .run(&[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
                ":(exclude).codevetra",
                ":(exclude).cartograph",
            ])
            .await?;
        if !untracked.success {
            return Err(ReviewError::GitCommandFailed);
        }
        for path in parse_paths(&untracked.stdout)? {
            changed.entry(path).or_insert(GitChangeKind::Untracked);
        }
        Ok(changed)
    }

    /// Changes between two commits, without the working tree.
    pub(super) async fn changes_between(
        &self,
        from: &str,
        to: &str,
    ) -> Result<BTreeMap<NormalizedPath, GitChangeKind>, ReviewError> {
        if from == to {
            return Ok(BTreeMap::new());
        }
        self.tracked_changes(&[from, to]).await
    }

    async fn tracked_changes(
        &self,
        commits: &[&str],
    ) -> Result<BTreeMap<NormalizedPath, GitChangeKind>, ReviewError> {
        let mut arguments = vec![
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
        ];
        arguments.extend(commits);
        arguments.extend(["--", ".", ":(exclude).codevetra", ":(exclude).cartograph"]);
        let tracked = self.run(&arguments).await?;
        if !tracked.success {
            return Err(ReviewError::GitCommandFailed);
        }
        parse_name_status(&tracked.stdout)
    }
}

async fn validated_repository_root(git: GitReader<'_>) -> Result<std::path::PathBuf, ReviewError> {
    let root = std::fs::canonicalize(git.root).map_err(|_| ReviewError::ProjectRootUnavailable)?;
    if !root.is_dir() {
        return Err(ReviewError::ProjectRootUnavailable);
    }
    let git = GitReader { root: &root, ..git };
    let repository = git.run(&["rev-parse", "--is-inside-work-tree"]).await?;
    if !repository.success || repository.stdout.trim_ascii() != b"true" {
        return Err(ReviewError::NotGitRepository);
    }
    Ok(root)
}

pub(crate) fn path_matches_filter(path: &NormalizedPath, filter: &NormalizedPath) -> bool {
    path == filter
        || path
            .as_str()
            .strip_prefix(filter.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub(super) struct GitOutput {
    pub(super) success: bool,
    pub(super) stdout: Vec<u8>,
}

#[derive(Clone, Copy)]
pub(super) struct GitCommandBounds {
    maximum_output_bytes: usize,
    command_timeout: Duration,
}

impl GitCommandBounds {
    pub(super) const fn new(maximum_output_bytes: usize, command_timeout: Duration) -> Self {
        Self {
            maximum_output_bytes,
            command_timeout,
        }
    }
}

pub(super) async fn run_git(root: &Path, arguments: &[&str]) -> Result<GitOutput, ReviewError> {
    run_git_bounded(
        root,
        arguments,
        GitCommandBounds::new(MAX_GIT_OUTPUT_BYTES, GIT_COMMAND_TIMEOUT),
    )
    .await
}

pub(super) async fn run_git_bounded(
    root: &Path,
    arguments: &[&str],
    bounds: GitCommandBounds,
) -> Result<GitOutput, ReviewError> {
    run_git_until(root, arguments, bounds, std::future::pending()).await
}

/// Run one command until it completes, exceeds its bounds or `cancelled` resolves.
/// A command that does not complete is killed and reaped before this returns.
async fn run_git_until(
    root: &Path,
    arguments: &[&str],
    bounds: GitCommandBounds,
    cancelled: impl Future<Output = ()>,
) -> Result<GitOutput, ReviewError> {
    let GitCommandBounds {
        maximum_output_bytes,
        command_timeout,
    } = bounds;
    if maximum_output_bytes == 0
        || maximum_output_bytes > HARD_MAX_GIT_OUTPUT_BYTES
        || command_timeout.is_zero()
        || command_timeout > HARD_MAX_GIT_COMMAND_TIMEOUT
    {
        return Err(ReviewError::InvalidOptions);
    }
    let mut child = Command::new("git")
        .arg("--no-pager")
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "diff.external="])
        .arg("-C")
        .arg(root)
        .args(arguments)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("LC_ALL", "C")
        .env_remove("GIT_EXTERNAL_DIFF")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ReviewError::GitUnavailable)?;
    let deadline = Instant::now() + command_timeout;
    let completed = tokio::select! {
        biased;
        () = cancelled => Err(ReviewError::Cancelled),
        completed = timeout_at(deadline, git_output(&mut child, maximum_output_bytes)) => {
            completed.unwrap_or(Err(ReviewError::GitDeadlineExceeded))
        }
    };
    if completed.is_err() {
        terminate(&mut child).await;
    }
    completed
}

async fn git_output(
    child: &mut Child,
    maximum_output_bytes: usize,
) -> Result<GitOutput, ReviewError> {
    let stdout = child.stdout.take().ok_or(ReviewError::GitUnavailable)?;
    let stdout = read_bounded(stdout, maximum_output_bytes).await?;
    let status = child
        .wait()
        .await
        .map_err(|_| ReviewError::GitCommandFailed)?;
    Ok(GitOutput {
        success: status.success(),
        stdout,
    })
}

async fn read_bounded(
    mut stdout: impl AsyncRead + Unpin,
    maximum_bytes: usize,
) -> Result<Vec<u8>, ReviewError> {
    let mut output = Vec::with_capacity(maximum_bytes.min(GIT_READ_CHUNK_BYTES));
    let mut chunk = [0_u8; GIT_READ_CHUNK_BYTES];
    loop {
        let count = stdout
            .read(&mut chunk)
            .await
            .map_err(|_| ReviewError::GitCommandFailed)?;
        if count == 0 {
            return Ok(output);
        }
        let next = output
            .len()
            .checked_add(count)
            .ok_or(ReviewError::GitOutputLimitExceeded)?;
        if next > maximum_bytes {
            return Err(ReviewError::GitOutputLimitExceeded);
        }
        output.extend_from_slice(&chunk[..count]);
    }
}

async fn terminate(child: &mut Child) {
    let _kill_result = child.start_kill();
    let _wait_result = tokio::time::timeout(GIT_REAP_TIMEOUT, child.wait()).await;
}

async fn git_worktree_is_dirty(root: &Path) -> bool {
    run_git_bounded(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--",
            ".",
            ":(exclude).codevetra",
            ":(exclude).cartograph",
        ],
        GitCommandBounds::new(1, Duration::from_secs(2)),
    )
    .await
    .map_or(true, |output| !output.success || !output.stdout.is_empty())
}

fn parse_commit(output: &[u8]) -> Result<String, ReviewError> {
    let text =
        std::str::from_utf8(output.trim_ascii()).map_err(|_| ReviewError::GitOutputInvalid)?;
    let valid = matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid {
        Ok(text.to_ascii_lowercase())
    } else {
        Err(ReviewError::GitOutputInvalid)
    }
}

fn parse_name_status(
    output: &[u8],
) -> Result<BTreeMap<NormalizedPath, GitChangeKind>, ReviewError> {
    let mut tokens = split_nul(output)?;
    let mut changed = BTreeMap::new();
    while let Some(token) = tokens.next() {
        let (status, path) = match token.split_once(|&byte| byte == b'\t') {
            Some(pair) => pair,
            None => (token, tokens.next().ok_or(ReviewError::GitOutputInvalid)?),
        };
        let kind = parse_change_kind(status)?;
        changed.insert(parse_path(path)?, kind);
    }
    Ok(changed)
}

fn parse_paths(output: &[u8]) -> Result<Vec<NormalizedPath>, ReviewError> {
    split_nul(output)?.map(parse_path).collect()
}

fn split_nul(output: &[u8]) -> Result<impl Iterator<Item = &[u8]>, ReviewError> {
    if !output.is_empty() && output.last() != Some(&0) {
        return Err(ReviewError::GitOutputInvalid);
    }
    Ok(output
        .split_inclusive(|&byte| byte == 0)
        .map(|field| field.trim_suffix(&[0])))
}

fn parse_change_kind(status: &[u8]) -> Result<GitChangeKind, ReviewError> {
    match status.first().copied() {
        Some(b'A') => Ok(GitChangeKind::Added),
        Some(b'M') => Ok(GitChangeKind::Modified),
        Some(b'D') => Ok(GitChangeKind::Deleted),
        Some(b'T') => Ok(GitChangeKind::TypeChanged),
        Some(b'U') => Ok(GitChangeKind::Unmerged),
        _ => Err(ReviewError::GitOutputInvalid),
    }
}

fn parse_path(raw: &[u8]) -> Result<NormalizedPath, ReviewError> {
    let path = std::str::from_utf8(raw).map_err(|_| ReviewError::GitOutputInvalid)?;
    if path.chars().any(char::is_control) {
        return Err(ReviewError::GitOutputInvalid);
    }
    NormalizedPath::parse(path).map_err(|_| ReviewError::GitOutputInvalid)
}

pub(super) fn valid_git_ref(reference: &str) -> bool {
    !reference.is_empty()
        && reference.len() <= MAX_REF_BYTES
        && !reference.starts_with('-')
        && !reference
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
}

#[cfg(test)]
mod dirtiness_tests {
    use super::*;

    #[test]
    fn name_status_accepts_both_separators_and_rejects_incomplete_records()
    -> Result<(), ReviewError> {
        assert!(parse_name_status(b"")?.is_empty());
        let changes = parse_name_status(b"M\tsrc/app.rs\0A\0src/new file.rs\0")?;
        assert_eq!(
            changes,
            BTreeMap::from([
                (parse_path(b"src/app.rs")?, GitChangeKind::Modified),
                (parse_path(b"src/new file.rs")?, GitChangeKind::Added),
            ])
        );
        for invalid in [
            b"M\0".as_slice(),
            b"A\tsrc/app.rs",
            b"M\ta\tb\0",
            b"D\t\0",
            b"A\0x\0\0",
        ] {
            assert_eq!(
                parse_name_status(invalid),
                Err(ReviewError::GitOutputInvalid)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn git_dirtiness_requires_a_successful_empty_observation() {
        let project =
            tempfile::tempdir().unwrap_or_else(|error| panic!("Git fixture failed: {error}"));
        assert!(
            git_worktree_is_dirty(project.path()).await,
            "an unavailable Git repository is not clean evidence"
        );
        // Keep host Git templates out of this bounded dirtiness fixture.
        let initialized = run_git_bounded(
            project.path(),
            &["init", "--initial-branch=main", "--template="],
            GitCommandBounds::new(1_024, Duration::from_secs(2)),
        )
        .await
        .unwrap_or_else(|error| panic!("Git init failed: {error}"));
        assert!(initialized.success);
        assert!(!git_worktree_is_dirty(project.path()).await);
        std::fs::write(project.path().join("untracked.rs"), "pub fn value() {}\n")
            .unwrap_or_else(|error| panic!("Git source failed: {error}"));
        assert!(
            git_worktree_is_dirty(project.path()).await,
            "oversized status must still request sync"
        );
    }
}

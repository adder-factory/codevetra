//! Read a linked Git worktree's changes next to the index of its main checkout.
//!
//! The durable generation keeps describing the main checkout. Changed worktree
//! files are parsed for one request and stay separate, so a caller can label them.
//! Git's answers, the content hashes and the source policy all belong to the one
//! generation that the reply is built from.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use codevetra_config::LinkedWorktree;
use codevetra_db::IndexedCheckout;
use codevetra_domain::{ContentDigest, GenerationId, NormalizedPath, SourceLanguage};
use codevetra_extract::{
    ExtractedFile, NativeExtractor, SourceReadError, SourceReadOptions, SourceRoot, SourceSnapshot,
};
use serde::Serialize;
use tokio::time::Instant;

use crate::{
    DEFAULT_MAX_SOURCE_BYTES, GitChangeKind, ProjectCancellation, ProjectError, ProjectRuntime,
    ProjectSourcePolicy, ReviewError, review::GitReader, source_limits_with_max,
};

/// Most changed files one request parses.
pub const WORKTREE_OVERLAY_MAXIMUM_FILES: usize = 200;
/// Most source bytes one request reads, whether or not they differ from the index.
pub const WORKTREE_OVERLAY_MAXIMUM_SOURCE_BYTES: usize = 8 * 1_048_576;
/// Longest one request spends on Git, reading and parsing together.
pub const WORKTREE_OVERLAY_MAXIMUM_DURATION: Duration = Duration::from_secs(5);

/// Git checkout whose changes a request asks about, when it is not the indexed root.
#[derive(Clone, Debug)]
pub(crate) struct ChangeCheckout {
    root: PathBuf,
    overlay: Arc<WorktreeOverlay>,
}

/// Bounds of one overlay. Exceeding any of them drops the parsed evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorktreeOverlayLimits {
    /// Changed files that may be parsed.
    pub maximum_files: usize,
    /// Source bytes that may be read.
    pub maximum_source_bytes: usize,
    /// Time that Git, reading and parsing may take together.
    pub maximum_duration: Duration,
}

impl Default for WorktreeOverlayLimits {
    fn default() -> Self {
        Self {
            maximum_files: WORKTREE_OVERLAY_MAXIMUM_FILES,
            maximum_source_bytes: WORKTREE_OVERLAY_MAXIMUM_SOURCE_BYTES,
            maximum_duration: WORKTREE_OVERLAY_MAXIMUM_DURATION,
        }
    }
}

/// A linked worktree could not be compared with the index.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeOverlayError {
    /// Git could not compare the two checkouts.
    #[error("the linked worktree could not be compared with its main checkout")]
    Git(#[from] ReviewError),
    /// The published index could not be read.
    #[error("the index of the main checkout could not be read")]
    Index(#[from] codevetra_db::StorageError),
    /// The project's source policy could not be loaded.
    #[error("the source policy of the main checkout could not be loaded")]
    SourcePolicy(#[from] ProjectError),
    /// The worktree root could not be opened for reading.
    #[error("the linked worktree could not be read")]
    Unreadable,
    /// The caller cancelled the request.
    #[error("the linked worktree request was cancelled")]
    Cancelled,
}

/// Whether changed files were parsed, or only their paths are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOverlayState {
    /// Every readable changed file that differs from the index was parsed.
    Live,
    /// Git's list of changes was longer than one request accepts, or not readable text.
    ListingUnavailable,
    /// The worktree changes more files than one request parses.
    FileLimit,
    /// The changed files hold more bytes than one request parses.
    ByteLimit,
    /// Git, reading or parsing did not finish within the time bound.
    TimeLimit,
}

/// Freshness of one changed worktree file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeFileState {
    /// Parsed from the worktree for this request.
    Fresh,
    /// The worktree deleted this file.
    Deleted,
    /// The index already holds exactly this content.
    SameAsIndex,
    /// The project does not index files of this kind.
    NotIndexed,
    /// The file could not be read or parsed.
    Unreadable,
    /// A bound of this request stopped the file from being parsed.
    NotRead,
}

/// Source and syntax of one parsed worktree file.
#[derive(Debug)]
pub struct WorktreeSource {
    /// Exact source text that was parsed.
    pub text: Box<str>,
    /// Declarations and references extracted from that text.
    pub extracted: ExtractedFile,
}

/// One file the worktree changed since it left the indexed checkout's history.
#[derive(Debug)]
pub struct WorktreeFile {
    /// Canonical project-relative path.
    pub path: NormalizedPath,
    /// Git's view of the change.
    pub change: GitChangeKind,
    /// Freshness of this file for the current request.
    pub state: WorktreeFileState,
    /// Digest of the worktree content, when it was read.
    pub content_hash: Option<ContentDigest>,
    /// Parsed content, present for [`WorktreeFileState::Fresh`].
    pub source: Option<WorktreeSource>,
}

/// Published revision of the main checkout's index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedRevision {
    /// Immutable generation identity.
    pub generation_id: GenerationId,
    /// Source-manifest digest the generation was built from.
    pub source_revision: String,
}

/// Changes of one linked worktree relative to the sources of one published generation.
#[derive(Debug)]
pub struct WorktreeOverlay {
    /// Commit the generation was indexed at, when it is recorded and still exists.
    pub indexed_commit: Option<String>,
    /// Commit checked out in the worktree, when Git answered in time.
    pub worktree_commit: Option<String>,
    /// Commit that [`Self::files`] is compared with. It is the worktree's own commit
    /// when the indexed commit is unknown.
    pub base_commit: Option<String>,
    /// Published revision whose stored content hashes were compared.
    pub index: Option<IndexedRevision>,
    /// Whether changed files were parsed.
    pub state: WorktreeOverlayState,
    /// Files the worktree changed since [`Self::base_commit`], in path order.
    pub files: Vec<WorktreeFile>,
    /// Whether [`Self::files`] names every such file.
    pub listed: bool,
    /// Files whose indexed content the worktree lacks without having changed them.
    pub checkout_only: Vec<NormalizedPath>,
    /// Whether the two lists name every path where the worktree and the index differ.
    pub differences_complete: bool,
}

impl ProjectRuntime {
    /// The same project, asking Git about a linked worktree instead of the indexed root.
    /// `overlay` is the capture that this request reads the worktree from.
    #[must_use]
    pub fn with_change_checkout(
        &self,
        worktree: &LinkedWorktree,
        overlay: Arc<WorktreeOverlay>,
    ) -> Self {
        Self {
            changes: Some(ChangeCheckout {
                root: worktree.worktree.clone(),
                overlay,
            }),
            ..self.clone()
        }
    }

    /// Checkout whose uncommitted and committed changes Git comparisons describe.
    #[must_use]
    pub fn change_root(&self) -> &Path {
        self.changes
            .as_ref()
            .map_or(&self.root, |changes| &changes.root)
    }

    /// Revision that implicit "what changed" comparisons start from.
    #[must_use]
    pub fn change_base(&self) -> &str {
        self.changes
            .as_ref()
            .and_then(|changes| changes.overlay.base_commit.as_deref())
            .unwrap_or("HEAD")
    }

    /// The linked worktree's changes that this request has already read.
    #[must_use]
    pub fn captured_changes(&self) -> Option<&Arc<WorktreeOverlay>> {
        self.changes.as_ref().map(|changes| &changes.overlay)
    }

    /// Compare a linked worktree with the current generation and parse its changed files.
    ///
    /// Every read belongs to the generation that is current when this starts. A newer
    /// publication reports [`codevetra_db::StorageError::CurrentGenerationChanged`].
    /// # Errors
    /// Returns an error when Git cannot read the worktree, the published index or source
    /// policy cannot be read or changed meanwhile, or the request is cancelled.
    pub async fn linked_worktree_overlay(
        &self,
        worktree: &LinkedWorktree,
        limits: WorktreeOverlayLimits,
        cancellation: ProjectCancellation,
    ) -> Result<WorktreeOverlay, WorktreeOverlayError> {
        let deadline = Instant::now() + limits.maximum_duration;
        let current = self
            .database
            .project_snapshot_by_root(&self.root_identity)
            .await?
            .and_then(|snapshot| snapshot.current);
        let indexed = match &current {
            Some(current) => {
                self.database
                    .indexed_checkout(&current.generation_id)
                    .await?
            }
            None => None,
        };
        let git = GitReader::within(&worktree.worktree, deadline, &cancellation);
        let mut comparison = Comparison::default();
        let listed = comparison.read(git, indexed).await;
        let (state, files) = match listed {
            Ok(()) => {
                let reader = WorktreeReader {
                    root: worktree.worktree.clone(),
                    policy: ProjectSourcePolicy::published(
                        &self.root,
                        current.as_ref().map(|current| &current.source_admission),
                    )?,
                    limits,
                    deadline,
                    cancellation: cancellation.clone(),
                };
                let changed = std::mem::take(&mut comparison.changed);
                let generation = current.as_ref().map(|current| &current.generation_id);
                self.read_changes(Arc::new(reader), changed, generation)
                    .await?
            }
            Err(ReviewError::GitDeadlineExceeded) => (
                WorktreeOverlayState::TimeLimit,
                unread_files(std::mem::take(&mut comparison.changed)),
            ),
            Err(ReviewError::GitOutputLimitExceeded | ReviewError::GitOutputInvalid) => (
                WorktreeOverlayState::ListingUnavailable,
                unread_files(std::mem::take(&mut comparison.changed)),
            ),
            Err(ReviewError::Cancelled) => return Err(WorktreeOverlayError::Cancelled),
            Err(error) => return Err(error.into()),
        };
        Ok(WorktreeOverlay {
            indexed_commit: comparison.indexed_commit,
            worktree_commit: comparison.worktree_commit,
            base_commit: comparison.base_commit,
            index: current.map(|current| IndexedRevision {
                generation_id: current.generation_id,
                source_revision: current.source_revision,
            }),
            state,
            files,
            listed: comparison.listed,
            checkout_only: comparison.checkout_only,
            differences_complete: comparison.differences_complete,
        })
    }

    /// Read the changed files, look up their stored hashes, and parse what differs.
    async fn read_changes(
        &self,
        reader: Arc<WorktreeReader>,
        changed: BTreeMap<NormalizedPath, GitChangeKind>,
        generation: Option<&GenerationId>,
    ) -> Result<(WorktreeOverlayState, Vec<WorktreeFile>), WorktreeOverlayError> {
        let reading = {
            let reader = Arc::clone(&reader);
            on_blocking_worker(move || reader.read(changed)).await?
        };
        let files = match reading {
            Bounded::Within(files) => files,
            Bounded::Exceeded(state, files) => return Ok((state, files)),
        };
        let identities = files
            .iter()
            .filter_map(|file| file.content.as_ref().ok())
            .map(|snapshot| snapshot.file_id().clone())
            .collect::<Vec<_>>();
        let indexed = match generation {
            Some(generation) if !identities.is_empty() => {
                self.database
                    .generation_file_hashes(generation, identities.clone())
                    .await?
            }
            _ => Vec::new(),
        };
        let indexed = identities
            .into_iter()
            .zip(indexed)
            .filter_map(|(file, hash)| Some((file, hash?)))
            .collect::<HashMap<_, _>>();
        Ok(
            match on_blocking_worker(move || {
                reader.parse(&files, |snapshot| {
                    indexed.get(snapshot.file_id()) == Some(snapshot.content_hash())
                })
            })
            .await?
            {
                Bounded::Within(files) => (WorktreeOverlayState::Live, files),
                Bounded::Exceeded(state, files) => (state, files),
            },
        )
    }
}

/// Run bounded file work off the async workers and wait until it has really ended.
async fn on_blocking_worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, WorktreeOverlayError> + Send + 'static,
) -> Result<T, WorktreeOverlayError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| WorktreeOverlayError::Unreadable)?
}

/// What Git says about the worktree. Fields keep what was learned before a failure.
#[derive(Default)]
struct Comparison {
    indexed_commit: Option<String>,
    worktree_commit: Option<String>,
    base_commit: Option<String>,
    changed: BTreeMap<NormalizedPath, GitChangeKind>,
    listed: bool,
    checkout_only: Vec<NormalizedPath>,
    differences_complete: bool,
}

impl Comparison {
    /// Compare the worktree with the sources of a generation. The live commit of the
    /// main checkout is never consulted: it can move on without the index.
    async fn read(
        &mut self,
        git: GitReader<'_>,
        indexed: Option<IndexedCheckout>,
    ) -> Result<(), ReviewError> {
        let worktree_commit = git.commit_of("HEAD").await?;
        self.worktree_commit = Some(worktree_commit.clone());
        let indexed = match indexed {
            Some(indexed) => match git.commit_of(indexed.commit()).await {
                Ok(_) => Some(indexed),
                // History was rewritten and the commit is gone.
                Err(ReviewError::GitRefNotFound) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let Some(indexed) = indexed else {
            self.changed = git.changes_since(&worktree_commit).await?;
            self.base_commit = Some(worktree_commit);
            self.listed = true;
            return Ok(());
        };
        self.indexed_commit = Some(indexed.commit().to_owned());
        // Unrelated histories share no base; comparing with the indexed commit is complete.
        let base = git
            .merge_base(indexed.commit(), &worktree_commit)
            .await?
            .unwrap_or_else(|| indexed.commit().to_owned());
        self.changed = git.changes_since(&base).await?;
        self.listed = true;
        let committed = git.changes_between(&base, indexed.commit()).await?;
        self.base_commit = Some(base);
        self.checkout_only = committed
            .into_keys()
            .chain(indexed.changed_paths().unwrap_or_default().iter().cloned())
            .filter(|path| !self.changed.contains_key(path))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        self.differences_complete = indexed.changed_paths().is_some();
        Ok(())
    }
}

/// Files of one step, or the bound that stopped it with every file named but unread.
enum Bounded<T> {
    Within(T),
    Exceeded(WorktreeOverlayState, Vec<WorktreeFile>),
}

/// One changed file after reading: its source, or why it has none.
struct ReadFile {
    path: NormalizedPath,
    change: GitChangeKind,
    content: Result<SourceSnapshot, WorktreeFileState>,
}

/// Reading one file within the bytes that are left.
enum FileRead {
    Content(Result<SourceSnapshot, WorktreeFileState>),
    OverBudget,
}

struct WorktreeReader {
    root: PathBuf,
    policy: ProjectSourcePolicy,
    limits: WorktreeOverlayLimits,
    deadline: Instant,
    cancellation: ProjectCancellation,
}

impl WorktreeReader {
    fn stopped(&self) -> bool {
        self.cancellation.is_cancelled() || Instant::now() >= self.deadline
    }

    /// The time bound, when it is exceeded. Cancellation ends the request instead.
    fn exceeded_time(&self) -> Result<bool, WorktreeOverlayError> {
        if self.cancellation.is_cancelled() {
            return Err(WorktreeOverlayError::Cancelled);
        }
        Ok(Instant::now() >= self.deadline)
    }

    fn read(
        &self,
        changed: BTreeMap<NormalizedPath, GitChangeKind>,
    ) -> Result<Bounded<Vec<ReadFile>>, WorktreeOverlayError> {
        if changed.len() > self.limits.maximum_files {
            return Ok(Bounded::Exceeded(
                WorktreeOverlayState::FileLimit,
                unread_files(changed),
            ));
        }
        let root = SourceRoot::open_with_policy(&self.root, self.policy.discovery.clone())
            .map_err(|_| WorktreeOverlayError::Unreadable)?;
        let mut files = Vec::with_capacity(changed.len());
        let mut remaining = self.limits.maximum_source_bytes;
        for (path, change) in &changed {
            if self.exceeded_time()? {
                return Ok(Bounded::Exceeded(
                    WorktreeOverlayState::TimeLimit,
                    unread_files(changed),
                ));
            }
            let content = if *change == GitChangeKind::Deleted {
                Err(WorktreeFileState::Deleted)
            } else {
                match self.read_file(&root, path, &mut remaining)? {
                    FileRead::Content(content) => content,
                    FileRead::OverBudget => {
                        return Ok(Bounded::Exceeded(
                            WorktreeOverlayState::ByteLimit,
                            unread_files(changed),
                        ));
                    }
                }
            };
            files.push(ReadFile {
                path: path.clone(),
                change: *change,
                content,
            });
        }
        Ok(Bounded::Within(files))
    }

    /// Read one file after checking its size, and charge what was read to `remaining`.
    fn read_file(
        &self,
        root: &SourceRoot,
        path: &NormalizedPath,
        remaining: &mut usize,
    ) -> Result<FileRead, WorktreeOverlayError> {
        let maximum = self
            .policy
            .maximum_file_bytes
            .unwrap_or(DEFAULT_MAX_SOURCE_BYTES);
        let size = match root.listed_size(path) {
            Ok(Some(size)) => usize::try_from(size).unwrap_or(usize::MAX),
            Ok(None) => return Ok(FileRead::Content(Err(WorktreeFileState::Deleted))),
            Err(error) => return Ok(FileRead::Content(Err(unread_state(error)))),
        };
        if size > maximum {
            return Ok(FileRead::Content(Err(WorktreeFileState::NotIndexed)));
        }
        if size > *remaining {
            return Ok(FileRead::OverBudget);
        }
        let limits = source_limits_with_max(maximum.min((*remaining).max(1)))?;
        let options = SourceReadOptions::new(limits, || self.cancellation.is_cancelled());
        let content = match root.read_listed_with_cancellation(path, options) {
            Ok(Some(snapshot)) => Ok(snapshot),
            // The file disappeared after Git listed it.
            Ok(None) => Err(WorktreeFileState::Deleted),
            Err(SourceReadError::Cancelled) => return Err(WorktreeOverlayError::Cancelled),
            // It grew past the bytes that are left after its size was checked.
            Err(SourceReadError::SourceTooLarge) if *remaining < maximum => {
                return Ok(FileRead::OverBudget);
            }
            Err(error) => Err(unread_state(error)),
        };
        let read = content.as_ref().map_or(size, |snapshot| {
            usize::try_from(snapshot.byte_size())
                .unwrap_or(usize::MAX)
                .max(size)
        });
        *remaining = remaining.saturating_sub(read);
        Ok(FileRead::Content(content))
    }

    fn parse(
        &self,
        files: &[ReadFile],
        is_indexed: impl Fn(&SourceSnapshot) -> bool,
    ) -> Result<Bounded<Vec<WorktreeFile>>, WorktreeOverlayError> {
        let mut extractors = HashMap::new();
        let mut parsed = Vec::with_capacity(files.len());
        for file in files {
            let (state, source) = match &file.content {
                Err(state) => (*state, None),
                Ok(snapshot) if is_indexed(snapshot) => (WorktreeFileState::SameAsIndex, None),
                Ok(snapshot) => {
                    let source = extract(snapshot, &mut extractors, || self.stopped());
                    if self.exceeded_time()? {
                        return Ok(Bounded::Exceeded(
                            WorktreeOverlayState::TimeLimit,
                            unread_files(
                                files
                                    .iter()
                                    .map(|file| (file.path.clone(), file.change))
                                    .collect(),
                            ),
                        ));
                    }
                    let state = if source.is_some() {
                        WorktreeFileState::Fresh
                    } else {
                        WorktreeFileState::Unreadable
                    };
                    (state, source)
                }
            };
            parsed.push(WorktreeFile {
                path: file.path.clone(),
                change: file.change,
                state,
                content_hash: file
                    .content
                    .as_ref()
                    .ok()
                    .map(|snapshot| snapshot.content_hash().clone()),
                source,
            });
        }
        Ok(Bounded::Within(parsed))
    }
}

fn unread_state(error: SourceReadError) -> WorktreeFileState {
    match error {
        SourceReadError::UnsupportedLanguage | SourceReadError::SourceTooLarge => {
            WorktreeFileState::NotIndexed
        }
        _ => WorktreeFileState::Unreadable,
    }
}

fn extract(
    snapshot: &SourceSnapshot,
    extractors: &mut HashMap<SourceLanguage, NativeExtractor>,
    stopped: impl FnMut() -> bool,
) -> Option<WorktreeSource> {
    let language = snapshot.language();
    let extractor = match extractors.entry(language) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => entry.insert(NativeExtractor::new(language).ok()?),
    };
    let extracted = extractor
        .extract_with_cancellation(snapshot, stopped)
        .ok()?;
    Some(WorktreeSource {
        text: snapshot.source().into(),
        extracted,
    })
}

fn unread_files(changed: BTreeMap<NormalizedPath, GitChangeKind>) -> Vec<WorktreeFile> {
    changed
        .into_iter()
        .map(|(path, change)| WorktreeFile {
            path,
            change,
            state: if change == GitChangeKind::Deleted {
                WorktreeFileState::Deleted
            } else {
                WorktreeFileState::NotRead
            },
            content_hash: None,
            source: None,
        })
        .collect()
}

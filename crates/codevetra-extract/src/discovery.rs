use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    io::Read,
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use codevetra_domain::NormalizedPath;
use ignore::gitignore::Gitignore;
use thiserror::Error;

use crate::{DiscoveryPolicy, SourceRoot};
mod git;
use git::git_output;
mod marker_limit;
pub use marker_limit::IgnoreMarkerLimit;
mod markers;
use markers::{WalkIgnores, compile_ignore_marker, ignore_marker_carries_patterns};
#[cfg(test)]
mod parity;
mod query;
mod stamp;
#[cfg(all(test, unix))]
mod test_settle;
pub use query::{DiscoveryWitness, QueryDiscovery};
pub use stamp::{RACY_WRITE_WINDOW, SourceStamp};

const LEGACY_DIRECTORY: &str = ".cartograph";
const CODEVETRA_DIRECTORY: &str = ".codevetra";
const CODEVETRA_ADMISSION_LOCK: &str = ".codevetra.lock";
const CODEVETRA_IGNORE_MARKER: &str = ".codevetraignore";
const GIT_DIRECTORY: &str = ".git";
const MAX_CONFIGURED_SOURCE_FILES: usize = 10_000_000;
const MAX_CONFIGURED_PATH_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_GIT_PATH_OUTPUT_BYTES: u64 = 512 * 1024 * 1024;
const MIN_NESTED_DIRECTORY_SCAN_LIMIT: usize = 4_096;
const NESTED_DIRECTORY_MULTIPLIER: usize = 64;
const MAX_NESTED_DIRECTORY_SCAN_LIMIT: usize = 10_000_000;
/// Directory descriptors one sorted walk may hold. Deeper trees buffer the
/// listing of their shallowest open directory and close it.
const MAX_OPEN_WALK_DIRECTORIES: usize = 10;
const MAX_GITMODULES_BYTES: u64 = 1024 * 1024;
const MAX_IGNORE_MARKER_BYTES: u64 = 1024 * 1024;
const TRACKED_PATH_OUTPUT_MULTIPLIER: u64 = 8;
const MINIMUM_GIT_PATH_OUTPUT_BYTES: u64 = 1024 * 1024;

/// One deterministic project-relative native source candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredSource {
    path: NormalizedPath,
    byte_size: u64,
}

impl DiscoveredSource {
    /// Bind a validated path to the size observed during project discovery.
    #[must_use]
    pub const fn new(path: NormalizedPath, byte_size: u64) -> Self {
        Self { path, byte_size }
    }

    /// Canonical project-relative path.
    #[must_use]
    pub const fn path(&self) -> &NormalizedPath {
        &self.path
    }

    /// File size observed without opening or retaining source bytes.
    #[must_use]
    pub const fn byte_size(&self) -> u64 {
        self.byte_size
    }

    /// Conservative retained bytes for this path/size manifest record.
    #[must_use]
    pub fn modeled_retained_bytes(&self) -> u64 {
        u64::try_from(size_of::<Self>())
            .unwrap_or(u64::MAX)
            .saturating_mul(2)
            .saturating_add(u64::try_from(self.path.as_str().len()).unwrap_or(u64::MAX))
    }
}

/// Hard discovery bounds independent of source-file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiscoveryLimits {
    max_files: usize,
    max_retained_path_bytes: u64,
}

impl DiscoveryLimits {
    /// Validate maximum file count and retained manifest bytes.
    /// # Errors
    ///
    /// Returns an error if either file-count or retained-path-byte bound is
    /// zero or exceeds its configured discovery maximum.
    pub const fn new(
        max_files: usize,
        max_retained_path_bytes: u64,
    ) -> Result<Self, DiscoveryLimitsError> {
        if max_files == 0 || max_files > MAX_CONFIGURED_SOURCE_FILES {
            return Err(DiscoveryLimitsError::InvalidFileLimit);
        }
        if max_retained_path_bytes == 0 || max_retained_path_bytes > MAX_CONFIGURED_PATH_BYTES {
            return Err(DiscoveryLimitsError::InvalidPathByteLimit);
        }
        Ok(Self {
            max_files,
            max_retained_path_bytes,
        })
    }

    /// Maximum supported native files returned by one discovery.
    #[must_use]
    pub const fn max_files(self) -> usize {
        self.max_files
    }

    /// Maximum modeled manifest memory retained by one discovery.
    #[must_use]
    pub const fn max_retained_path_bytes(self) -> u64 {
        self.max_retained_path_bytes
    }
}

/// A configured discovery bound was zero or exceeded its hard ceiling.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum DiscoveryLimitsError {
    /// File-count policy was empty or unreasonably large.
    #[error("native discovery file limit is invalid")]
    InvalidFileLimit,
    /// Retained path-manifest policy was empty or unreasonably large.
    #[error("native discovery path-byte limit is invalid")]
    InvalidPathByteLimit,
}

/// Discovery policy plus a caller-owned cooperative cancellation probe.
pub struct SourceDiscoveryOptions<Cancel> {
    limits: DiscoveryLimits,
    cancelled: Cancel,
}

impl<Cancel> SourceDiscoveryOptions<Cancel> {
    /// Bind hard manifest limits and cooperative cancellation.
    pub const fn new(limits: DiscoveryLimits, cancelled: Cancel) -> Self {
        Self { limits, cancelled }
    }
}

/// Exact evidence that discovery skipped paths a project chose to exclude.
///
/// A partial index that looks complete is worse than a failed one, so an
/// exclusion always reports itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceExclusionEvidence {
    excluded_paths: u64,
    excluded_trees: u64,
}

impl SourceExclusionEvidence {
    /// Number of discovered files rejected by a configured exclusion glob or a
    /// `.codevetraignore` pattern.
    #[must_use]
    pub const fn excluded_paths(&self) -> u64 {
        self.excluded_paths
    }

    /// Number of directory subtrees skipped without being descended into.
    ///
    /// A pruned tree is deliberately not expanded into a file count: walking it
    /// to produce one would defeat the pruning that keeps discovery bounded on
    /// vendored and generated directories.
    #[must_use]
    pub const fn excluded_trees(&self) -> u64 {
        self.excluded_trees
    }
}

impl SourceRoot {
    /// Discover supported native sources under Git-compatible ignore rules.
    /// # Errors
    ///
    /// Returns an error if directory/ignore traversal fails, a path escapes the
    /// root, or file/retained-manifest bounds are exceeded.
    pub fn discover(
        &self,
        limits: DiscoveryLimits,
    ) -> Result<Vec<DiscoveredSource>, SourceDiscoveryError> {
        self.discover_with_cancellation(SourceDiscoveryOptions::new(limits, || false))
    }

    /// Walk without following symlinks while polling cancellation between entries.
    /// # Errors
    ///
    /// Returns an error on cancellation, unsafe/unreadable traversal, root
    /// escape, or exceeded file/retained-manifest bounds.
    pub fn discover_with_cancellation<Cancel>(
        &self,
        options: SourceDiscoveryOptions<Cancel>,
    ) -> Result<Vec<DiscoveredSource>, SourceDiscoveryError>
    where
        Cancel: FnMut() -> bool,
    {
        self.discover_with_evidence(options)
            .map(|(sources, _)| sources)
    }

    /// Discover sources and report exactly what configured exclusions skipped.
    /// # Errors
    ///
    /// Returns an error on cancellation, unsafe/unreadable traversal, root
    /// escape, or exceeded file/retained-manifest bounds.
    pub fn discover_with_evidence<Cancel>(
        &self,
        options: SourceDiscoveryOptions<Cancel>,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence), SourceDiscoveryError>
    where
        Cancel: FnMut() -> bool,
    {
        self.discover_sources(options, None)
    }

    fn discover_sources<Cancel: FnMut() -> bool>(
        &self,
        options: SourceDiscoveryOptions<Cancel>,
        mut query: Option<&mut query::DirectoryScan<'_>>,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence), SourceDiscoveryError> {
        let SourceDiscoveryOptions {
            limits,
            mut cancelled,
        } = options;
        if cancelled() {
            return Err(SourceDiscoveryError::Cancelled);
        }
        let root = self.canonical_path();
        if has_ignore_marker(root, root)? {
            return Ok((Vec::new(), SourceExclusionEvidence::default()));
        }
        let policy = self.discovery_policy();
        let nested = find_nested_repositories(
            NestedRepositoryScan {
                root,
                policy,
                limits,
            },
            query.as_deref_mut(),
            &mut cancelled,
        )?;
        let nested_roots = nested
            .iter()
            .map(|repository| repository.path.clone())
            .collect::<BTreeSet<_>>();
        let mut collector = SourceCollector::new(root, policy, limits);
        collector.collect_walk(
            WalkRequest {
                root,
                prefix: None,
                nested_roots: &nested_roots,
            },
            query.as_deref_mut(),
            &mut cancelled,
        )?;
        collector.collect_tracked(root, None, query.as_deref_mut(), &mut cancelled)?;
        for repository in nested {
            if !repository.kind.allowed_at(policy, &repository.path) {
                continue;
            }
            let nested_root = root.join(repository.path.as_str());
            collector.collect_walk(
                WalkRequest {
                    root: &nested_root,
                    prefix: Some(&repository.path),
                    nested_roots: &nested_roots,
                },
                query.as_deref_mut(),
                &mut cancelled,
            )?;
            collector.collect_tracked(
                &nested_root,
                Some(&repository.path),
                query.as_deref_mut(),
                &mut cancelled,
            )?;
        }
        collector.finish()
    }
}

/// Credential-safe project discovery failure.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum SourceDiscoveryError {
    /// A marker read exceeded the byte ceiling before its rules could be applied.
    #[error(transparent)]
    IgnoreMarkerTooLarge(IgnoreMarkerLimit),
    /// Parent, sibling, or deadline cancellation interrupted the walk.
    #[error("native source discovery was cancelled")]
    Cancelled,
    /// A previously observed query namespace or its admission policy changed.
    #[error("observed source membership changed during the query")]
    Changed,
    /// An entry could not be read safely and a partial index was refused.
    #[error("native source discovery could not read the project tree")]
    Walk,
    /// A source path could not be represented as UTF-8.
    #[error("native source discovery found a non-UTF-8 path")]
    NonUtf8Path,
    /// A path escaped canonical project-relative normalization.
    #[error("native source discovery found an invalid project path")]
    InvalidPath,
    /// File-count or retained path-memory policy was exceeded.
    #[error("native source discovery exceeded its configured limit")]
    Limit,
    /// The bounded discovery vector could not grow without aborting the process.
    #[error("native source discovery could not reserve bounded memory")]
    ResourceLimit,
}

struct CollectedFile {
    bytes: u64,
    walk: usize,
}

// A visited directory entry disappeared or one of its parents became a file.
fn listed_entry_error(error: &std::io::Error) -> SourceDiscoveryError {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            SourceDiscoveryError::Changed
        }
        _ => SourceDiscoveryError::Walk,
    }
}

fn listed_walk_error(error: &walkdir::Error) -> SourceDiscoveryError {
    error
        .io_error()
        .map_or(SourceDiscoveryError::Walk, listed_entry_error)
}

struct SourceCollector<'a> {
    project_root: &'a Path,
    policy: &'a DiscoveryPolicy,
    limits: DiscoveryLimits,
    sources: BTreeMap<NormalizedPath, CollectedFile>,
    walk: usize,
    alternate_spellings: BTreeMap<NormalizedPath, Box<Path>>,
    alternate_bytes: usize,
    alternate_limit: usize,
    alternate_exhausted: bool,
    retained_bytes: u64,
    // Canonical marker rules for exactly one project-relative parent chain.
    marker_parent: Option<PathBuf>,
    marker_matchers: Vec<Arc<Gitignore>>,
    excluded_paths: u64,
    excluded_trees: Arc<AtomicU64>,
}

#[derive(Clone, Copy)]
struct WalkRequest<'a> {
    root: &'a Path,
    prefix: Option<&'a NormalizedPath>,
    nested_roots: &'a BTreeSet<NormalizedPath>,
}

impl<'a> SourceCollector<'a> {
    fn new(project_root: &'a Path, policy: &'a DiscoveryPolicy, limits: DiscoveryLimits) -> Self {
        Self {
            project_root,
            policy,
            limits,
            sources: BTreeMap::new(),
            walk: 0,
            alternate_spellings: BTreeMap::new(),
            alternate_bytes: 0,
            alternate_limit: query::CACHE_BYTES,
            alternate_exhausted: false,
            retained_bytes: 0,
            marker_parent: None,
            marker_matchers: Vec::new(),
            excluded_paths: 0,
            excluded_trees: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Whether any ancestor `.codevetraignore` pattern file ignores this path.
    ///
    /// The walker applies these rules itself, but git-tracked collection does
    /// not go through the walker, so both paths must agree or an exclusion
    /// silently stops holding for tracked files.
    fn ignored_by_marker_patterns(
        &mut self,
        relative: &Path,
    ) -> Result<bool, SourceDiscoveryError> {
        let project_root = self.project_root;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let rules = self.marker_patterns(parent)?;
        if rules.is_empty() {
            return Ok(false);
        }
        let absolute = project_root.join(relative);
        Ok(rules.iter().any(|matcher| {
            matcher
                .matched_path_or_any_parents(&absolute, false)
                .is_ignore()
        }))
    }

    fn marker_patterns(
        &mut self,
        parent: &Path,
    ) -> Result<&[Arc<Gitignore>], SourceDiscoveryError> {
        if self.marker_parent.as_deref() != Some(parent) {
            let in_scope = marker_parent_in_scope(self.policy, parent);
            let absolute = self.project_root.join(in_scope);
            self.marker_matchers
                .retain(|rules| absolute.starts_with(rules.path()));
            for ancestor in in_scope.ancestors().take_while(|ancestor| {
                self.marker_parent
                    .as_ref()
                    .is_none_or(|previous| !previous.starts_with(ancestor))
            }) {
                if let Some(matcher) =
                    compile_ignore_marker(self.project_root, &self.project_root.join(ancestor))?
                {
                    self.marker_matchers.push(Arc::new(matcher));
                }
            }
            parent.clone_into(self.marker_parent.get_or_insert_with(PathBuf::new));
        }
        Ok(&self.marker_matchers)
    }

    fn walk_filter(&self, input: WalkRequest<'_>) -> WalkFilter {
        WalkFilter {
            project_root: self.project_root.to_owned(),
            root: input.root.to_path_buf(),
            prefix: input.prefix.cloned(),
            policy: self.policy.clone(),
            nested_roots: input.nested_roots.clone(),
            excluded_trees: Arc::clone(&self.excluded_trees),
        }
    }

    fn collect_walk<Cancel>(
        &mut self,
        input: WalkRequest<'_>,
        query: Option<&mut query::DirectoryScan<'_>>,
        cancelled: &mut Cancel,
    ) -> Result<(), SourceDiscoveryError>
    where
        Cancel: FnMut() -> bool,
    {
        let before = self.start_walk();
        if let Some(query) = query {
            let result = query.collect_walk(self, input, cancelled);
            if !self.alternate_exhausted {
                return result;
            }
            self.rewind_walk(before);
            return self.sorted_walk(input, None, cancelled, |dir| {
                query.record_directory(input, dir);
            });
        }
        self.sorted_walk(input, None, cancelled, |_| {})
            .map_err(|error| match error {
                SourceDiscoveryError::Changed => SourceDiscoveryError::Walk,
                other => other,
            })
    }

    // Only one repository walk is rewound if its bounded alternate-spelling
    // scratch fills. Earlier repositories, tracked evidence and limits survive.
    fn start_walk(&mut self) -> (u64, u64, u64) {
        self.walk += 1;
        self.alternate_spellings.clear();
        self.alternate_bytes = 0;
        self.alternate_exhausted = false;
        (
            self.retained_bytes,
            self.excluded_paths,
            self.excluded_trees.load(Ordering::Relaxed),
        )
    }

    fn rewind_walk(&mut self, before: (u64, u64, u64)) {
        self.sources.retain(|_, file| file.walk != self.walk);
        self.alternate_spellings.clear();
        self.alternate_bytes = 0;
        self.alternate_exhausted = false;
        self.retained_bytes = before.0;
        self.excluded_paths = before.1;
        self.excluded_trees.store(before.2, Ordering::Relaxed);
        self.marker_parent = None;
        self.marker_matchers.clear();
    }

    fn sorted_walk(
        &mut self,
        input: WalkRequest<'_>,
        known: Option<&BTreeSet<PathBuf>>,
        cancelled: &mut impl FnMut() -> bool,
        mut directory: impl FnMut(&Path),
    ) -> Result<(), SourceDiscoveryError> {
        let filter = self.walk_filter(input);
        let mut matcher = WalkIgnores::new(self.project_root, input.root)?;
        let mut walk = walkdir::WalkDir::new(input.root)
            .follow_links(false)
            .max_open(MAX_OPEN_WALK_DIRECTORIES)
            .sort_by_file_name()
            .into_iter();
        let mut visited = 0_usize;
        while let Some(entry) = walk.next() {
            if cancelled() {
                return Err(SourceDiscoveryError::Cancelled);
            }
            let entry = entry.map_err(|error| listed_walk_error(&error))?;
            let kind = entry.file_type();
            if entry.depth() != 0
                && (matcher.ignores(entry.path(), kind.is_dir())?
                    || !filter.includes_path(entry.path(), entry.file_name(), kind.is_dir())?)
            {
                if kind.is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            self.collect_sorted_entry(input, &entry, known, |path| {
                directory(path);
                visited += 1;
            })?;
        }
        if known.is_some_and(|dirs| visited != dirs.len()) {
            return Err(SourceDiscoveryError::Changed);
        }
        Ok(())
    }

    fn collect_sorted_entry(
        &mut self,
        input: WalkRequest<'_>,
        entry: &walkdir::DirEntry,
        known: Option<&BTreeSet<PathBuf>>,
        directory: impl FnOnce(&Path),
    ) -> Result<(), SourceDiscoveryError> {
        let kind = entry.file_type();
        if kind.is_dir() {
            if known.is_some_and(|dirs| !dirs.contains(entry.path())) {
                return Err(SourceDiscoveryError::Changed);
            }
            directory(entry.path());
            return Ok(());
        }
        if !kind.is_file() {
            return Ok(());
        }
        let local = entry
            .path()
            .strip_prefix(input.root)
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let raw = prefixed_path(input.prefix, local)?;
        let metadata = entry
            .metadata()
            .map_err(|error| listed_walk_error(&error))?;
        if !metadata.is_file() {
            return Err(SourceDiscoveryError::Changed);
        }
        self.add(raw, metadata.len())
    }

    fn collect_tracked<Cancel>(
        &mut self,
        repository_root: &Path,
        prefix: Option<&NormalizedPath>,
        query: Option<&mut query::DirectoryScan<'_>>,
        cancelled: &mut Cancel,
    ) -> Result<(), SourceDiscoveryError>
    where
        Cancel: FnMut() -> bool,
    {
        let maximum_output = self
            .limits
            .max_retained_path_bytes
            .saturating_mul(TRACKED_PATH_OUTPUT_MULTIPLIER)
            .clamp(MINIMUM_GIT_PATH_OUTPUT_BYTES, MAX_GIT_PATH_OUTPUT_BYTES);
        let paths = git_tracked_paths(repository_root, maximum_output, cancelled)?;
        self.add_tracked(
            repository_root,
            prefix,
            paths.as_deref().unwrap_or_default(),
            cancelled,
        )?;
        if let Some(scan) = query {
            scan.record_tracked(repository_root, paths, maximum_output);
        }
        Ok(())
    }

    fn add_tracked(
        &mut self,
        repository_root: &Path,
        prefix: Option<&NormalizedPath>,
        paths: &[String],
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), SourceDiscoveryError> {
        for local in paths {
            if cancelled() {
                return Err(SourceDiscoveryError::Cancelled);
            }
            let raw = prefixed_path(prefix, Path::new(local))?;
            // The walk already admitted this exact path under this collector's
            // policy. A duplicate never updates its row or exclusion evidence.
            if self.sources.contains_key(&raw) || is_internal_path(&raw) {
                continue;
            }
            let actual = repository_root.join(local);
            let metadata = match fs::symlink_metadata(actual) {
                Ok(metadata) if metadata.file_type().is_file() => metadata,
                Ok(_) | Err(_) => continue,
            };
            if self.under_tree_marker(&raw)? {
                continue;
            }
            self.add(raw, metadata.len())?;
        }
        Ok(())
    }

    fn under_tree_marker(&self, path: &NormalizedPath) -> Result<bool, SourceDiscoveryError> {
        // A tracked filename can still be admitted independently of a directory
        // glob. Apply the existing file policy in add, and inspect only markers
        // above the directory where the source walk stopped.
        let parent = Path::new(path.as_str()).parent().unwrap_or(Path::new(""));
        let mut directory = self.project_root.to_owned();
        for component in marker_parent_in_scope(self.policy, parent).components() {
            directory.push(component);
            if has_ignore_marker(self.project_root, &directory)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn add(&mut self, path: NormalizedPath, byte_size: u64) -> Result<(), SourceDiscoveryError> {
        if is_internal_path(&path) || self.sources.contains_key(&path) {
            return Ok(());
        }
        if self.policy.excludes(path.as_str())
            || self.ignored_by_marker_patterns(Path::new(path.as_str()))?
        {
            self.excluded_paths = self.excluded_paths.saturating_add(1);
            return Ok(());
        }
        if !self.policy.supports_path(path.as_str()) {
            return Ok(());
        }
        self.insert(path, byte_size)
    }

    fn insert(&mut self, path: NormalizedPath, byte_size: u64) -> Result<(), SourceDiscoveryError> {
        let source = DiscoveredSource::new(path, byte_size);
        let next_retained = self
            .retained_bytes
            .checked_add(source.modeled_retained_bytes())
            .ok_or(SourceDiscoveryError::Limit)?;
        if self.sources.len() >= self.limits.max_files
            || next_retained > self.limits.max_retained_path_bytes
        {
            return Err(SourceDiscoveryError::Limit);
        }
        self.sources.insert(
            source.path,
            CollectedFile {
                bytes: byte_size,
                walk: self.walk,
            },
        );
        self.retained_bytes = next_retained;
        Ok(())
    }

    // Unix permits literal backslashes. Several physical spellings can normalize
    // to one identity. Keep the first sorted walk entry, including across Git passes.
    fn insert_walk_file(
        &mut self,
        path: &NormalizedPath,
        physical: &Path,
    ) -> Result<(), SourceDiscoveryError> {
        let relative = physical
            .strip_prefix(self.project_root)
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let canonical = Path::new(path.as_str());
        let alternate = cfg!(unix) && relative.as_os_str().as_encoded_bytes().contains(&b'\\');
        let previous = self.sources.get(path);
        if let Some(prior) = previous
            && (prior.walk != self.walk
                || relative
                    >= self
                        .alternate_spellings
                        .get(path)
                        .map_or(canonical, AsRef::as_ref))
        {
            return Ok(());
        }
        let metadata =
            fs::symlink_metadata(physical).map_err(|error| listed_entry_error(&error))?;
        if !metadata.is_file() {
            return Err(SourceDiscoveryError::Changed);
        }
        if previous.is_none() {
            self.insert(path.clone(), metadata.len())?;
            if !alternate {
                return Ok(());
            }
        }
        let record = self
            .sources
            .get_mut(path)
            .ok_or(SourceDiscoveryError::Walk)?;
        let old_bytes = self
            .alternate_spellings
            .remove(path)
            .map_or(0, |old| 128 + path.as_str().len() + old.as_os_str().len());
        self.alternate_bytes -= old_bytes;
        if alternate {
            let cost = 128 + path.as_str().len() + relative.as_os_str().len();
            if cost > self.alternate_limit.saturating_sub(self.alternate_bytes) {
                self.alternate_exhausted = true;
                return Err(SourceDiscoveryError::ResourceLimit);
            }
            self.alternate_bytes += cost;
            self.alternate_spellings
                .insert(path.clone(), relative.into());
        }
        record.bytes = metadata.len();
        Ok(())
    }

    fn finish(
        self,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence), SourceDiscoveryError> {
        let mut output = Vec::new();
        output
            .try_reserve_exact(self.sources.len())
            .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
        output.extend(
            self.sources
                .into_iter()
                .map(|(path, file)| DiscoveredSource::new(path, file.bytes)),
        );
        Ok((
            output,
            SourceExclusionEvidence {
                excluded_paths: self.excluded_paths,
                excluded_trees: self.excluded_trees.load(Ordering::Relaxed),
            },
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NestedRepositoryKind {
    Submodule,
    Embedded,
}

struct NestedRepository {
    path: NormalizedPath,
    kind: NestedRepositoryKind,
}

#[derive(Clone, Copy)]
struct NestedRepositoryScan<'a> {
    root: &'a Path,
    policy: &'a DiscoveryPolicy,
    limits: DiscoveryLimits,
}

impl NestedRepositoryKind {
    fn allowed_at(self, policy: &DiscoveryPolicy, path: &NormalizedPath) -> bool {
        let enabled = match self {
            Self::Submodule => policy.index_submodules(),
            Self::Embedded => policy.index_embedded_repositories(),
        };
        // A Unix backslash spelling can redirect the nested walk to a different
        // physical directory. Never start a walk inside a policy-pruned tree.
        let target = Path::new(path.as_str());
        enabled && marker_parent_in_scope(policy, target) == target
    }
}

fn find_nested_repositories<Cancel>(
    input: NestedRepositoryScan<'_>,
    mut query: Option<&mut query::DirectoryScan<'_>>,
    cancelled: &mut Cancel,
) -> Result<Vec<NestedRepository>, SourceDiscoveryError>
where
    Cancel: FnMut() -> bool,
{
    let NestedRepositoryScan {
        root,
        policy,
        limits,
    } = input;
    let submodules = read_gitmodule_paths(root)?;
    let maximum_directories = limits
        .max_files
        .saturating_mul(NESTED_DIRECTORY_MULTIPLIER)
        .clamp(
            MIN_NESTED_DIRECTORY_SCAN_LIMIT,
            MAX_NESTED_DIRECTORY_SCAN_LIMIT,
        );
    let mut stack = vec![root.to_path_buf()];
    let mut scanned = 0_usize;
    let mut repositories = BTreeMap::<NormalizedPath, NestedRepositoryKind>::new();
    let discovery = NestedDirectoryDiscovery {
        root,
        policy,
        submodules: &submodules,
    };
    while let Some(directory) = stack.pop() {
        if cancelled() {
            return Err(SourceDiscoveryError::Cancelled);
        }
        scanned = scanned.checked_add(1).ok_or(SourceDiscoveryError::Limit)?;
        if scanned > maximum_directories {
            return Err(SourceDiscoveryError::Limit);
        }
        let mut children = nested_child_directories(&directory, query.as_deref_mut(), cancelled)?;
        children.sort_unstable();
        for path in children.into_iter().rev() {
            if cancelled() {
                return Err(SourceDiscoveryError::Cancelled);
            }
            let Some((normalized, kind)) = discovery.candidate(&path)? else {
                continue;
            };
            if let Some(kind) = kind {
                repositories.insert(normalized, kind);
            }
            stack.push(path);
        }
    }
    Ok(repositories
        .into_iter()
        .map(|(path, kind)| NestedRepository { path, kind })
        .collect())
}

fn nested_child_directories(
    directory: &Path,
    query: Option<&mut query::DirectoryScan<'_>>,
    cancelled: &mut impl FnMut() -> bool,
) -> Result<Vec<PathBuf>, SourceDiscoveryError> {
    if let Some(query) = query {
        return query.child_directories(directory, cancelled);
    }
    let mut children = Vec::new();
    for entry in fs::read_dir(directory).map_err(|_| SourceDiscoveryError::Walk)? {
        let entry = entry.map_err(|_| SourceDiscoveryError::Walk)?;
        if cancelled() {
            return Err(SourceDiscoveryError::Cancelled);
        }
        if entry
            .file_type()
            .map_err(|_| SourceDiscoveryError::Walk)?
            .is_dir()
        {
            children.push(entry.path());
        }
    }
    Ok(children)
}

struct NestedDirectoryDiscovery<'a> {
    root: &'a Path,
    policy: &'a DiscoveryPolicy,
    submodules: &'a BTreeSet<NormalizedPath>,
}

impl NestedDirectoryDiscovery<'_> {
    fn candidate(
        &self,
        path: &Path,
    ) -> Result<Option<(NormalizedPath, Option<NestedRepositoryKind>)>, SourceDiscoveryError> {
        let relative = path
            .strip_prefix(self.root)
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let raw = relative.to_str().ok_or(SourceDiscoveryError::NonUtf8Path)?;
        let normalized =
            NormalizedPath::parse(raw).map_err(|_| SourceDiscoveryError::InvalidPath)?;
        if is_internal_path(&normalized)
            || policy_excludes_directory(self.policy, normalized.as_str())
            || has_ignore_marker(self.root, path)?
        {
            return Ok(None);
        }
        let kind = nested_repository_kind(path, &normalized, self.submodules);
        Ok(Some((normalized, kind)))
    }
}

fn nested_repository_kind(
    path: &Path,
    normalized: &NormalizedPath,
    submodules: &BTreeSet<NormalizedPath>,
) -> Option<NestedRepositoryKind> {
    let metadata = fs::symlink_metadata(path.join(GIT_DIRECTORY)).ok()?;
    let file_type = metadata.file_type();
    if !file_type.is_dir() && !file_type.is_file() {
        return None;
    }
    Some(if submodules.contains(normalized) {
        NestedRepositoryKind::Submodule
    } else {
        NestedRepositoryKind::Embedded
    })
}

fn read_gitmodule_paths(root: &Path) -> Result<BTreeSet<NormalizedPath>, SourceDiscoveryError> {
    let path = root.join(".gitmodules");
    let metadata = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) | Err(_) => return Ok(BTreeSet::new()),
    };
    if metadata.len() > MAX_GITMODULES_BYTES {
        return Err(SourceDiscoveryError::Limit);
    }
    let file = fs::File::open(path).map_err(|_| SourceDiscoveryError::Walk)?;
    let mut bytes = Vec::new();
    let reserve = usize::try_from(metadata.len()).map_err(|_| SourceDiscoveryError::Limit)?;
    bytes
        .try_reserve_exact(reserve)
        .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
    file.take(MAX_GITMODULES_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| SourceDiscoveryError::Walk)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_GITMODULES_BYTES {
        return Err(SourceDiscoveryError::Limit);
    }
    let source = std::str::from_utf8(&bytes).map_err(|_| SourceDiscoveryError::Walk)?;
    let mut paths = BTreeSet::new();
    for line in source.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        if key.trim() != "path" {
            continue;
        }
        let path =
            NormalizedPath::parse(value.trim()).map_err(|_| SourceDiscoveryError::InvalidPath)?;
        paths.insert(path);
    }
    Ok(paths)
}

fn git_tracked_paths<Cancel>(
    root: &Path,
    maximum_output: u64,
    cancelled: &mut Cancel,
) -> Result<Option<Vec<String>>, SourceDiscoveryError>
where
    Cancel: FnMut() -> bool,
{
    let Some(output) = git_output(
        root,
        &["ls-files", "-z", "--cached"],
        maximum_output,
        cancelled,
    )?
    else {
        return Ok(None);
    };
    let mut paths = Vec::new();
    for raw in output
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = std::str::from_utf8(raw).map_err(|_| SourceDiscoveryError::NonUtf8Path)?;
        paths
            .try_reserve(1)
            .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
        paths.push(path.to_owned());
    }
    Ok(Some(paths))
}

struct WalkFilter {
    project_root: PathBuf,
    root: PathBuf,
    prefix: Option<NormalizedPath>,
    policy: DiscoveryPolicy,
    nested_roots: BTreeSet<NormalizedPath>,
    excluded_trees: Arc<AtomicU64>,
}

fn internal_name(name: &OsStr) -> bool {
    name == GIT_DIRECTORY
        || name == CODEVETRA_DIRECTORY
        || name == LEGACY_DIRECTORY
        || name == CODEVETRA_ADMISSION_LOCK
}

impl WalkFilter {
    fn includes_path(
        &self,
        absolute: &Path,
        name: &OsStr,
        is_directory: bool,
    ) -> Result<bool, SourceDiscoveryError> {
        if internal_name(name) {
            return Ok(false);
        }
        if let Ok(local) = absolute.strip_prefix(&self.root)
            && let Ok(path) = prefixed_path(self.prefix.as_ref(), local)
        {
            if !is_directory {
                return Ok(!self.policy.excludes(path.as_str()));
            }
            if self.nested_roots.contains(&path) {
                return Ok(false);
            }
            if policy_prunes_directory(&self.policy, path.as_str()) {
                self.excluded_trees.fetch_add(1, Ordering::Relaxed);
                return Ok(false);
            }
        }
        Ok(!is_directory || !has_ignore_marker(&self.project_root, absolute)?)
    }
}

fn prefixed_path(
    prefix: Option<&NormalizedPath>,
    local: &Path,
) -> Result<NormalizedPath, SourceDiscoveryError> {
    let local = local.to_str().ok_or(SourceDiscoveryError::NonUtf8Path)?;
    let raw = prefix.map_or_else(
        || local.to_owned(),
        |prefix| format!("{}/{local}", prefix.as_str()),
    );
    NormalizedPath::parse(&raw).map_err(|_| SourceDiscoveryError::InvalidPath)
}

fn policy_excludes_directory(policy: &DiscoveryPolicy, directory: &str) -> bool {
    policy.excludes(directory) || policy.excludes(&format!("{directory}/.codevetra-probe"))
}

fn policy_prunes_directory(policy: &DiscoveryPolicy, directory: &str) -> bool {
    // A project negation can select a descendant, so those trees remain live.
    !policy.has_exclude_negations() && policy_excludes_directory(policy, directory)
}

// Normalization and Git restoration can reach a path without entering each
// of its ancestors in the source walk. Markers at or below its first pruned
// directory are outside the observation; markers above it still apply.
fn marker_parent_in_scope<'a>(policy: &DiscoveryPolicy, parent: &'a Path) -> &'a Path {
    if policy.has_exclude_negations() {
        return parent;
    }
    let mut in_scope = parent;
    for directory in parent.ancestors() {
        if let Some(above) = directory.parent()
            && directory
                .to_str()
                .is_some_and(|name| policy_excludes_directory(policy, name))
        {
            in_scope = above;
        }
    }
    in_scope
}

fn is_internal_path(path: &NormalizedPath) -> bool {
    path.as_str().split('/').next().is_some_and(|component| {
        matches!(
            component,
            GIT_DIRECTORY | CODEVETRA_DIRECTORY | LEGACY_DIRECTORY | CODEVETRA_ADMISSION_LOCK
        )
    })
}

fn ignore_marker_path(directory: &Path) -> std::path::PathBuf {
    let canonical = directory.join(CODEVETRA_IGNORE_MARKER);
    if canonical.exists() {
        canonical
    } else {
        directory.join(".cartographignore")
    }
}

/// Whether this directory carries an empty `.codevetraignore` tree marker.
///
/// An empty marker keeps its v1 meaning: exclude this directory tree outright.
/// A marker with patterns is instead honored as a gitignore-semantics ignore
/// file, so a project can skip `benches/**` without losing the whole directory.
fn has_ignore_marker(root: &Path, directory: &Path) -> Result<bool, SourceDiscoveryError> {
    let marker = ignore_marker_path(directory);
    match fs::metadata(&marker) {
        Ok(meta) if meta.is_file() => {
            Ok(!ignore_marker_carries_patterns(root, &marker, meta.len())?)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        process::Command,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use tempfile::tempdir;

    use super::*;
    use crate::NestedRepositoryPolicy;

    #[test]
    fn tracked_marker_rules_are_reloaded_after_leaving_their_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        for sibling in ["a", "b"] {
            let dir = fixture.path().join(sibling);
            fs::create_dir(&dir)?;
            fs::write(dir.join(CODEVETRA_IGNORE_MARKER), "hidden.rs\n")?;
        }
        let source = SourceRoot::open(fixture.path())?;
        let mut collector =
            SourceCollector::new(source.canonical_path(), source.discovery_policy(), limits());
        assert!(collector.ignored_by_marker_patterns(Path::new("a/hidden.rs"))?);
        assert!(collector.ignored_by_marker_patterns(Path::new("b/hidden.rs"))?);
        fs::write(
            fixture.path().join("a").join(CODEVETRA_IGNORE_MARKER),
            "other.rs\n",
        )?;
        assert!(!collector.ignored_by_marker_patterns(Path::new("a/hidden.rs"))?);
        assert!(collector.ignored_by_marker_patterns(Path::new("a/other.rs"))?);
        Ok(())
    }

    #[test]
    fn a_marker_that_grows_past_its_reported_size_cannot_admit_patterns()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write as _;
        let fixture = tempdir()?;
        let path = fixture.path().join(CODEVETRA_IGNORE_MARKER);
        fs::write(&path, "keep.rs\n")?;
        let observed = fs::metadata(&path)?.len();
        let mut writer = fs::OpenOptions::new().append(true).open(&path)?;
        writer.write_all(&vec![b'x'; usize::try_from(MAX_IGNORE_MARKER_BYTES)?])?;
        drop(writer);
        assert!(matches!(
            ignore_marker_carries_patterns(fixture.path(), &path, observed),
            Err(SourceDiscoveryError::IgnoreMarkerTooLarge(_))
        ));
        Ok(())
    }

    const DISCOVERY_FILES: usize = 32;
    const DISCOVERY_PATH_BYTES: u64 = 64 * 1024;

    fn limits() -> DiscoveryLimits {
        match DiscoveryLimits::new(DISCOVERY_FILES, DISCOVERY_PATH_BYTES) {
            Ok(limits) => limits,
            Err(error) => panic!("test discovery limits were invalid: {error}"),
        }
    }

    #[test]
    fn discovery_is_sorted_gitignore_aware_and_honors_codevetra_markers() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create discovery fixture: {error}"),
        };
        let root = directory.path();
        assert!(fs::create_dir(root.join(".git")).is_ok());
        assert!(fs::create_dir_all(root.join("src/ignored-tree")).is_ok());
        assert!(fs::create_dir_all(root.join("src/marker-tree")).is_ok());
        assert!(fs::create_dir_all(root.join(".codevetra")).is_ok());
        assert!(fs::write(root.join(".gitignore"), "src/ignored-tree/\n").is_ok());
        assert!(fs::write(root.join("src/z.ts"), "export const z = 1;\n").is_ok());
        assert!(fs::write(root.join("src/a.tsx"), "export const A = () => <div />;\n").is_ok());
        assert!(fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").is_ok());
        assert!(fs::write(root.join("src/readme.md"), "not native yet\n").is_ok());
        assert!(fs::write(root.join("src/ignored-tree/no.ts"), "ignored\n").is_ok());
        assert!(fs::write(root.join("src/marker-tree/.codevetraignore"), "\n").is_ok());
        assert!(fs::write(root.join("src/marker-tree/no.js"), "ignored\n").is_ok());
        assert!(fs::write(root.join(".codevetra/secret.ts"), "ignored\n").is_ok());
        // Internal admission must be excluded independently of extension detection
        // and installer-created ignore patterns, including malformed directories.
        assert!(fs::create_dir(root.join(".codevetra.lock")).is_ok());
        assert!(fs::write(root.join(".codevetra.lock/secret.ts"), "ignored\n").is_ok());
        assert!(is_internal_path(
            &NormalizedPath::parse(".codevetra.lock")
                .unwrap_or_else(|error| panic!("invalid fixture: {error}"))
        ));

        let source_root = match SourceRoot::open(root) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open discovery root: {error}"),
        };
        let sources = match source_root.discover(limits()) {
            Ok(sources) => sources,
            Err(error) => panic!("discovery failed: {error}"),
        };
        let paths = sources
            .iter()
            .map(|source| source.path().as_str())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["Cargo.toml", "src/a.tsx", "src/z.ts"]);
        assert!(sources.iter().all(|source| source.byte_size() > 0));
    }

    #[test]
    fn exclusion_negation_rescues_a_path_inside_an_excluded_directory() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create exclusion fixture: {error}"),
        };
        let root = directory.path();
        assert!(fs::create_dir_all(root.join("benches/src")).is_ok());
        assert!(fs::write(root.join("keep.ts"), "export const keep = 1;\n").is_ok());
        assert!(fs::write(root.join("benches/harness.ts"), "export const bench = 1;\n").is_ok());
        assert!(fs::write(root.join("benches/src/lib.ts"), "export const lib = 1;\n").is_ok());

        let excluded = discover_with_excludes(root, &["benches/**".to_owned()]);
        assert_eq!(excluded, ["keep.ts"], "an excluded tree must be skipped");

        // Excluding a directory to dodge one file must not throw away the rest
        // of it, so a `!` pattern re-includes a path inside that directory.
        let rescued = discover_with_excludes(
            root,
            &["benches/**".to_owned(), "!benches/src/lib.ts".to_owned()],
        );
        assert_eq!(rescued, ["benches/src/lib.ts", "keep.ts"]);
    }

    #[test]
    fn configured_source_namespace_rescues_artifact_modules_without_generated_output() {
        let directory = tempdir().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let root = directory.path();
        for path in ["src/artifacts/native/neighbor.rs", "artifacts/generated.rs"] {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap_or(root))
                .unwrap_or_else(|error| panic!("fixture directory failed: {error}"));
            fs::write(path, "pub fn retained() {}\n")
                .unwrap_or_else(|error| panic!("fixture source failed: {error}"));
        }
        assert_eq!(discover_with_excludes(root, &[]), [] as [String; 0]);
        assert_eq!(
            discover_with_excludes(root, &["!src/artifacts/**".to_owned()]),
            ["src/artifacts/native/neighbor.rs"]
        );
    }

    #[test]
    fn pattern_ignore_files_exclude_while_an_empty_marker_still_drops_the_tree() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create marker fixture: {error}"),
        };
        let root = directory.path();
        assert!(fs::create_dir_all(root.join("benches")).is_ok());
        assert!(fs::write(root.join("keep.ts"), "export const keep = 1;\n").is_ok());
        assert!(fs::write(root.join("benches/harness.ts"), "export const bench = 1;\n").is_ok());

        // A marker carrying patterns is a gitignore-semantics ignore file.
        assert!(
            fs::write(
                root.join(CODEVETRA_IGNORE_MARKER),
                "# skip the harness\nbenches/**\n"
            )
            .is_ok()
        );
        assert_eq!(discover_with_excludes(root, &[]), ["keep.ts"]);

        // An empty marker keeps its v1 meaning: drop this tree outright.
        assert!(fs::write(root.join(CODEVETRA_IGNORE_MARKER), "\n").is_ok());
        assert_eq!(discover_with_excludes(root, &[]), [] as [String; 0]);
    }

    #[test]
    fn policy_pruned_directories_skip_marker_reads_during_discovery_and_verification()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        let root = fixture.path();
        run_git(root, &["init", "--quiet"]);
        fs::create_dir_all(root.join("omitted/child"))?;
        fs::write(root.join("keep.rs"), "fn keep() {}")?;
        fs::write(root.join("omitted/child/tracked.rs"), "fn tracked() {}")?;
        run_git(root, &["add", "--force", "--", "omitted/child/tracked.rs"]);
        let source = SourceRoot::open_with_policy(
            root,
            DiscoveryPolicy::new(
                &["omitted/**".into()],
                NestedRepositoryPolicy::new(true, true),
            )?,
        )?;
        let expected =
            source.discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false))?;
        assert_eq!(
            expected
                .0
                .iter()
                .map(|file| file.path().as_str())
                .collect::<Vec<_>>(),
            ["keep.rs"]
        );
        assert_eq!(
            (expected.1.excluded_trees(), expected.1.excluded_paths()),
            (1, 1)
        );
        for marker in [
            "omitted/.codevetraignore",
            "omitted/child/.cartographignore",
        ] {
            assert_marker_outside_walk(&source, &root.join(marker), &expected)?;
        }
        Ok(())
    }

    fn assert_marker_outside_walk(
        source: &SourceRoot,
        marker: &Path,
        expected: &(Vec<DiscoveredSource>, SourceExclusionEvidence),
    ) -> Result<(), Box<dyn std::error::Error>> {
        for reuse in [true, false] {
            let (_, _, cached, witness) =
                QueryDiscovery::with_listing_reuse(source.clone(), limits(), reuse)
                    .observe(|| false)?;
            fs::File::create(marker)?.set_len(MAX_IGNORE_MARKER_BYTES + 1)?;
            let full =
                source.discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false));
            let opening = cached
                .observe(|| false)
                .map(|(files, evidence, _, _)| (files, evidence));
            let closing = cached
                .verify(&witness, || false)
                .map(|(files, evidence, _)| (files, evidence));
            for outcome in [full, opening, closing] {
                assert_eq!(outcome.as_ref(), Ok(expected));
            }
            fs::remove_file(marker)?;
        }
        Ok(())
    }

    fn exact_directory_exclusion(root: &Path) -> Result<SourceRoot, Box<dyn std::error::Error>> {
        let policy =
            DiscoveryPolicy::new(&["omitted".into()], NestedRepositoryPolicy::new(true, true))?;
        Ok(SourceRoot::open_with_policy(root, policy)?)
    }

    #[test]
    fn directory_only_exclusions_keep_independently_eligible_tracked_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        let root = fixture.path();
        run_git(root, &["init", "--quiet"]);
        fs::create_dir_all(root.join("omitted/child"))?;
        fs::write(root.join(".codevetraignore"), "blocked.rs\n")?;
        for file in ["keep.rs", "blocked.rs"] {
            fs::write(root.join("omitted/child").join(file), "fn example() {}")?;
        }
        run_git(
            root,
            &[
                "add",
                "--force",
                "--",
                "omitted/child/keep.rs",
                "omitted/child/blocked.rs",
            ],
        );
        let source = exact_directory_exclusion(root)?;
        let expected =
            source.discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false))?;
        assert_eq!(
            expected
                .0
                .iter()
                .map(|f| f.path().as_str())
                .collect::<Vec<_>>(),
            ["omitted/child/keep.rs"]
        );
        assert_eq!(
            (expected.1.excluded_trees(), expected.1.excluded_paths()),
            (1, 1)
        );
        assert_marker_outside_walk(&source, &root.join("omitted/.codevetraignore"), &expected)?;
        assert_marker_outside_walk(
            &source,
            &root.join("omitted/child/.cartographignore"),
            &expected,
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_literal_backslash_file_preserves_its_admission_without_reading_a_pruned_marker()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        let root = fixture.path();
        fs::create_dir(root.join("omitted"))?;
        fs::write(root.join(r"omitted\outside.rs"), "fn outside() {}")?;
        let source = exact_directory_exclusion(root)?;
        let expected =
            source.discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false))?;
        assert_eq!(
            expected
                .0
                .iter()
                .map(|f| f.path().as_str())
                .collect::<Vec<_>>(),
            ["omitted/outside.rs"]
        );
        assert_marker_outside_walk(&source, &root.join("omitted/.cartographignore"), &expected)
    }

    #[cfg(unix)]
    #[test]
    fn a_nested_repository_alias_cannot_restart_a_walk_inside_a_pruned_tree()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        let root = fixture.path();
        fs::create_dir_all(root.join(r"omitted\module").join(".git"))?;
        fs::create_dir_all(root.join("omitted/module"))?;
        fs::write(root.join("keep.rs"), "fn keep() {}")?;
        fs::write(root.join("omitted/module/other.rs"), "fn other() {}")?;
        let source = exact_directory_exclusion(root)?;
        let expected =
            source.discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false))?;
        assert_eq!(
            expected
                .0
                .iter()
                .map(|f| f.path().as_str())
                .collect::<Vec<_>>(),
            ["keep.rs"]
        );
        assert_marker_outside_walk(&source, &root.join("omitted/.codevetraignore"), &expected)
    }

    #[test]
    fn a_directory_needed_for_a_reincluded_file_still_checks_its_marker()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempdir()?;
        let root = fixture.path();
        fs::create_dir(root.join("omitted"))?;
        fs::write(root.join("omitted/keep.rs"), "fn example() {}")?;
        let policy = DiscoveryPolicy::new(
            &["omitted/**".into(), "!omitted/keep.rs".into()],
            NestedRepositoryPolicy::new(true, true),
        )?;
        let source = SourceRoot::open_with_policy(root, policy)?;
        let (admitted, _, next, witness) =
            QueryDiscovery::new(source.clone(), limits()).observe(|| false)?;
        assert_eq!(
            admitted
                .iter()
                .map(|row| row.path().as_str())
                .collect::<Vec<_>>(),
            ["omitted/keep.rs"]
        );
        fs::File::create(root.join("omitted/.codevetraignore"))?
            .set_len(MAX_IGNORE_MARKER_BYTES + 1)?;
        for error in [
            source.discover(limits()).err(),
            next.observe(|| false).err(),
            next.verify(&witness, || false).err(),
        ] {
            assert!(matches!(
                error,
                Some(SourceDiscoveryError::IgnoreMarkerTooLarge(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn discovery_reports_what_configured_exclusions_skipped() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create exclusion-evidence fixture: {error}"),
        };
        let root = directory.path();
        assert!(fs::create_dir_all(root.join("vendored")).is_ok());
        assert!(fs::write(root.join("keep.ts"), "export const keep = 1;\n").is_ok());
        assert!(fs::write(root.join("vendored/copy.ts"), "export const copy = 1;\n").is_ok());

        let policy = match DiscoveryPolicy::new(
            &["vendored/**".to_owned()],
            NestedRepositoryPolicy::new(false, false),
        ) {
            Ok(policy) => policy,
            Err(error) => panic!("exclusion policy failed: {error}"),
        };
        let source_root = match SourceRoot::open_with_policy(root, policy) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open exclusion root: {error}"),
        };
        let (sources, evidence) = match source_root
            .discover_with_evidence(SourceDiscoveryOptions::new(limits(), || false))
        {
            Ok(result) => result,
            Err(error) => panic!("discovery failed: {error}"),
        };
        assert_eq!(sources.len(), 1);
        // A partial index must never look complete.
        assert!(
            evidence.excluded_trees() > 0 || evidence.excluded_paths() > 0,
            "an exclusion must report itself"
        );
    }

    fn discover_with_excludes(root: &Path, excludes: &[String]) -> Vec<String> {
        let policy = match DiscoveryPolicy::new(excludes, NestedRepositoryPolicy::new(false, false))
        {
            Ok(policy) => policy,
            Err(error) => panic!("exclusion policy failed: {error}"),
        };
        let source_root = match SourceRoot::open_with_policy(root, policy) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open exclusion root: {error}"),
        };
        match source_root.discover(limits()) {
            Ok(sources) => sources
                .iter()
                .map(|source| source.path().as_str().to_owned())
                .collect(),
            Err(error) => panic!("discovery failed: {error}"),
        }
    }

    #[test]
    fn discovery_fails_closed_on_limits_and_cancellation() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create discovery fixture: {error}"),
        };
        assert!(fs::write(directory.path().join("one.ts"), "const one = 1;\n").is_ok());
        assert!(fs::write(directory.path().join("two.ts"), "const two = 2;\n").is_ok());
        let source_root = match SourceRoot::open(directory.path()) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open discovery root: {error}"),
        };
        let one_file = match DiscoveryLimits::new(1, DISCOVERY_PATH_BYTES) {
            Ok(limits) => limits,
            Err(error) => panic!("test discovery limits were invalid: {error}"),
        };
        assert_eq!(
            source_root.discover(one_file),
            Err(SourceDiscoveryError::Limit)
        );

        let polls = AtomicUsize::new(0);
        let result = source_root
            .discover_with_cancellation(SourceDiscoveryOptions::new(limits(), || {
                polls.fetch_add(1, Ordering::AcqRel) > 0
            }));
        assert_eq!(result, Err(SourceDiscoveryError::Cancelled));
    }

    #[test]
    fn unsupported_markdown_does_not_consume_native_file_limits() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create discovery fixture: {error}"),
        };
        let docs = directory.path().join("docs");
        assert!(fs::create_dir(&docs).is_ok());
        for index in 0..=DISCOVERY_FILES {
            assert!(fs::write(docs.join(format!("note-{index:02}.md")), "plain prose\n").is_ok());
        }
        assert!(
            fs::write(
                directory.path().join("zz-native.ts"),
                "export const native = true;\n"
            )
            .is_ok()
        );
        let source_root = match SourceRoot::open(directory.path()) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open discovery root: {error}"),
        };
        let one_file = match DiscoveryLimits::new(1, DISCOVERY_PATH_BYTES) {
            Ok(limits) => limits,
            Err(error) => panic!("test discovery limits were invalid: {error}"),
        };
        let sources = match source_root.discover(one_file) {
            Ok(sources) => sources,
            Err(error) => panic!("plain Markdown exhausted native discovery: {error}"),
        };
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].path().as_str(), "zz-native.ts");
    }

    #[test]
    fn root_marker_opts_the_entire_project_out() {
        let directory = match tempdir() {
            Ok(directory) => directory,
            Err(error) => panic!("could not create discovery fixture: {error}"),
        };
        assert!(fs::write(directory.path().join(CODEVETRA_IGNORE_MARKER), "\n").is_ok());
        assert!(fs::write(directory.path().join("visible.ts"), "const value = 1;\n").is_ok());
        let source_root = match SourceRoot::open(directory.path()) {
            Ok(source_root) => source_root,
            Err(error) => panic!("could not open discovery root: {error}"),
        };
        assert_eq!(source_root.discover(limits()), Ok(Vec::new()));
    }

    #[test]
    fn discovery_restores_tracked_ignored_and_local_ignore_negation_then_applies_config_excludes() {
        let directory = tempdir().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let root = directory.path();
        run_git(root, &["init", "--initial-branch=main"]);
        assert!(fs::write(root.join("tracked.ts"), "export const tracked = 1;\n").is_ok());
        run_git(root, &["add", "tracked.ts"]);
        assert!(fs::write(root.join("ignored.ts"), "export const ignored = 1;\n").is_ok());
        assert!(fs::write(root.join("restored.ts"), "export const restored = 1;\n").is_ok());
        assert!(fs::write(root.join(".gitignore"), "*.ts\n").is_ok());
        assert!(fs::write(root.join(".ignore"), "!restored.ts\n").is_ok());

        let source_root =
            SourceRoot::open(root).unwrap_or_else(|error| panic!("source root failed: {error}"));
        let paths = source_root
            .discover(limits())
            .unwrap_or_else(|error| panic!("tracked discovery failed: {error}"))
            .into_iter()
            .map(|source| source.path().as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["restored.ts", "tracked.ts"]);

        let policy = DiscoveryPolicy::new(
            &["tracked.ts".to_owned()],
            NestedRepositoryPolicy::new(true, true),
        )
        .unwrap_or_else(|error| panic!("custom discovery policy failed: {error}"));
        let source_root = SourceRoot::open_with_policy(root, policy)
            .unwrap_or_else(|error| panic!("custom source root failed: {error}"));
        let paths = source_root
            .discover(limits())
            .unwrap_or_else(|error| panic!("custom discovery failed: {error}"))
            .into_iter()
            .map(|source| source.path().as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["restored.ts"]);
    }

    #[test]
    fn nested_repository_policy_distinguishes_submodules_embedded_repos_and_parent_ignores() {
        let directory = tempdir().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let root = directory.path();
        run_git(root, &["init", "--initial-branch=main"]);
        assert!(fs::create_dir_all(root.join("modules/sub")).is_ok());
        assert!(fs::write(root.join("modules/sub/.git"), "gitdir: unavailable\n").is_ok());
        assert!(
            fs::write(
                root.join("modules/sub/sub.ts"),
                "export const submodule = true;\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                root.join(".gitmodules"),
                "[submodule \"modules/sub\"]\n  path = modules/sub\n  url = local\n"
            )
            .is_ok()
        );
        assert!(fs::create_dir_all(root.join("third_party_sdk")).is_ok());
        run_git(
            &root.join("third_party_sdk"),
            &["init", "--initial-branch=main"],
        );
        assert!(
            fs::write(
                root.join("third_party_sdk/sdk.ts"),
                "export const embedded = true;\n"
            )
            .is_ok()
        );
        assert!(fs::write(root.join(".gitignore"), "third_party_sdk/\n").is_ok());
        assert!(fs::create_dir_all(root.join(".private-worktrees/example")).is_ok());
        run_git(
            &root.join(".private-worktrees/example"),
            &["init", "--initial-branch=main"],
        );
        assert!(
            fs::write(
                root.join(".private-worktrees/example/private.ts"),
                "export const privateWorktree = true;\n"
            )
            .is_ok()
        );
        assert!(
            fs::write(
                root.join(".gitignore"),
                "third_party_sdk/\n.private-worktrees/\n"
            )
            .is_ok()
        );

        assert_eq!(
            nested_paths(root, true, true),
            [
                ".private-worktrees/example/private.ts",
                "modules/sub/sub.ts",
                "third_party_sdk/sdk.ts"
            ]
        );
        assert_eq!(nested_paths(root, true, false), ["modules/sub/sub.ts"]);
        assert_eq!(nested_paths(root, false, true), [] as [String; 0]);
        assert_eq!(
            nested_paths_with_excludes(root, true, true, &[".private-worktrees/**".to_owned()]),
            ["modules/sub/sub.ts", "third_party_sdk/sdk.ts"]
        );
    }

    fn nested_paths(root: &Path, submodules: bool, embedded: bool) -> Vec<String> {
        nested_paths_with_excludes(root, submodules, embedded, &[])
    }

    fn nested_paths_with_excludes(
        root: &Path,
        submodules: bool,
        embedded: bool,
        excludes: &[String],
    ) -> Vec<String> {
        let policy =
            DiscoveryPolicy::new(excludes, NestedRepositoryPolicy::new(submodules, embedded))
                .unwrap_or_else(|error| panic!("nested policy failed: {error}"));
        SourceRoot::open_with_policy(root, policy)
            .unwrap_or_else(|error| panic!("nested source root failed: {error}"))
            .discover(limits())
            .unwrap_or_else(|error| panic!("nested discovery failed: {error}"))
            .into_iter()
            .map(|source| source.path().as_str().to_owned())
            .collect()
    }

    fn run_git(root: &Path, arguments: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(arguments)
            .status()
            .unwrap_or_else(|error| panic!("git fixture failed: {error}"));
        assert!(status.success(), "git fixture returned {status}");
    }
}

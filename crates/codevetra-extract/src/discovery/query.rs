//! Query-only directory observations. Cache namespace and fixed source-policy
//! decisions. Git's tracked set and all hierarchical ignore decisions stay live.

use super::{
    DiscoveredSource, DiscoveryLimits, SourceCollector, SourceDiscoveryError,
    SourceDiscoveryOptions, SourceExclusionEvidence, SourceRoot, SourceStamp, WalkIgnores,
    WalkRequest, internal_name, is_internal_path, prefixed_path,
};
use codevetra_domain::NormalizedPath;
use ignore::gitignore::Gitignore;
mod witness;
use std::{
    collections::HashMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};
use witness::DirectoryInventory;
pub use witness::DiscoveryWitness;

/// Maximum modeled directory-listing storage per observation set.
pub(super) const CACHE_BYTES: usize = 16 * 1024 * 1024;
const DIRECTORY_BYTES: usize = 256;
const ENTRY_BYTES: usize = 128;

/// Directory entries observed under one canonical root, source policy and limit.
pub struct QueryDiscovery {
    root: SourceRoot,
    limits: DiscoveryLimits,
    directories: HashMap<PathBuf, Listing>,
    retained: usize,
    reuse_listings: bool,
    #[cfg(test)]
    pub(super) reads: usize,
}

#[derive(Clone)]
struct Listing {
    stamp: SourceStamp,
    entries: Arc<[Entry]>,
    child_directories: usize,
    charge: usize,
}

enum Entry {
    Directory(OsString),
    File {
        name: OsString,
        // Invalid source names fail only if the live ignore matcher admits them.
        path: Result<NormalizedPath, SourceDiscoveryError>,
        supported: bool,
    },
}

impl Entry {
    fn charge(&self) -> usize {
        match self {
            Self::Directory(name) => ENTRY_BYTES.saturating_add(name.capacity()),
            Self::File { name, path, .. } => ENTRY_BYTES
                .saturating_add(name.capacity())
                .saturating_add(path.as_ref().map_or(0, |path| path.as_str().len())),
        }
    }

    fn from_entry(
        root: &SourceRoot,
        entry: &fs::DirEntry,
    ) -> Result<Option<Self>, SourceDiscoveryError> {
        let kind = entry
            .file_type()
            .map_err(|error| super::listed_entry_error(&error))?;
        let name = entry.file_name();
        if kind.is_dir() {
            return Ok(Some(Self::Directory(name)));
        }
        if !kind.is_file() || internal_name(&name) {
            return Ok(None);
        }
        let absolute = entry.path();
        let local = absolute
            .strip_prefix(root.canonical_path())
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let path = prefixed_path(None, local);
        let policy = root.discovery_policy();
        if path
            .as_ref()
            .is_ok_and(|path| is_internal_path(path) || policy.excludes(path.as_str()))
        {
            return Ok(None);
        }
        let supported = path
            .as_ref()
            .is_ok_and(|path| policy.supports_normalized_path(path));
        Ok(Some(Self::File {
            name,
            path,
            supported,
        }))
    }
}

impl QueryDiscovery {
    /// Start an empty observation bound to this exact root, policy and limits.
    #[must_use]
    pub fn new(root: SourceRoot, limits: DiscoveryLimits) -> Self {
        Self::with_listing_reuse(root, limits, true)
    }

    /// Set whether directory stamps can certify listings. Disabling reuse
    /// enumerates every visited directory on all observations and closing checks.
    #[must_use]
    pub fn with_listing_reuse(
        root: SourceRoot,
        limits: DiscoveryLimits,
        reuse_listings: bool,
    ) -> Self {
        Self {
            root,
            limits,
            directories: HashMap::new(),
            retained: 0,
            reuse_listings,
            #[cfg(test)]
            reads: 0,
        }
    }

    fn empty(&self) -> Self {
        Self::with_listing_reuse(self.root.clone(), self.limits, self.reuse_listings)
    }

    /// True when the canonical source root and discovery ceilings still match.
    #[must_use]
    pub fn matches_root(&self, root: &SourceRoot, limits: DiscoveryLimits) -> bool {
        self.root.canonical_path() == root.canonical_path() && self.limits == limits
    }

    /// Modeled storage charged to the owning runtime's observation budget.
    #[must_use]
    pub const fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// Discover the same candidates and exclusion evidence as the full walk.
    /// The returned observations contain only directories visited by this scan.
    /// A listing is eligible only when its stamp predates the racy-write cutoff
    /// both when recorded and when reused.
    ///
    /// # Errors
    /// Rejects cancellation, unsafe paths, traversal failures and exceeded limits.
    pub fn discover(
        &self,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence, Self), SourceDiscoveryError> {
        if !cfg!(unix) {
            let (files, evidence) = self
                .root
                .discover_with_evidence(SourceDiscoveryOptions::new(self.limits, cancelled))?;
            return Ok((files, evidence, self.empty()));
        }
        let cutoff = SystemTime::now().checked_sub(super::RACY_WRITE_WINDOW);
        self.discover_before(cutoff, &mut cancelled)
    }

    fn discover_before(
        &self,
        cutoff: Option<SystemTime>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence, Self), SourceDiscoveryError> {
        let mut scan = DirectoryScan {
            previous: self,
            next: self.empty(),
            cutoff,
            recording: None,
        };
        let (files, exclusions) = self.root.discover_sources(
            SourceDiscoveryOptions::new(self.limits, cancelled),
            Some(&mut scan),
        )?;
        Ok((files, exclusions, scan.next))
    }
}

pub(super) struct DirectoryScan<'a> {
    previous: &'a QueryDiscovery,
    next: QueryDiscovery,
    cutoff: Option<SystemTime>,
    recording: Option<DirectoryInventory>,
}

fn listed_directory_metadata(path: &Path) -> Result<fs::Metadata, SourceDiscoveryError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| super::listed_entry_error(&error))?;
    if metadata.is_dir() {
        Ok(metadata)
    } else {
        Err(SourceDiscoveryError::Changed)
    }
}

impl DirectoryScan<'_> {
    fn visit(
        &mut self,
        directory: &Path,
        directories_only: bool,
        cancelled: &mut impl FnMut() -> bool,
        mut visit: impl FnMut(&Entry) -> Result<(), SourceDiscoveryError>,
    ) -> Result<(), SourceDiscoveryError> {
        // Even a formerly plain ancestor may now be a symlink. Never read a
        // substituted tree through it or borrow its old namespace.
        let root = self.next.root.canonical_path();
        if !directory.starts_with(root) {
            return Err(SourceDiscoveryError::InvalidPath);
        }
        for ancestor in directory
            .ancestors()
            .skip(1)
            .take_while(|path| path.starts_with(root))
        {
            listed_directory_metadata(ancestor)?;
        }
        let metadata = listed_directory_metadata(directory)?;
        let stamp = self
            .cutoff
            .filter(|_| self.previous.reuse_listings)
            .and_then(|cutoff| {
                SourceStamp::directory(&metadata).filter(|stamp| stamp.settled(cutoff))
            });
        if let Some(stamp) = &stamp
            && let Some(listing) = self
                .next
                .directories
                .get(directory)
                .or_else(|| self.previous.directories.get(directory))
                .filter(|listing| listing.stamp == *stamp)
        {
            let count = if directories_only {
                listing.child_directories
            } else {
                listing.entries.len()
            };
            for entry in &listing.entries[..count] {
                check_cancelled(cancelled)?;
                visit(entry)?;
            }
            if !self.next.directories.contains_key(directory) {
                self.next.retain(directory, listing.clone());
            }
            return Ok(());
        }
        self.visit_uncached(directory, stamp, cancelled, visit)
    }

    fn visit_uncached(
        &mut self,
        directory: &Path,
        stamp: Option<SourceStamp>,
        cancelled: &mut impl FnMut() -> bool,
        mut visit: impl FnMut(&Entry) -> Result<(), SourceDiscoveryError>,
    ) -> Result<(), SourceDiscoveryError> {
        #[cfg(test)]
        {
            self.next.reads += 1;
        }
        if let Some(stale) = self.next.directories.remove(directory) {
            self.next.retained -= stale.charge;
        }
        let mut charge = DIRECTORY_BYTES.saturating_add(directory.as_os_str().len());
        let available = CACHE_BYTES.saturating_sub(self.next.retained);
        let mut entries = stamp
            .as_ref()
            .filter(|_| charge <= available)
            .map(|_| Vec::new());
        for raw in fs::read_dir(directory).map_err(|error| super::listed_entry_error(&error))? {
            check_cancelled(cancelled)?;
            let raw = raw.map_err(|error| super::listed_entry_error(&error))?;
            let Some(entry) = Entry::from_entry(&self.next.root, &raw)? else {
                continue;
            };
            visit(&entry)?;
            charge = charge.saturating_add(entry.charge());
            if charge > available {
                entries = None;
            } else if let Some(entries) = &mut entries {
                entries
                    .try_reserve(1)
                    .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
                entries.push(entry);
            }
        }
        if let (Some(stamp), Some(mut entries)) = (stamp, entries) {
            entries.sort_unstable_by_key(|entry| matches!(entry, Entry::File { .. }));
            let child_directories =
                entries.partition_point(|entry| matches!(entry, Entry::Directory(_)));
            self.next.retain(
                directory,
                Listing {
                    stamp,
                    entries: entries.into(),
                    child_directories,
                    charge,
                },
            );
        }
        Ok(())
    }

    pub(super) fn record_tracked(&mut self, root: &Path, paths: Option<Vec<String>>, maximum: u64) {
        if let Some(inventory) = &mut self.recording {
            inventory.record_git(root, paths, maximum);
        }
    }

    pub(super) fn child_directories(
        &mut self,
        directory: &Path,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Vec<PathBuf>, SourceDiscoveryError> {
        if self
            .recording
            .as_mut()
            .is_some_and(|inventory| inventory.nested_directory(directory).is_err())
        {
            self.recording = None;
        }
        let mut directories = Vec::new();
        self.visit(directory, true, cancelled, |entry| {
            if let Entry::Directory(name) = entry {
                directories
                    .try_reserve(1)
                    .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
                directories.push(directory.join(name));
            }
            Ok(())
        })?;
        Ok(directories)
    }

    pub(super) fn record_directory(&mut self, request: WalkRequest<'_>, directory: &Path) {
        if self
            .recording
            .as_mut()
            .is_some_and(|inventory| inventory.walk_directory(request, directory).is_err())
        {
            self.recording = None;
        }
    }

    pub(super) fn collect_walk(
        &mut self,
        collector: &mut SourceCollector<'_>,
        request: WalkRequest<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(), SourceDiscoveryError> {
        let mut matcher = WalkIgnores::new(collector.project_root, request.root)?;
        let filter = collector.walk_filter(request);
        let mut stack = vec![request.root.to_path_buf()];
        while let Some(directory) = stack.pop() {
            check_cancelled(cancelled)?;
            self.record_directory(request, &directory);
            self.walk_directory(
                collector,
                &filter,
                &mut matcher,
                &directory,
                cancelled,
                |child| {
                    stack
                        .try_reserve(1)
                        .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
                    stack.push(child);
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn walk_directory(
        &mut self,
        collector: &mut SourceCollector<'_>,
        filter: &super::WalkFilter,
        matcher: &mut WalkIgnores,
        directory: &Path,
        cancelled: &mut impl FnMut() -> bool,
        mut child_directory: impl FnMut(PathBuf) -> Result<(), SourceDiscoveryError>,
    ) -> Result<(), SourceDiscoveryError> {
        let parent = directory
            .strip_prefix(collector.project_root)
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let patterns = collector.marker_patterns(parent)?.to_vec();
        let mut entering = Some(directory);
        let mut physical = directory.to_path_buf();
        self.visit(directory, false, cancelled, |entry| {
            // visit first verifies the directory and every in-project ancestor.
            if let Some(dir) = entering.take() {
                matcher.enter(dir)?;
            }
            match entry {
                Entry::Directory(name) => {
                    let child = directory.join(name);
                    if !matcher.ignores_entry(&child, true)?
                        && filter.includes_path(&child, name, true)?
                    {
                        child_directory(child)?;
                    }
                }
                Entry::File {
                    name,
                    path,
                    supported,
                } => {
                    physical.push(name);
                    if !matcher.ignores_entry(&physical, false)? {
                        let path = path.as_ref().map_err(Clone::clone)?;
                        collector.add_query_file(path, &physical, *supported, &patterns)?;
                    }
                    physical.pop();
                }
            }
            Ok(())
        })
    }
}

impl SourceCollector<'_> {
    fn add_query_file(
        &mut self,
        path: &NormalizedPath,
        physical: &Path,
        supported: bool,
        patterns: &[Arc<Gitignore>],
    ) -> Result<(), SourceDiscoveryError> {
        let alias = cfg!(unix) && physical.as_os_str().as_encoded_bytes().contains(&b'\\');
        let ignored = if alias {
            self.ignored_by_marker_patterns(Path::new(path.as_str()))?
        } else {
            patterns.iter().any(|matcher| {
                matcher
                    .matched_path_or_any_parents(physical, false)
                    .is_ignore()
            })
        };
        if ignored {
            self.excluded_paths = self.excluded_paths.saturating_add(1);
        } else if supported {
            self.insert_walk_file(path, physical)?;
        }
        Ok(())
    }
}

impl QueryDiscovery {
    fn retain(&mut self, directory: &Path, listing: Listing) {
        if self.retained.saturating_add(listing.charge) <= CACHE_BYTES {
            self.retained += listing.charge;
            self.directories.insert(directory.to_owned(), listing);
        }
    }
}

fn check_cancelled(cancelled: &mut impl FnMut() -> bool) -> Result<(), SourceDiscoveryError> {
    if cancelled() {
        Err(SourceDiscoveryError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;

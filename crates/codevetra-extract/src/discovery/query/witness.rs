//! A second temporal fence verifies the original directory inventory. It
//! never follows a newly eligible directory or substitutes a new source set.

use super::{DirectoryScan, QueryDiscovery, check_cancelled};
use crate::discovery::{
    DiscoveredSource, NestedDirectoryDiscovery, SourceCollector, SourceDiscoveryError,
    SourceDiscoveryOptions, SourceExclusionEvidence, WalkRequest, has_ignore_marker,
    read_gitmodule_paths, walk_builder,
};
use codevetra_domain::NormalizedPath;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

type Result<T> = std::result::Result<T, SourceDiscoveryError>;

/// The directory inventory and admitted path identity of one request's first observation.
/// Retained topology is charged to the discovery path-memory ceiling.
pub struct DiscoveryWitness {
    source: crate::SourceRoot,
    limits: crate::DiscoveryLimits,
    inventory: Option<DirectoryInventory>,
    paths: blake3::Hash,
}

pub(super) struct DirectoryInventory {
    nested: BTreeSet<PathBuf>,
    walks: BTreeMap<PathBuf, Arc<BTreeSet<PathBuf>>>,
    walk_order: Vec<PathBuf>,
    tracked: BTreeMap<PathBuf, GitInput>,
    available: u64,
    tracked_available: u64,
}

impl DirectoryInventory {
    fn new(available: u64) -> Self {
        Self {
            nested: BTreeSet::new(),
            walks: BTreeMap::new(),
            tracked: BTreeMap::new(),
            walk_order: Vec::new(),
            available,
            tracked_available: available.min(u64::try_from(super::CACHE_BYTES).unwrap_or(u64::MAX)),
        }
    }

    fn charge(&mut self, path: &Path) -> Result<()> {
        // Includes the B-tree slot, the owned native path and its allocation.
        let cost =
            160_u64.saturating_add(u64::try_from(path.as_os_str().len()).unwrap_or(u64::MAX));
        self.available = self
            .available
            .checked_sub(cost)
            .ok_or(SourceDiscoveryError::Limit)?;
        Ok(())
    }

    pub(super) fn record_git(&mut self, root: &Path, paths: Option<Vec<String>>, maximum: u64) {
        let input = paths.map_or(GitInput::Outside, |paths| {
            GitInput::record(paths, maximum, &mut self.tracked_available)
        });
        self.tracked.insert(root.to_owned(), input);
    }

    pub(super) fn nested_directory(&mut self, path: &Path) -> Result<()> {
        self.charge(path)?;
        self.nested.insert(path.to_owned());
        Ok(())
    }

    pub(super) fn walk_directory(&mut self, walk: WalkRequest<'_>, path: &Path) -> Result<()> {
        if self
            .walks
            .get(walk.root)
            .is_some_and(|dirs| dirs.contains(path))
        {
            return Ok(());
        }
        self.charge(path)?;
        if !self.walks.contains_key(walk.root) {
            // Both the walk and its tracked-input record own the repository root.
            self.charge(walk.root)?;
            self.charge(walk.root)?;
            self.charge(walk.root)?;
            self.walk_order.push(walk.root.to_owned());
            self.walks.insert(walk.root.to_owned(), Arc::default());
        }
        Arc::make_mut(
            self.walks
                .get_mut(walk.root)
                .ok_or(SourceDiscoveryError::Walk)?,
        )
        .insert(path.to_owned());
        Ok(())
    }
}

fn path_identity(
    files: &[DiscoveredSource],
    cancelled: &mut impl FnMut() -> bool,
) -> Result<blake3::Hash> {
    let mut identity = blake3::Hasher::new();
    for source in files {
        check_cancelled(cancelled)?;
        identity.update(source.path().as_str().as_bytes());
        identity.update(&[0]); // Normalized paths cannot contain NUL.
    }
    Ok(identity.finalize())
}

impl QueryDiscovery {
    fn scan(&self) -> DirectoryScan<'_> {
        DirectoryScan {
            previous: self,
            next: Self::new(self.root.clone(), self.limits),
            cutoff: SystemTime::now().checked_sub(crate::RACY_WRITE_WINDOW),
            recording: None,
        }
    }

    /// Discover once and retain the fixed directories needed by later temporal fences.
    /// # Errors
    /// Rejects failed traversal, cancellation and exhausted discovery bounds.
    pub fn observe(
        &self,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(
        Vec<DiscoveredSource>,
        SourceExclusionEvidence,
        Self,
        DiscoveryWitness,
    )> {
        let mut scan = self.scan();
        scan.recording = Some(DirectoryInventory::new(
            self.limits.max_retained_path_bytes(),
        ));
        let (files, evidence) = self.root.discover_sources(
            SourceDiscoveryOptions::new(self.limits, &mut cancelled),
            Some(&mut scan),
        )?;
        let inventory = scan.recording.take();
        let witness = DiscoveryWitness {
            source: self.root.clone(),
            limits: self.limits,
            inventory,
            paths: path_identity(&files, &mut cancelled)?,
        };
        Ok((files, evidence, scan.next, witness))
    }

    /// Recheck decisions for the fixed directories recorded by this request.
    /// All ignore matchers are rebuilt, and every file gets its current size.
    /// # Errors
    /// A membership change, cancellation, traversal failure or capacity error invalidates the view.
    pub fn verify(
        &self,
        witness: &DiscoveryWitness,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence, Self)> {
        if witness.source.canonical_path() != self.root.canonical_path()
            || witness.limits != self.limits
            || !self
                .root
                .discovery_policy()
                .same_policy(witness.source.discovery_policy())
        {
            return Err(SourceDiscoveryError::Changed);
        }
        check_cancelled(&mut cancelled)?;
        let mut scan = self.scan();
        let inventory = witness
            .inventory
            .as_ref()
            .ok_or(SourceDiscoveryError::ResourceLimit)?;
        let result = inventory.verify_directories(&mut scan, &mut cancelled)?;
        if path_identity(&result.0, &mut cancelled)? != witness.paths {
            return Err(SourceDiscoveryError::Changed);
        }
        Ok((result.0, result.1, scan.next))
    }
}

impl DirectoryInventory {
    fn verify_directories(
        &self,
        scan: &mut DirectoryScan<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<(Vec<DiscoveredSource>, SourceExclusionEvidence)> {
        let original = scan.previous;
        let root = original.root.canonical_path();
        if has_ignore_marker(root) != self.nested.is_empty() {
            return Err(SourceDiscoveryError::Changed);
        }
        let mut collector =
            SourceCollector::new(root, original.root.discovery_policy(), original.limits);
        if self.nested.is_empty() {
            return collector.finish();
        }
        let nested = self.verify_nested(scan, cancelled)?;
        let roots: BTreeSet<_> = nested.keys().cloned().collect();
        // Preserve the full discovery's walk/tracked precedence for nested repositories.
        for repository in &self.walk_order {
            let directories = self
                .walks
                .get(repository)
                .ok_or(SourceDiscoveryError::Walk)?;
            let local = repository
                .strip_prefix(root)
                .map_err(|_| SourceDiscoveryError::Walk)?;
            let prefix = if local.as_os_str().is_empty() {
                None
            } else {
                Some(super::prefixed_path(None, local)?)
            };
            let request = WalkRequest {
                root: repository,
                prefix: prefix.as_ref(),
                nested_roots: &roots,
            };
            let before = collector.start_walk();
            let filter = collector.walk_filter(request);
            let mut matcher = walk_builder(repository)
                .build_matchers()
                .pop()
                .ok_or(SourceDiscoveryError::Walk)?;
            let mut edges = 0_usize;
            for directory in directories.iter() {
                verify_directory(directory, cancelled)?;
                let result = scan.walk_directory(
                    &mut collector,
                    &filter,
                    &mut matcher,
                    directory,
                    cancelled,
                    |child| {
                        if !directories.contains(&child) {
                            return Err(SourceDiscoveryError::Changed);
                        }
                        edges += 1;
                        Ok(())
                    },
                );
                if collector.alternate_exhausted {
                    break;
                }
                result?;
            }
            if collector.alternate_exhausted {
                collector.rewind_walk(before);
                collector.sorted_walk(request, Some(directories.clone()), cancelled, |_| {})?;
            } else if edges.checked_add(1) != Some(directories.len()) {
                return Err(SourceDiscoveryError::Changed);
            }
            let input = self
                .tracked
                .get(repository)
                .ok_or(SourceDiscoveryError::Walk)?;
            match input.paths(repository, cancelled)? {
                Some(paths) => {
                    collector.add_tracked(repository, prefix.as_ref(), paths, cancelled)?;
                }
                None => collector.collect_tracked(repository, prefix.as_ref(), None, cancelled)?,
            }
        }
        collector.finish()
    }

    fn verify_nested(
        &self,
        scan: &mut DirectoryScan<'_>,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<BTreeMap<NormalizedPath, super::super::NestedRepositoryKind>> {
        let root = scan.previous.root.canonical_path();
        let policy = scan.previous.root.discovery_policy();
        let submodules = read_gitmodule_paths(root)?;
        let discovery = NestedDirectoryDiscovery {
            root,
            policy,
            submodules: &submodules,
        };
        let mut nested = BTreeMap::new();
        let mut edges = 0_usize;
        for directory in &self.nested {
            verify_directory(directory, cancelled)?;
            for child in scan.child_directories(directory, cancelled)? {
                if let Some((path, kind)) = discovery.candidate(&child)? {
                    if !self.nested.contains(&child) {
                        return Err(SourceDiscoveryError::Changed);
                    }
                    edges += 1;
                    if let Some(kind) = kind {
                        nested.insert(path, kind);
                    }
                }
            }
        }
        if edges.checked_add(1) != Some(self.nested.len()) {
            return Err(SourceDiscoveryError::Changed);
        }
        let allowed = nested
            .iter()
            .filter(|(_, kind)| match kind {
                super::super::NestedRepositoryKind::Embedded => {
                    policy.index_embedded_repositories()
                }
                super::super::NestedRepositoryKind::Submodule => policy.index_submodules(),
            })
            .map(|(path, _)| root.join(path.as_str()));
        let mut expected = BTreeSet::from([root.to_owned()]);
        expected.extend(allowed);
        if !expected.iter().eq(self.walks.keys()) {
            return Err(SourceDiscoveryError::Changed);
        }
        Ok(nested)
    }
}

fn verify_directory(path: &Path, cancelled: &mut impl FnMut() -> bool) -> Result<()> {
    check_cancelled(cancelled)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(SourceDiscoveryError::Changed),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(SourceDiscoveryError::Changed)
        }
        Err(_) => Err(SourceDiscoveryError::Walk),
    }
}

mod git;
use git::GitInput;

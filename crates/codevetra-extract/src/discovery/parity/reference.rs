//! The v4.0.12 admission oracle (645795db). Keep its `WalkBuilder`, marker
//! classification, tracked-file restoration and counters independent of the
//! production walkers. Discover Git boundaries and read the fixture indexes independently.
use super::{Case, Outcome};
use crate::discovery::{
    DiscoveredSource, DiscoveryLimits, DiscoveryPolicy, SourceDiscoveryError as Error,
    SourceExclusionEvidence,
};
use codevetra_domain::NormalizedPath;
use ignore::{WalkBuilder, gitignore::GitignoreBuilder};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum IgnoreFiles {
    Apply,
    Disabled,
}

impl IgnoreFiles {
    fn prunes_tree(self, dir: &Path) -> bool {
        self == Self::Apply && tree_marker(dir)
    }
}

fn marker(dir: &Path) -> std::path::PathBuf {
    let path = dir.join(".codevetraignore");
    if path.exists() {
        path
    } else {
        dir.join(".cartographignore")
    }
}

fn carries_patterns(file: &Path) -> bool {
    fs::metadata(file).is_ok_and(|m| (1..=1_048_576).contains(&m.len()))
        && fs::read_to_string(file).is_ok_and(|text| {
            text.lines().any(|line| {
                let line = line.trim();
                !line.is_empty() && !line.starts_with('#')
            })
        })
}

fn tree_marker(dir: &Path) -> bool {
    let file = marker(dir);
    file.is_file() && !carries_patterns(&file)
}

fn canonical_marker_excludes(root: &Path, path: &Path) -> bool {
    path.parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .any(|parent| {
            let dir = root.join(parent);
            let file = marker(&dir);
            if !file.is_file() || !carries_patterns(&file) {
                return false;
            }
            let mut builder = GitignoreBuilder::new(&dir);
            builder.add(file).is_none()
                && builder.build().is_ok_and(|rules| {
                    rules
                        .matched_path_or_any_parents(root.join(path), false)
                        .is_ignore()
                })
        })
}

fn excluded(policy: &DiscoveryPolicy, path: &NormalizedPath, dir: bool) -> bool {
    policy.excludes(path.as_str())
        || (dir && policy.excludes(&format!("{}/.codevetra-probe", path.as_str())))
}

fn internal(name: &std::ffi::OsStr) -> bool {
    [".git", ".codevetra", ".cartograph", ".codevetra.lock"]
        .iter()
        .any(|n| name == *n)
}

fn repositories(
    case: &Case,
    limits: DiscoveryLimits,
    ignores: IgnoreFiles,
) -> Result<BTreeMap<NormalizedPath, bool>, Error> {
    let root = case.source.canonical_path();
    let module_file = root.join(".gitmodules");
    let modules = match fs::metadata(&module_file) {
        Ok(meta) if meta.is_file() => {
            if meta.len() > 1_048_576 {
                return Err(Error::Limit);
            }
            let mut bytes = Vec::new();
            std::io::Read::take(
                fs::File::open(module_file).map_err(|_| Error::Walk)?,
                1_048_577,
            )
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Walk)?;
            if bytes.len() > 1_048_576 {
                return Err(Error::Limit);
            }
            String::from_utf8(bytes).map_err(|_| Error::Walk)?
        }
        _ => String::new(),
    };
    let submodules = modules
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| key.trim() == "path")
        .map(|(_, path)| NormalizedPath::parse(path.trim()).map_err(|_| Error::InvalidPath))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let mut roots = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    let max_dirs = limits
        .max_files()
        .saturating_mul(64)
        .clamp(4096, 10_000_000);
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        count += 1;
        if count > max_dirs {
            return Err(Error::Limit);
        }
        collect_repository_children(case, dir, ignores, &submodules, &mut roots, &mut dirs)?;
    }
    Ok(roots)
}

fn collect_repository_children(
    case: &Case,
    dir: PathBuf,
    ignores: IgnoreFiles,
    submodules: &BTreeSet<NormalizedPath>,
    roots: &mut BTreeMap<NormalizedPath, bool>,
    dirs: &mut Vec<PathBuf>,
) -> Result<(), Error> {
    let root = case.source.canonical_path();
    let policy = case.source.discovery_policy();
    let mut entries = fs::read_dir(dir)
        .map_err(|_| Error::Walk)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Error::Walk)?;
    entries.sort_unstable_by_key(fs::DirEntry::file_name);
    for entry in entries.into_iter().rev() {
        if !entry.file_type().map_err(|_| Error::Walk)?.is_dir() {
            continue;
        }
        let path = entry.path();
        let rel = path.strip_prefix(root).map_err(|_| Error::Walk)?;
        let normalized = NormalizedPath::parse(rel.to_str().ok_or(Error::NonUtf8Path)?)
            .map_err(|_| Error::InvalidPath)?;
        if normalized
            .as_str()
            .split('/')
            .next()
            .is_some_and(|n| internal(n.as_ref()))
            || excluded(policy, &normalized, true)
            || ignores.prunes_tree(&path)
        {
            continue;
        }
        if fs::symlink_metadata(path.join(".git")).is_ok_and(|m| m.is_file() || m.is_dir()) {
            let admitted = if submodules.contains(&normalized) {
                policy.index_submodules()
            } else {
                policy.index_embedded_repositories()
            };
            roots.insert(normalized, admitted);
        }
        dirs.push(path);
    }
    Ok(())
}

struct Collector<'a> {
    ignores: IgnoreFiles,
    root: &'a Path,
    policy: &'a DiscoveryPolicy,
    limits: DiscoveryLimits,
    files: BTreeMap<NormalizedPath, DiscoveredSource>,
    bytes: u64,
    paths_excluded: u64,
    trees_excluded: Arc<AtomicU64>,
}

impl Collector<'_> {
    fn add(&mut self, relative: &Path, bytes: u64) -> Result<(), Error> {
        let path = NormalizedPath::parse(relative.to_str().ok_or(Error::NonUtf8Path)?)
            .map_err(|_| Error::InvalidPath)?;
        if path
            .as_str()
            .split('/')
            .next()
            .is_some_and(|name| internal(name.as_ref()))
            || self.files.contains_key(&path)
        {
            return Ok(());
        }
        if excluded(self.policy, &path, false)
            || (self.ignores == IgnoreFiles::Apply
                && canonical_marker_excludes(self.root, Path::new(path.as_str())))
        {
            self.paths_excluded += 1;
        } else if self.policy.supports_normalized_path(&path) {
            let row = DiscoveredSource::new(path.clone(), bytes);
            self.bytes = self
                .bytes
                .checked_add(row.modeled_retained_bytes())
                .ok_or(Error::Limit)?;
            if self.files.len() >= self.limits.max_files()
                || self.bytes > self.limits.max_retained_path_bytes()
            {
                return Err(Error::Limit);
            }
            self.files.insert(path, row);
        }
        Ok(())
    }

    fn walk(&mut self, directory: &Path, nested: &BTreeSet<NormalizedPath>) -> Result<(), Error> {
        let nested = nested.clone();
        let root = self.root.to_owned();
        let policy = self.policy.clone();
        let trees = self.trees_excluded.clone();
        // v4.0.12 enforced count and path bytes in add, and applied the source
        // file-size ceiling during reads. It set no walker max_filesize.
        let ignores = self.ignores;
        let mut builder = WalkBuilder::new(directory);
        builder
            .standard_filters(ignores == IgnoreFiles::Apply)
            .hidden(false)
            .follow_links(false)
            .sort_by_file_name(std::cmp::Ord::cmp);
        if ignores == IgnoreFiles::Apply {
            builder
                .add_custom_ignore_filename(".cartographignore")
                .add_custom_ignore_filename(".codevetraignore");
        }
        let walker = builder
            .filter_entry(move |entry| {
                Self::includes_walk_entry(entry, &root, &policy, &nested, ignores, &trees)
            })
            .build();
        for entry in walker {
            let entry = entry.map_err(|_| Error::Walk)?;
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let local = entry
                    .path()
                    .strip_prefix(self.root)
                    .map_err(|_| Error::Walk)?;
                self.add(local, entry.metadata().map_err(|_| Error::Walk)?.len())?;
            }
        }
        self.restore_tracked(directory)
    }

    fn includes_walk_entry(
        entry: &ignore::DirEntry,
        root: &Path,
        policy: &DiscoveryPolicy,
        nested: &BTreeSet<NormalizedPath>,
        ignores: IgnoreFiles,
        trees: &AtomicU64,
    ) -> bool {
        if entry.depth() == 0 {
            return true;
        }
        let dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        if internal(entry.file_name()) || (dir && ignores.prunes_tree(entry.path())) {
            return false;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            return true;
        };
        let Some(path) = relative
            .to_str()
            .and_then(|p| NormalizedPath::parse(p).ok())
        else {
            return true;
        };
        if dir && nested.contains(&path) {
            return false;
        }
        if dir && policy.has_exclude_negations() {
            return true;
        }
        if excluded(policy, &path, dir) {
            if dir {
                trees.fetch_add(1, Ordering::Relaxed);
            }
            return false;
        }
        true
    }

    fn restore_tracked(&mut self, directory: &Path) -> Result<(), Error> {
        let Ok(child) = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(["ls-files", "-z", "--cached"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return Ok(());
        };
        let mut child = std::mem::DropGuard::new(child, |mut process| {
            let _ = process.kill();
            let _ = process.wait();
        });
        let Some(stdout) = child.stdout.take() else {
            return Ok(());
        };
        let ceiling = self
            .limits
            .max_retained_path_bytes()
            .saturating_mul(8)
            .clamp(1_048_576, 512 * 1_048_576);
        let mut output = Vec::new();
        stdout
            .take(ceiling + 1)
            .read_to_end(&mut output)
            .map_err(|_| Error::Walk)?;
        if u64::try_from(output.len()).map_err(|_| Error::Limit)? > ceiling {
            return Err(Error::Limit);
        }
        let status = std::mem::DropGuard::dismiss(child)
            .wait()
            .map_err(|_| Error::Walk)?;
        if !status.success() {
            return Ok(());
        }
        for name in output
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
        {
            let actual = directory.join(std::str::from_utf8(name).map_err(|_| Error::NonUtf8Path)?);
            let local = actual.strip_prefix(self.root).map_err(|_| Error::Walk)?;
            let normalized = NormalizedPath::parse(local.to_str().ok_or(Error::NonUtf8Path)?)
                .map_err(|_| Error::InvalidPath)?;
            if self.files.contains_key(&normalized) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&actual) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let marker_path = Path::new(normalized.as_str());
            if marker_path
                .parent()
                .into_iter()
                .flat_map(Path::ancestors)
                .any(|parent| self.ignores.prunes_tree(&self.root.join(parent)))
            {
                continue;
            }
            self.add(marker_path, meta.len())?;
        }
        Ok(())
    }
}

pub(super) fn discover(case: &Case, limits: DiscoveryLimits) -> Outcome {
    walk_project(case, limits, IgnoreFiles::Apply)
}

// Counterfactual for the generated corpus. Keep CodeVetra policy, repository
// boundaries, tracked restoration and all limits identical to the release oracle.
pub(super) fn without_ignore_files(case: &Case, limits: DiscoveryLimits) -> Outcome {
    walk_project(case, limits, IgnoreFiles::Disabled)
}

fn walk_project(case: &Case, limits: DiscoveryLimits, ignores: IgnoreFiles) -> Outcome {
    let root = case.source.canonical_path();
    let policy = case.source.discovery_policy();
    let mut collector = Collector {
        ignores,
        root,
        policy,
        limits,
        files: BTreeMap::new(),
        bytes: 0,
        paths_excluded: 0,
        trees_excluded: Arc::default(),
    };
    if !ignores.prunes_tree(root) {
        let repositories = repositories(case, limits, ignores)?;
        let boundaries = repositories.keys().cloned().collect();
        collector.walk(root, &boundaries)?;
        for (path, admitted) in repositories {
            if admitted {
                collector.walk(&root.join(path.as_str()), &boundaries)?;
            }
        }
    }
    Ok((
        collector.files.into_values().collect(),
        SourceExclusionEvidence {
            excluded_paths: collector.paths_excluded,
            excluded_trees: collector.trees_excluded.load(Ordering::Relaxed),
        },
    ))
}

//! CodeVetra markers are read once per compilation, under their own byte ceiling.
//! Standard ignore rules and their Git boundaries stay with the ignore crate.

use super::{
    CODEVETRA_IGNORE_MARKER, MAX_IGNORE_MARKER_BYTES, SourceDiscoveryError, ignore_marker_path,
};
use ignore::{
    IncrementalIgnore, WalkBuilder,
    gitignore::{Gitignore, GitignoreBuilder},
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

fn read_marker(root: &Path, path: &Path, reported: u64) -> Result<Vec<u8>, SourceDiscoveryError> {
    if reported > MAX_IGNORE_MARKER_BYTES {
        return Err(super::IgnoreMarkerLimit::at(root, path));
    }
    // A replacement FIFO must not block the worker between stat and open.
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open};
        fs::File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|_| SourceDiscoveryError::Walk)?,
        )
    };
    #[cfg(not(unix))]
    let file = fs::File::open(path).map_err(|_| SourceDiscoveryError::Walk)?;
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(SourceDiscoveryError::Walk);
    }
    bounded_contents(file, reported).map_err(|error| match error {
        SourceDiscoveryError::Limit => super::IgnoreMarkerLimit::at(root, path),
        other => other,
    })
}

fn bounded_contents(reader: impl Read, reported: u64) -> Result<Vec<u8>, SourceDiscoveryError> {
    let mut bytes = Vec::new();
    let reserve = usize::try_from(reported.min(MAX_IGNORE_MARKER_BYTES))
        .map_err(|_| SourceDiscoveryError::Limit)?;
    bytes
        .try_reserve_exact(reserve)
        .map_err(|_| SourceDiscoveryError::ResourceLimit)?;
    reader
        .take(MAX_IGNORE_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SourceDiscoveryError::Walk)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_IGNORE_MARKER_BYTES {
        return Err(SourceDiscoveryError::Limit);
    }
    Ok(bytes)
}

fn carries_patterns(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|contents| {
        contents.lines().any(|line| {
            let line = line.trim();
            !line.is_empty() && !line.starts_with('#')
        })
    })
}

fn optional_marker(
    root: &Path,
    path: &Path,
    reported: u64,
) -> Result<Option<Vec<u8>>, SourceDiscoveryError> {
    match read_marker(root, path, reported) {
        Ok(bytes) => Ok(Some(bytes)),
        // As in v4.0.12, an unreadable controlling file opts its directory out.
        Err(SourceDiscoveryError::Walk) => Ok(None),
        Err(error) => Err(error),
    }
}

fn controlling_patterns(
    root: &Path,
    path: &Path,
    reported: u64,
) -> Result<Option<Vec<u8>>, SourceDiscoveryError> {
    // Enforce the ceiling even if this file grew since stat. v4.0.12 treats
    // zero reported bytes as a tree marker, including for regular virtual files.
    Ok(optional_marker(root, path, reported)?
        .filter(|bytes| reported != 0 && carries_patterns(bytes)))
}

pub(super) fn ignore_marker_carries_patterns(
    root: &Path,
    path: &Path,
    reported: u64,
) -> Result<bool, SourceDiscoveryError> {
    Ok(controlling_patterns(root, path, reported)?.is_some())
}

// create_gitignore suppresses a single I/O error per file. A partial error
// containing two bad lines, or a glob error, is reported to the parent walk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RuleErrors {
    None,
    SingleIo,
    Reported,
}

// Match GitignoreBuilder::add's BOM, line endings and partial parsing, using
// the bytes already admitted. Opening the path again would race the size check.
fn add_lines(builder: &mut GitignoreBuilder, path: &Path, bytes: &[u8]) -> RuleErrors {
    let mut errors = RuleErrors::None;
    for (index, raw) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let raw = raw
            .strip_suffix(b"\n")
            .map_or(raw, |line| line.strip_suffix(b"\r").unwrap_or(line));
        // Pinned GitignoreBuilder::add skips InvalidData and parses later lines.
        let Ok(line) = std::str::from_utf8(raw) else {
            errors = if errors == RuleErrors::None {
                RuleErrors::SingleIo
            } else {
                RuleErrors::Reported
            };
            continue;
        };
        let line = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        if builder.add_line(Some(path.to_owned()), line).is_err() {
            errors = RuleErrors::Reported;
        }
    }
    errors
}

pub(super) fn compile_ignore_marker(
    root: &Path,
    directory: &Path,
) -> Result<Option<Gitignore>, SourceDiscoveryError> {
    let path = ignore_marker_path(directory);
    let Some(meta) = fs::metadata(&path).ok().filter(fs::Metadata::is_file) else {
        return Ok(None);
    };
    let Some(bytes) = controlling_patterns(root, &path, meta.len())? else {
        return Ok(None);
    };
    let mut builder = GitignoreBuilder::new(directory);
    Ok((add_lines(&mut builder, &path, &bytes) == RuleErrors::None)
        .then(|| builder.build().ok())
        .flatten())
}

fn walk_markers(
    root: &Path,
    directory: &Path,
    strict: bool,
) -> Result<Option<Gitignore>, SourceDiscoveryError> {
    let mut builder = None;
    for name in [".cartographignore", CODEVETRA_IGNORE_MARKER] {
        let path = directory.join(name);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(bytes) = optional_marker(root, &path, meta.len())? else {
            continue;
        };
        let builder = builder.get_or_insert_with(|| GitignoreBuilder::new(directory));
        if add_lines(builder, &path, &bytes) == RuleErrors::Reported && strict {
            return Err(SourceDiscoveryError::Walk);
        }
    }
    let Some(builder) = builder else {
        return Ok(None);
    };
    let rules = match builder.build() {
        Ok(rules) => rules,
        Err(_) if strict => return Err(SourceDiscoveryError::Walk),
        Err(_) => return Ok(None),
    };
    Ok((!rules.is_empty()).then_some(rules))
}

fn standard(root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(root);
    builder
        .standard_filters(true)
        .hidden(false)
        .follow_links(false);
    builder
}

#[cfg(test)]
thread_local! {
    static STANDARD_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn matcher(root: &Path) -> Result<IncrementalIgnore, SourceDiscoveryError> {
    #[cfg(test)]
    STANDARD_BUILDS.update(|count| count + 1);
    let mut matcher = standard(root)
        .build_matchers()
        .pop()
        .ok_or(SourceDiscoveryError::Walk)?;
    // Load global, parent and root rules before cloning. A single component
    // loads the root without adding any descendant to the incremental cache.
    matcher.matched(".ignore", false);
    Ok(matcher)
}

struct WhitelistedDirectory {
    path: PathBuf,
    standard_excludes: Option<bool>,
}

fn base_at<'a>(
    cached: &'a mut Option<IncrementalIgnore>,
    root: &Path,
) -> Result<&'a IncrementalIgnore, SourceDiscoveryError> {
    if cached.as_ref().is_none_or(|base| base.root() != root) {
        return Ok(cached.insert(matcher(root)?));
    }
    cached.as_ref().ok_or(SourceDiscoveryError::Walk)
}

// Standard matching is lazy, including checks of directory negations. A walk
// decided entirely by custom rules must never open local standard ignore files.
fn standard_base<'a>(
    cached: &'a mut Option<IncrementalIgnore>,
    root: &Path,
    whitelists: &mut [WhitelistedDirectory],
) -> Result<&'a IncrementalIgnore, SourceDiscoveryError> {
    let mut root = root;
    for directory in whitelists {
        let excluded = if let Some(excluded) = directory.standard_excludes {
            excluded
        } else {
            let mut probe = base_at(cached, root)?.clone();
            let path = directory
                .path
                .strip_prefix(root)
                .map_err(|_| SourceDiscoveryError::Walk)?;
            let excluded = probe.matched(path, true).is_ignore();
            directory.standard_excludes = Some(excluded);
            excluded
        };
        if excluded {
            root = &directory.path;
        }
    }
    base_at(cached, root)
}

/// Nearest custom match wins, ahead of .ignore, Git and repository/global
/// excludes. The base contains only the rules at its root and its ancestors.
/// The active matcher extends along one directory chain and releases departed
/// siblings when it returns to the base.
pub(super) struct WalkIgnores {
    project_root: PathBuf,
    root: PathBuf,
    directory: PathBuf,
    // Only the current ancestry owns compiled rules.
    markers: Vec<Gitignore>,
    // A custom directory whitelist can rescue a subtree pruned by standard
    // rules. Such a subtree becomes an explicit walk root for its descendants.
    whitelisted_directories: Vec<WhitelistedDirectory>,
    base: Option<IncrementalIgnore>,
    standard: Option<IncrementalIgnore>,
    standard_directory: PathBuf,
}

impl WalkIgnores {
    pub(super) fn new(project_root: &Path, root: &Path) -> Result<Self, SourceDiscoveryError> {
        // Validate inherited standard rules as Walk does before its first
        // entry. At depth zero the iterator neither visits nor sorts children.
        standard(root)
            .max_depth(Some(0))
            .build()
            .next()
            .transpose()
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let mut rules = Self {
            project_root: project_root.to_owned(),
            root: root.to_owned(),
            directory: PathBuf::new(),
            standard: None,
            base: None,
            standard_directory: PathBuf::new(),
            whitelisted_directories: Vec::new(),
            markers: Vec::new(),
        };
        rules.enter(root)?;
        Ok(rules)
    }

    fn custom_ignores(&self, path: &Path, is_dir: bool) -> Option<bool> {
        self.markers.iter().rev().find_map(|rules| {
            let matched = rules.matched(path, is_dir);
            (!matched.is_none()).then(|| matched.is_ignore())
        })
    }

    pub(super) fn enter(&mut self, directory: &Path) -> Result<(), SourceDiscoveryError> {
        if self.directory == directory {
            return Ok(());
        }
        self.markers
            .retain(|rules| directory.starts_with(rules.path()));
        self.standard = None;
        if self
            .base
            .as_ref()
            .is_some_and(|base| !directory.starts_with(base.root()))
        {
            self.base = None;
        }
        self.whitelisted_directories
            .retain(|entry| directory.starts_with(&entry.path));
        let missing: Vec<_> = directory
            .ancestors()
            .take_while(|dir| !self.directory.starts_with(dir))
            .collect();
        for ancestor in missing.into_iter().rev() {
            if ancestor != self.root
                && ancestor.starts_with(&self.root)
                && self.custom_ignores(ancestor, true) == Some(false)
            {
                self.whitelisted_directories.push(WhitelistedDirectory {
                    path: ancestor.to_owned(),
                    standard_excludes: None,
                });
            }
            if let Some(rules) = walk_markers(
                &self.project_root,
                ancestor,
                !ancestor.starts_with(&self.root),
            )? {
                self.markers.push(rules);
            }
        }
        directory.clone_into(&mut self.directory);
        Ok(())
    }

    pub(super) fn ignores(
        &mut self,
        path: &Path,
        is_dir: bool,
    ) -> Result<bool, SourceDiscoveryError> {
        self.enter(path.parent().ok_or(SourceDiscoveryError::Walk)?)?;
        self.ignores_entry(path, is_dir)
    }

    pub(super) fn ignores_entry(
        &mut self,
        path: &Path,
        is_dir: bool,
    ) -> Result<bool, SourceDiscoveryError> {
        if let Some(ignored) = self.custom_ignores(path, is_dir) {
            return Ok(ignored);
        }
        let standard = match &mut self.standard {
            Some(standard) => standard,
            slot @ None => {
                let base = standard_base(
                    &mut self.base,
                    &self.root,
                    &mut self.whitelisted_directories,
                )?;
                self.directory
                    .strip_prefix(base.root())
                    .map_err(|_| SourceDiscoveryError::Walk)?
                    .clone_into(&mut self.standard_directory);
                slot.insert(base.clone())
            }
        };
        let name = path.file_name().ok_or(SourceDiscoveryError::Walk)?;
        self.standard_directory.push(name);
        let ignored = standard
            .matched(&self.standard_directory, is_dir)
            .is_ignore();
        self.standard_directory.pop();
        Ok(ignored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoveryLimits, QueryDiscovery, SourceRoot};

    #[test]
    fn fully_custom_filtered_trees_never_load_local_standard_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        fs::create_dir(root.join("allowed"))?;
        fs::write(root.join(".ignore"), "allowed/\n")?;
        fs::write(root.join(CODEVETRA_IGNORE_MARKER), "*\n!allowed/\n")?;
        fs::write(root.join("allowed/lib.rs"), "fn example() {}\n")?;
        let source = SourceRoot::open(root)?;
        let limits = DiscoveryLimits::new(16, 65_536)?;
        let empty: [crate::DiscoveredSource; 0] = [];
        STANDARD_BUILDS.set(0);
        assert_eq!(source.discover(limits)?, empty);
        let (files, _, next, witness) = QueryDiscovery::new(source, limits).observe(|| false)?;
        assert_eq!(files, empty);
        assert_eq!(next.verify(&witness, || false)?.0, empty);
        assert_eq!(STANDARD_BUILDS.get(), 0);
        Ok(())
    }

    #[test]
    fn ordinary_siblings_share_one_inherited_standard_matcher_per_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        fs::write(root.join(".ignore"), "hidden.rs\n")?;
        fs::write(root.join(CODEVETRA_IGNORE_MARKER), "!*/\n!kept.rs\n")?;
        for index in 0..8 {
            let sibling = root.join(format!("part_{index}"));
            fs::create_dir(&sibling)?;
            for name in ["hidden.rs", "kept.rs"] {
                fs::write(sibling.join(name), "fn example() {}\n")?;
            }
        }
        let source = SourceRoot::open(root)?;
        let limits = DiscoveryLimits::new(16, 65_536)?;
        STANDARD_BUILDS.set(0);
        let full = source.discover(limits)?;
        let full_builds = STANDARD_BUILDS.replace(0);
        let (cached, _, next, witness) = QueryDiscovery::new(source, limits).observe(|| false)?;
        let opening_builds = STANDARD_BUILDS.replace(0);
        let (closing, _, _) = next.verify(&witness, || false)?;
        let closing_builds = STANDARD_BUILDS.replace(0);
        assert_eq!(full.len(), 8);
        assert!(
            full.iter()
                .all(|file| file.path().as_str().ends_with("/kept.rs"))
        );
        assert_eq!(cached, full);
        assert_eq!(closing, full);
        assert_eq!((full_builds, opening_builds, closing_builds), (1, 1, 1));
        Ok(())
    }

    #[test]
    fn nested_directory_whitelists_preserve_standard_rules_in_each_subtree()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        for directory in ["allowed/deep", "excluded", "other"] {
            fs::create_dir_all(root.join(directory))?;
        }
        fs::write(
            root.join(".ignore"),
            "/allowed/\n/excluded/\nroot_hidden.rs\n",
        )?;
        fs::write(root.join(CODEVETRA_IGNORE_MARKER), "!/allowed/\n")?;
        fs::write(root.join("allowed/.ignore"), "deep/\n")?;
        let marker = root.join("allowed").join(CODEVETRA_IGNORE_MARKER);
        fs::write(&marker, "!deep/\n")?;
        fs::write(root.join("allowed/deep/.ignore"), "local_hidden.rs\n")?;
        for path in [
            "allowed/deep/keep.rs",
            "allowed/deep/local_hidden.rs",
            "allowed/deep/root_hidden.rs",
            "excluded/keep.rs",
            "other/keep.rs",
        ] {
            fs::write(root.join(path), "fn example() {}\n")?;
        }
        let source = SourceRoot::open(root)?;
        let limits = DiscoveryLimits::new(16, 65_536)?;
        let full = source.discover(limits)?;
        assert_eq!(
            full.iter()
                .map(|file| file.path().as_str())
                .collect::<Vec<_>>(),
            ["allowed/deep/keep.rs", "other/keep.rs"]
        );
        let (opening, _, next, witness) = QueryDiscovery::new(source, limits).observe(|| false)?;
        assert_eq!(opening, full);
        assert_eq!(next.verify(&witness, || false)?.0, full);
        fs::write(marker, "deep/\n")?;
        assert!(matches!(
            next.verify(&witness, || false),
            Err(SourceDiscoveryError::Changed)
        ));
        Ok(())
    }

    #[test]
    fn a_full_walk_drops_standard_rules_when_it_leaves_a_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut walk = WalkIgnores::new(root.path(), root.path())?;
        let mut probes = Vec::new();
        for sibling in 0..32 {
            let directory = root.path().join(format!("part_{sibling}"));
            fs::create_dir(&directory)?;
            let rules = directory.join(".ignore");
            let probe = format!("probe_{sibling}");
            let padding = "unused_pattern\n".repeat(512);
            fs::write(&rules, format!("{padding}{probe}\n"))?;
            let file = directory.join(probe);
            assert!(walk.ignores(&file, false)?);
            probes.push((rules, file));
        }
        for (rules, probe) in probes {
            fs::write(rules, "other_pattern\n")?;
            assert!(
                !walk.ignores(&probe, false)?,
                "a departed sibling retained its compiled rules"
            );
        }
        Ok(())
    }

    #[test]
    fn malformed_parent_standard_rules_fail_full_discovery_and_both_query_fences()
    -> Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let project = parent.path().join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("lib.rs"), "fn example() {}\n")?;
        let rules = parent.path().join(".ignore");
        let limits = DiscoveryLimits::new(10, 65_536)?;
        for reuse in [true, false] {
            fs::write(&rules, "unused.rs\n")?;
            let root = SourceRoot::open(&project)?;
            let (files, _, cached, witness) =
                QueryDiscovery::with_listing_reuse(root.clone(), limits, reuse)
                    .observe(|| false)?;
            assert_eq!(files.len(), 1);
            fs::write(&rules, b"bad\\\n")?;
            assert_eq!(root.discover(limits), Err(SourceDiscoveryError::Walk));
            assert!(matches!(
                cached.verify(&witness, || false),
                Err(SourceDiscoveryError::Walk)
            ));
            assert!(matches!(
                cached.observe(|| false),
                Err(SourceDiscoveryError::Walk)
            ));
        }
        Ok(())
    }

    #[test]
    fn bounded_markers_preserve_the_walkers_precedence_and_directory_negations()
    -> Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("project");
        fs::create_dir_all(root.join("rescued/child"))?;
        fs::create_dir(root.join(".git"))?;
        fs::write(
            parent.path().join(CODEVETRA_IGNORE_MARKER),
            "from_parent.rs\n",
        )?;
        fs::write(root.join(".gitignore"), "rescued/\ngit.rs\n")?;
        fs::write(root.join(".ignore"), "rescued_by_file.rs\n")?;
        fs::write(
            root.join(".cartographignore"),
            "canonical_wins.rs\nlegacy.rs\n",
        )?;
        fs::write(
            root.join(CODEVETRA_IGNORE_MARKER),
            b"\xef\xbb\xbf!rescued/\r\n!canonical_wins.rs\n!rescued_by_file.rs\n",
        )?;
        fs::write(root.join("rescued/.ignore"), "child_ignore.rs\n")?;
        fs::write(root.join("rescued/.cartographignore"), "nested_marker.rs\n")?;
        for name in [
            "canonical_wins.rs",
            "from_parent.rs",
            "legacy.rs",
            "git.rs",
            "rescued_by_file.rs",
            "rescued/child/keep.rs",
            "rescued/child_ignore.rs",
            "rescued/nested_marker.rs",
        ] {
            fs::write(root.join(name), b"fn example() {}\n")?;
        }
        let upstream = standard(&root)
            .add_custom_ignore_filename(".cartographignore")
            .add_custom_ignore_filename(CODEVETRA_IGNORE_MARKER)
            .build()
            .collect::<Result<Vec<_>, _>>()?;
        let mut expected = upstream
            .iter()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "rs"))
            .map(|entry| entry.path().strip_prefix(&root).map(Path::to_owned))
            .collect::<Result<Vec<_>, _>>()?;
        expected.sort();
        assert_eq!(
            expected,
            [
                "canonical_wins.rs",
                "rescued/child/keep.rs",
                "rescued_by_file.rs"
            ]
            .map(PathBuf::from)
        );
        let source = SourceRoot::open(&root)?;
        let limits = DiscoveryLimits::new(40, 65_536)?;
        let full = source.discover(limits)?;
        let (observed, _, _) = QueryDiscovery::new(source, limits).discover(|| false)?;
        assert_eq!(observed, full);
        assert_eq!(
            full.iter()
                .map(|file| Path::new(file.path().as_str()))
                .collect::<Vec<_>>(),
            expected
        );
        Ok(())
    }

    #[test]
    fn an_oversized_shadowed_legacy_marker_fails_both_discovery_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join(CODEVETRA_IGNORE_MARKER), "unused.rs\n")?;
        fs::File::create(root.path().join(".cartographignore"))?
            .set_len(MAX_IGNORE_MARKER_BYTES + 1)?;
        let source = SourceRoot::open(root.path())?;
        let limits = DiscoveryLimits::new(10, 65_536)?;
        assert!(matches!(
            source.discover(limits),
            Err(SourceDiscoveryError::IgnoreMarkerTooLarge(_))
        ));
        assert!(matches!(
            QueryDiscovery::new(source, limits).observe(|| false),
            Err(SourceDiscoveryError::IgnoreMarkerTooLarge(_))
        ));
        Ok(())
    }

    #[test]
    fn marker_size_errors_name_nested_and_inherited_inputs_at_both_fences()
    -> Result<(), Box<dyn std::error::Error>> {
        let outer = tempfile::tempdir()?;
        let root = outer.path().join("project");
        let nested = root.join("engine");
        fs::create_dir_all(&nested)?;
        fs::create_dir(nested.join(".git"))?;
        fs::write(nested.join("lib.rs"), "fn example() {}")?;
        let limits = DiscoveryLimits::new(32, 65_536)?;
        for (path, project_relative) in [
            (
                nested.join(".cartographignore"),
                Some("engine/.cartographignore"),
            ),
            (outer.path().join(".codevetraignore"), None),
        ] {
            fs::write(&path, "unused.rs\n")?;
            let source = SourceRoot::open(&root)?;
            let (files, _, cache, witness) =
                QueryDiscovery::new(source.clone(), limits).observe(|| false)?;
            assert_eq!(files.len(), 1);
            fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_len(MAX_IGNORE_MARKER_BYTES + 1)?;
            for failure in [
                source.discover(limits).err(),
                cache.observe(|| false).err(),
                cache.verify(&witness, || false).err(),
            ] {
                let Some(SourceDiscoveryError::IgnoreMarkerTooLarge(marker)) = failure else {
                    return Err("missing bounded marker diagnostic".into());
                };
                assert_eq!(
                    marker
                        .project_path()
                        .map(codevetra_domain::NormalizedPath::as_str),
                    project_relative
                );
                let text = marker.to_string();
                assert!(text.contains(project_relative.unwrap_or("ancestor level 1")));
                assert!(
                    text.contains(
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .ok_or("missing fixture name")?
                    )
                );
                assert!(!text.contains(&*outer.path().to_string_lossy()));
            }
            fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn zero_reported_length_keeps_a_controlling_marker_empty_after_a_bounded_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join(CODEVETRA_IGNORE_MARKER);
        fs::write(&marker, "keep.rs\n")?;
        // Some regular virtual files expose bytes even when stat reports zero.
        assert!(!ignore_marker_carries_patterns(root.path(), &marker, 0)?);
        fs::OpenOptions::new()
            .write(true)
            .open(&marker)?
            .set_len(MAX_IGNORE_MARKER_BYTES + 1)?;
        assert!(matches!(
            ignore_marker_carries_patterns(root.path(), &marker, 0),
            Err(SourceDiscoveryError::IgnoreMarkerTooLarge(_))
        ));
        Ok(())
    }

    #[test]
    fn a_growing_marker_reads_at_most_one_sentinel_byte_and_accepts_the_exact_ceiling() {
        let mut oversized = std::io::repeat(b'x').take(MAX_IGNORE_MARKER_BYTES + 8192);
        assert_eq!(
            bounded_contents(&mut oversized, 1),
            Err(SourceDiscoveryError::Limit)
        );
        assert_eq!(oversized.limit(), 8191);
        let exact = std::io::repeat(b'x').take(MAX_IGNORE_MARKER_BYTES);
        assert_eq!(
            bounded_contents(exact, 1).map(|bytes| u64::try_from(bytes.len()).ok()),
            Ok(Some(MAX_IGNORE_MARKER_BYTES))
        );
    }
}

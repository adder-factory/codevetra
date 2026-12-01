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

fn read_marker(path: &Path, reported: u64) -> Result<Vec<u8>, SourceDiscoveryError> {
    if reported > MAX_IGNORE_MARKER_BYTES {
        return Err(SourceDiscoveryError::Limit);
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
    bounded_contents(file, reported)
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

pub(super) fn ignore_marker_carries_patterns(path: &Path, reported: u64) -> bool {
    read_marker(path, reported).is_ok_and(|bytes| carries_patterns(&bytes))
}

// Match GitignoreBuilder::add's BOM, line endings and partial parsing, using
// the bytes already admitted. Opening the path again would race the size check.
fn add_lines(builder: &mut GitignoreBuilder, path: &Path, bytes: &[u8]) -> bool {
    let mut valid = true;
    for (index, raw) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let raw = raw
            .strip_suffix(b"\n")
            .map_or(raw, |line| line.strip_suffix(b"\r").unwrap_or(line));
        let Ok(line) = std::str::from_utf8(raw) else {
            valid = false;
            continue;
        };
        let line = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            line
        };
        if builder.add_line(Some(path.to_owned()), line).is_err() {
            valid = false;
        }
    }
    valid
}

pub(super) fn compile_ignore_marker(directory: &Path) -> Option<Gitignore> {
    let path = ignore_marker_path(directory);
    let meta = fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
    let bytes = read_marker(&path, meta.len()).ok()?;
    if !carries_patterns(&bytes) {
        return None;
    }
    let mut builder = GitignoreBuilder::new(directory);
    add_lines(&mut builder, &path, &bytes)
        .then(|| builder.build().ok())
        .flatten()
}

fn walk_markers(directory: &Path, strict: bool) -> Result<Option<Gitignore>, SourceDiscoveryError> {
    let mut builder = None;
    for name in [".cartographignore", CODEVETRA_IGNORE_MARKER] {
        let path = directory.join(name);
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let bytes = read_marker(&path, meta.len())?;
        let builder = builder.get_or_insert_with(|| GitignoreBuilder::new(directory));
        if !add_lines(builder, &path, &bytes) && strict {
            return Err(SourceDiscoveryError::Walk);
        }
    }
    let Some(builder) = builder else {
        return Ok(None);
    };
    let rules = builder.build().map_err(|_| SourceDiscoveryError::Walk)?;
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

fn matcher(root: &Path) -> Result<IncrementalIgnore, SourceDiscoveryError> {
    standard(root)
        .build_matchers()
        .pop()
        .ok_or(SourceDiscoveryError::Walk)
}

/// Nearest custom match wins, ahead of .ignore, Git and repository/global
/// excludes. Each standard matcher sees only immediate children. The walk
/// itself decides descent, and leaving a directory releases its compiled rules.
pub(super) struct WalkIgnores {
    root: PathBuf,
    directory: PathBuf,
    // Only the current ancestry owns compiled rules.
    markers: Vec<Gitignore>,
    standard: IncrementalIgnore,
}

impl WalkIgnores {
    pub(super) fn new(root: &Path) -> Result<Self, SourceDiscoveryError> {
        // Validate inherited standard rules as Walk does before its first
        // entry. At depth zero the iterator neither visits nor sorts children.
        standard(root)
            .max_depth(Some(0))
            .build()
            .next()
            .transpose()
            .map_err(|_| SourceDiscoveryError::Walk)?;
        let mut rules = Self {
            root: root.to_owned(),
            directory: PathBuf::new(),
            standard: matcher(root)?,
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

    fn enter(&mut self, directory: &Path) -> Result<(), SourceDiscoveryError> {
        if self.directory == directory {
            return Ok(());
        }
        self.markers
            .retain(|rules| directory.starts_with(rules.path()));
        if self.standard.root() != directory {
            self.standard = matcher(directory)?;
        }
        let missing: Vec<_> = directory
            .ancestors()
            .take_while(|dir| !self.directory.starts_with(dir))
            .collect();
        for ancestor in missing.into_iter().rev() {
            if let Some(rules) = walk_markers(ancestor, !ancestor.starts_with(&self.root))? {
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
        if let Some(ignored) = self.custom_ignores(path, is_dir) {
            return Ok(ignored);
        }
        let name = path.file_name().ok_or(SourceDiscoveryError::Walk)?;
        Ok(self.standard.matched(name, is_dir).is_ignore())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoveryLimits, QueryDiscovery, SourceRoot};

    #[test]
    fn a_full_walk_drops_standard_rules_when_it_leaves_a_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut walk = WalkIgnores::new(root.path())?;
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
        assert_eq!(source.discover(limits), Err(SourceDiscoveryError::Limit));
        assert!(matches!(
            QueryDiscovery::new(source, limits).observe(|| false),
            Err(SourceDiscoveryError::Limit)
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

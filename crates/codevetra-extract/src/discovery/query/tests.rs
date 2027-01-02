use super::*;
use crate::discovery::test_settle::settled_directories;

use crate::{DiscoveryPolicy, RACY_WRITE_WINDOW};
use std::process::Command;
use std::{error::Error, time::Instant};

type TestResult = Result<(), Box<dyn Error>>;

struct Tree {
    fixture: tempfile::TempDir,
    query: QueryDiscovery,
}

impl Tree {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = tempfile::tempdir()?;
        for directory in ["a/deep", "b"] {
            fs::create_dir_all(fixture.path().join(directory))?;
        }
        for file in ["a/deep/keep.rs", "a/old.rs", "b/stay.rs"] {
            fs::write(fixture.path().join(file), b"pub fn example() {}\n")?;
        }
        let root = SourceRoot::open(fixture.path())?;
        Ok(Self {
            fixture,
            query: QueryDiscovery::new(root, DiscoveryLimits::new(100, 65_536)?),
        })
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.fixture.path().join(relative)
    }

    fn assert_listing_changed(&self, dirs: &[&str]) -> TestResult {
        for relative in dirs {
            let path = self.query.root.canonical_path().join(relative);
            let old = &self
                .query
                .directories
                .get(&path)
                .ok_or("missing fixture listing")?
                .stamp;
            let new = SourceStamp::directory(&fs::symlink_metadata(&path)?)
                .ok_or("missing directory stamp")?;
            assert_ne!(
                old.directory_times(),
                new.directory_times(),
                "namespace mutation must advance directory mtime or ctime for {relative}"
            );
        }
        Ok(())
    }

    fn observe(&mut self, expected: &[&str]) -> TestResult {
        let cutoff = settled_directories(self.fixture.path())?;
        let (files, evidence, next) = self.query.discover_before(Some(cutoff), &mut || false)?;
        let (full, exclusions) = self
            .query
            .root
            .discover_with_evidence(SourceDiscoveryOptions::new(self.query.limits, || false))?;
        assert_eq!(
            files.iter().map(|f| f.path().as_str()).collect::<Vec<_>>(),
            expected
        );
        assert_eq!((files, evidence), (full, exclusions));
        self.query = next;
        Ok(())
    }

    fn warm() -> Result<Self, Box<dyn Error>> {
        let mut tree = Self::new()?;
        tree.observe(&["a/deep/keep.rs", "a/old.rs", "b/stay.rs"])?;
        tree.observe(&["a/deep/keep.rs", "a/old.rs", "b/stay.rs"])?;
        assert_eq!(tree.query.reads, 0);
        Ok(tree)
    }
}

#[test]
fn permission_denied_on_listed_sources_remains_a_walk_or_read_failure() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let tree = Tree::new()?;
    let (files, _, _, _) = tree.query.observe(|| false)?;
    let path = NormalizedPath::parse("a/deep/keep.rs")?;
    assert!(files.iter().any(|file| file.path() == &path));
    let parent = tree.path("a");
    let child = parent.join("deep");
    let options = crate::SourceReadOptions::new(crate::SourceLimits::new(1024)?, || false);
    let previous = fs::metadata(&parent)?.permissions();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000))?;
    let metadata = listed_directory_metadata(&child);
    let walk = tree.query.observe(|| false);
    let unreadable = tree
        .query
        .root
        .read_listed_with_cancellation(&path, options);
    let walk_error = walkdir::WalkDir::new(&child)
        .into_iter()
        .find_map(Result::err);
    fs::set_permissions(&parent, previous)?;
    assert_eq!(metadata.err(), Some(SourceDiscoveryError::Walk));
    assert_eq!(walk.err(), Some(SourceDiscoveryError::Walk));
    assert_eq!(
        unreadable.err(),
        Some(crate::SourceReadError::FileUnavailable)
    );
    let denied = walk_error.ok_or("expected denied walk")?;
    assert_eq!(
        denied.io_error().map(std::io::Error::kind),
        Some(std::io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        super::super::listed_walk_error(&denied),
        SourceDiscoveryError::Walk
    );
    Ok(())
}

#[test]
fn full_discovery_keeps_a_disappearing_listed_entry_as_a_walk_failure() -> TestResult {
    let fixture = tempfile::tempdir()?;
    let root = SourceRoot::open(fixture.path())?;
    fs::write(root.canonical_path().join("first.rs"), "fn first() {}")?;
    let path = root.canonical_path().join("vanishes.rs");
    fs::write(&path, "fn target() {}")?;
    let mut entries = 0_u8;
    let mut collector = SourceCollector::new(
        root.canonical_path(),
        root.discovery_policy(),
        DiscoveryLimits::new(10, 65_536)?,
    );
    let mut removal = Some(path);
    let result = collector.collect_walk(
        WalkRequest {
            root: root.canonical_path(),
            prefix: None,
            nested_roots: &std::collections::BTreeSet::new(),
        },
        None,
        &mut || {
            // The walker yields the root before it reads that directory. Once it
            // yields the first file, the sorted listing already holds both.
            entries += 1;
            if entries == 2
                && let Some(path) = removal.take()
            {
                fs::remove_file(path).unwrap_or_else(|e| panic!("remove listed file: {e}"));
            }
            false
        },
    );
    assert!(removal.is_none());
    assert_eq!(result, Err(SourceDiscoveryError::Walk));

    // The full walk maps a disappearing entry back to Walk. Its underlying
    // walker must still distinguish an I/O failure on an existing path.
    let cycle = fixture.path().join("cycle");
    std::os::unix::fs::symlink("cycle", &cycle)?;
    let failure = walkdir::WalkDir::new(cycle)
        .follow_links(true)
        .into_iter()
        .find_map(Result::err)
        .ok_or("expected symlink loop")?;
    assert!(failure.io_error().is_some());
    assert_eq!(
        super::super::listed_walk_error(&failure),
        SourceDiscoveryError::Walk
    );
    Ok(())
}

/// Chained directories `d00/d01/...`. One file sorts before and one after each
/// child directory, so entries stay unread in every directory the walk closes early.
fn nested_directories(root: &Path, depth: usize) -> Result<Vec<String>, Box<dyn Error>> {
    let mut files = Vec::new();
    let mut directory = PathBuf::new();
    for level in 0..depth {
        directory.push(format!("d{level:02}"));
        fs::create_dir(root.join(&directory))?;
        for name in ["a.rs", "z.rs"] {
            let path = directory.join(name);
            fs::write(root.join(&path), "fn target() {}")?;
            files.push(path.to_str().ok_or("non-UTF-8 fixture")?.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

#[test]
fn sources_below_the_open_directory_limit_are_discovered() -> TestResult {
    let fixture = tempfile::tempdir()?;
    let root = SourceRoot::open(fixture.path())?;
    let depth = super::super::MAX_OPEN_WALK_DIRECTORIES + 2;
    let expected = nested_directories(root.canonical_path(), depth)?;
    let files = root.discover(DiscoveryLimits::new(100, 65_536)?)?;
    let found: Vec<_> = files.iter().map(|file| file.path().as_str()).collect();
    assert_eq!(found, expected);
    Ok(())
}

/// Descriptors this process holds on `directories`, matched by file identity, so
/// descriptors that other tests open do not count.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_descriptors(
    directories: &std::collections::BTreeSet<(u64, u64)>,
) -> Result<usize, std::io::Error> {
    use std::os::unix::fs::MetadataExt;
    const DESCRIPTORS: &str = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let listed = fs::read_dir(DESCRIPTORS)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut open = 0;
    for path in listed {
        // The listing's own descriptor and concurrent tests' files can close first.
        // macOS reports the directory's own device only for a reopened descriptor.
        if fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir())
            && let Ok(metadata) = fs::File::open(&path).and_then(|file| file.metadata())
            && directories.contains(&(metadata.dev(), metadata.ino()))
        {
            open += 1;
        }
    }
    Ok(open)
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn a_deep_walk_holds_no_more_directories_open_than_its_limit() -> TestResult {
    use std::os::unix::fs::MetadataExt;
    let fixture = tempfile::tempdir()?;
    let root = SourceRoot::open(fixture.path())?;
    let limit = super::super::MAX_OPEN_WALK_DIRECTORIES;
    let files = nested_directories(root.canonical_path(), limit + 2)?;
    let mut directories = std::collections::BTreeSet::new();
    for file in &files {
        for directory in Path::new(file).ancestors().skip(1) {
            let metadata = fs::metadata(root.canonical_path().join(directory))?;
            directories.insert((metadata.dev(), metadata.ino()));
        }
    }
    assert_eq!(directories.len(), limit + 3);
    let mut collector = SourceCollector::new(
        root.canonical_path(),
        root.discovery_policy(),
        DiscoveryLimits::new(100, 65_536)?,
    );
    let mut counts = Vec::new();
    collector.collect_walk(
        WalkRequest {
            root: root.canonical_path(),
            prefix: None,
            nested_roots: &std::collections::BTreeSet::new(),
        },
        None,
        &mut || {
            counts.push(open_descriptors(&directories));
            false
        },
    )?;
    let counts = counts.into_iter().collect::<Result<Vec<_>, _>>()?;
    // One poll for the root, each directory and each file.
    assert_eq!(counts.len(), directories.len() + files.len());
    assert_eq!(counts.into_iter().max(), Some(limit));
    Ok(())
}

#[test]
fn a_listed_entry_disappearing_before_metadata_is_source_drift() -> TestResult {
    let tree = Tree::new()?;
    let root = tree.query.root.canonical_path();
    let directory = root.join("b");
    let mut listing = fs::read_dir(&directory)?;
    let entry = listing.next().ok_or("empty fixture directory")??;
    let Some(Entry::File { path: Ok(path), .. }) = Entry::from_entry(&tree.query.root, &entry)?
    else {
        return Err("source file was not enumerated".into());
    };
    fs::remove_file(entry.path())?;
    let mut collector =
        SourceCollector::new(root, tree.query.root.discovery_policy(), tree.query.limits);
    assert!(matches!(
        collector.insert_walk_file(&path, &entry.path()),
        Err(SourceDiscoveryError::Changed)
    ));
    let mut scan = DirectoryScan {
        previous: &tree.query,
        next: tree.query.empty(),
        cutoff: None,
        recording: None,
    };
    let directories = scan.child_directories(root, &mut || false)?;
    assert!(directories.contains(&directory));
    fs::remove_dir(&directory)?;
    assert!(matches!(
        scan.child_directories(&directory, &mut || false),
        Err(SourceDiscoveryError::Changed)
    ));
    Ok(())
}

#[test]
fn disabling_listing_reuse_rereads_every_directory_at_both_request_fences() -> TestResult {
    let tree = Tree::warm()?;
    let mut query =
        QueryDiscovery::with_listing_reuse(tree.query.root.clone(), tree.query.limits, false);
    // Even an existing complete, settled inventory cannot authorize reuse.
    query.directories = tree.query.directories;
    let (files, exclusions, first, witness) = query.observe(|| false)?;
    assert_eq!(first.reads, 8);
    assert_eq!(first.retained_bytes(), 0);
    assert!(first.directories.is_empty());
    let (verified, evidence, last) = first.verify(&witness, || false)?;
    assert_eq!((verified, evidence), (files, exclusions));
    assert_eq!(last.reads, 8);
    assert_eq!(last.retained_bytes(), 0);
    assert!(last.directories.is_empty());
    Ok(())
}

#[test]
fn fixture_membership_edits_start_after_the_recorded_directory_stamp_has_settled() -> TestResult {
    let tree = Tree::warm()?;
    let cutoff = SystemTime::now()
        .checked_sub(RACY_WRITE_WINDOW)
        .ok_or("missing timestamp cutoff")?;
    assert!(
        tree.query
            .directories
            .values()
            .all(|listing| listing.stamp.settled(cutoff))
    );
    Ok(())
}

#[test]
fn deleted_file_disappears_without_rereading_unchanged_children() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::remove_file(tree.path("a/old.rs"))?;
    tree.assert_listing_changed(&["a"])?;
    tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
    assert_eq!(tree.query.reads, 1);
    Ok(())
}

#[test]
fn new_file_and_new_directory_are_discovered() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::write(tree.path("b/new.rs"), "pub fn new() {}")?;
    fs::create_dir(tree.path("a/child"))?;
    fs::write(tree.path("a/child/new.rs"), "pub fn another() {}")?;
    tree.assert_listing_changed(&["a", "b"])?;
    tree.observe(&[
        "a/child/new.rs",
        "a/deep/keep.rs",
        "a/old.rs",
        "b/new.rs",
        "b/stay.rs",
    ])?;
    assert_eq!(tree.query.reads, 3);
    Ok(())
}

#[test]
fn renamed_files_and_directories_replace_the_old_paths() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::rename(tree.path("a/deep"), tree.path("a/moved"))?;
    fs::rename(tree.path("b/stay.rs"), tree.path("b/renamed.rs"))?;
    tree.assert_listing_changed(&["a", "b"])?;
    tree.observe(&["a/moved/keep.rs", "a/old.rs", "b/renamed.rs"])?;
    assert_eq!(tree.query.reads, 3);
    Ok(())
}

#[test]
fn rename_across_directories_refreshes_both_parents() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::rename(tree.path("a/old.rs"), tree.path("b/new.rs"))?;
    tree.assert_listing_changed(&["a", "b"])?;
    tree.observe(&["a/deep/keep.rs", "b/new.rs", "b/stay.rs"])?;
    assert_eq!(tree.query.reads, 2);
    Ok(())
}

#[test]
fn edited_ignore_inputs_apply_through_cached_directories_with_unchanged_mtime() -> TestResult {
    let mut cases = Vec::new();
    for ignore in [
        ".gitignore",
        ".ignore",
        ".cartographignore",
        ".codevetraignore",
        ".git/info/exclude",
    ] {
        let tree = Tree::new()?;
        fs::create_dir_all(tree.path(".git/info"))?;
        let path = tree.path(ignore);
        fs::write(&path, "a/old.rs\n")?;
        cases.push((tree, path, ignore != ".git/info/exclude"));
    }
    // Set up the five independent trees before their first observation and
    // remove all five inputs before the final one, sharing both settle windows.
    for (tree, path, _) in &mut cases {
        tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
        let mtime = fs::metadata(tree.path(""))?.modified()?;
        fs::write(path, "a/deep/\n")?;
        assert_eq!(fs::metadata(tree.path(""))?.modified()?, mtime);
        tree.observe(&["a/old.rs", "b/stay.rs"])?;
    }
    for (tree, path, changed_root) in &cases {
        fs::remove_file(path)?;
        if *changed_root {
            tree.assert_listing_changed(&[""])?;
        }
    }
    for (mut tree, _, _) in cases {
        tree.observe(&["a/deep/keep.rs", "a/old.rs", "b/stay.rs"])?;
    }
    Ok(())
}

#[test]
fn empty_marker_updates_and_symlink_replacements_prune_cached_descendants() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::write(tree.path("a/.codevetraignore"), "")?;
    tree.assert_listing_changed(&["a"])?;
    tree.observe(&["b/stay.rs"])?;
    fs::write(tree.path("a/.codevetraignore"), "old.rs\n")?;
    tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
    let outside = tempfile::tempdir()?;
    fs::rename(tree.path("a"), outside.path().join("a"))?;
    std::os::unix::fs::symlink(outside.path().join("a"), tree.path("a"))?;
    tree.assert_listing_changed(&[""])?;
    tree.observe(&["b/stay.rs"])?;
    Ok(())
}

#[test]
fn recent_directory_stamps_never_reuse_a_listing_and_file_sizes_stay_live() -> TestResult {
    let mut tree = Tree::warm()?;
    fs::write(tree.path("a/old.rs"), b"fn resized() {}")?;
    let (files, _, cold) = tree
        .query
        .discover_before(Some(SystemTime::UNIX_EPOCH), &mut || false)?;
    assert!(cold.directories.is_empty());
    assert!(cold.reads >= 4);
    assert_eq!(
        files
            .iter()
            .find(|f| f.path().as_str() == "a/old.rs")
            .map(DiscoveredSource::byte_size),
        Some(15)
    );
    tree.observe(&["a/deep/keep.rs", "a/old.rs", "b/stay.rs"])?;
    assert_eq!(tree.query.reads, 0);
    Ok(())
}

#[test]
#[ignore = "paired discovery measurements on 21,000 source files"]
fn measure_directory_discovery_on_unchanged_and_edited_trees() -> TestResult {
    let fixture = tempfile::tempdir()?;
    for dir in 0..210 {
        let path = fixture
            .path()
            .join(format!("src/group_{:02}/part_{dir:03}", dir / 10));
        fs::create_dir_all(&path)?;
        for file in 0..100 {
            fs::write(
                path.join(format!("file_{file:03}.rs")),
                b"pub fn example() {}\n",
            )?;
        }
    }
    for args in [&["init", "--quiet"][..], &["add", "--force", "src"][..]] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(fixture.path())
                .args(args)
                .status()?
                .success()
        );
    }
    let root = SourceRoot::open(fixture.path())?;
    let limits = DiscoveryLimits::new(30_000, 16 * 1_048_576)?;
    settled_directories(root.canonical_path())?;
    let (_, _, warm, _) = QueryDiscovery::new(root.clone(), limits).observe(|| false)?;
    for edited in [false, true] {
        if edited {
            fs::remove_file(fixture.path().join("src/group_00/part_000/file_000.rs"))?;
            fs::rename(
                fixture.path().join("src/group_01/part_011/file_001.rs"),
                fixture.path().join("src/group_02/part_021/added.rs"),
            )?;
        }
        let mut full_times = Vec::new();
        let mut cached_times = Vec::new();
        let mut reads = Vec::new();
        for _ in 0..5 {
            let start = Instant::now();
            let (full, exclusions) =
                root.discover_with_evidence(SourceDiscoveryOptions::new(limits, || false))?;
            full_times.push(start.elapsed().as_secs_f64() * 1000.0);
            let start = Instant::now();
            let (cached, evidence, next, _witness) = warm.observe(|| false)?;
            cached_times.push(start.elapsed().as_secs_f64() * 1000.0);
            reads.push(next.reads);
            assert_eq!(cached, full);
            assert_eq!(evidence, exclusions);
        }
        full_times.sort_by(f64::total_cmp);
        cached_times.sort_by(f64::total_cmp);
        println!(
            "discovery edited={edited} full_median_ms={:.2} cached_median_ms={:.2} directory_reads={reads:?} retained_bytes={}",
            full_times[2], cached_times[2], warm.retained
        );
    }
    Ok(())
}

#[test]
fn tracked_membership_and_nested_repository_policy_are_checked_live() -> TestResult {
    let mut tree = Tree::new()?;
    let git = |root: &Path, args: &[&str]| -> TestResult {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .status()?
                .success()
        );
        Ok(())
    };
    git(tree.fixture.path(), &["init", "--quiet"])?;
    fs::write(tree.path(".gitignore"), "a/old.rs\n")?;
    tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
    git(tree.fixture.path(), &["add", "--force", "a/old.rs"])?;
    tree.observe(&["a/deep/keep.rs", "a/old.rs", "b/stay.rs"])?;
    git(
        tree.fixture.path(),
        &["rm", "--cached", "--quiet", "a/old.rs"],
    )?;
    tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
    git(&tree.path("b"), &["init", "--quiet"])?;
    tree.assert_listing_changed(&["b"])?;
    let policy = DiscoveryPolicy::new(&[], crate::NestedRepositoryPolicy::new(true, false))?;
    tree.query = QueryDiscovery::new(
        SourceRoot::open_with_policy(tree.fixture.path(), policy)?,
        tree.query.limits,
    );
    tree.observe(&["a/deep/keep.rs"])?;
    fs::write(tree.path(".gitmodules"), "[submodule \"part\"]\npath = b\n")?;
    tree.assert_listing_changed(&[""])?;
    tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
    Ok(())
}

#[test]
fn changing_parent_or_symlinked_ignore_files_updates_cached_candidates() -> TestResult {
    let outer = tempfile::tempdir()?;
    let project = tempfile::tempdir_in(outer.path())?;
    fs::create_dir(project.path().join("src"))?;
    fs::write(project.path().join("src/a.rs"), "pub fn a(){}")?;
    let external = outer.path().join("patterns");
    fs::write(&external, "other.rs\n")?;
    std::os::unix::fs::symlink(&external, project.path().join(".codevetraignore"))?;
    let query = QueryDiscovery::new(
        SourceRoot::open(project.path())?,
        DiscoveryLimits::new(10, 4096)?,
    );
    let mut tree = Tree {
        fixture: project,
        query,
    };
    tree.observe(&["src/a.rs"])?;
    fs::write(&external, "a.rs\n")?;
    tree.observe(&[])?;
    fs::write(&external, "other.rs\n")?;
    tree.observe(&["src/a.rs"])?;
    fs::write(outer.path().join(".ignore"), "a.rs\n")?;
    tree.observe(&[])?;
    Ok(())
}

#[test]
fn global_git_excludes_are_reloaded_for_an_unchanged_checkout() -> TestResult {
    const CHILD: &str = "CODEVETRA_TEST_DISCOVERY_GLOBAL_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let settings = tempfile::tempdir()?;
        std::env::set_current_dir(settings.path())?;
        fs::write(
            settings.path().join("gitconfig"),
            "[core]\nexcludesFile = ignore\n",
        )?;
        let global = settings.path().join("ignore");
        let mut tree = Tree::new()?;
        fs::create_dir(tree.path(".git"))?;
        fs::write(&global, "old.rs\n")?;
        tree.observe(&["a/deep/keep.rs", "b/stay.rs"])?;
        fs::write(&global, "stay.rs\n")?;
        tree.observe(&["a/deep/keep.rs", "a/old.rs"])?;
        assert_eq!(tree.query.reads, 0);
        return Ok(());
    }
    // Only this child runs the single test with an isolated Git configuration.
    let child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "discovery::query::tests::global_git_excludes_are_reloaded_for_an_unchanged_checkout",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("GIT_CONFIG_GLOBAL", "gitconfig")
        .output()?;
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    Ok(())
}

#[test]
fn exhausting_listing_storage_keeps_discovery_and_cancellation_complete() -> TestResult {
    let tree = Tree::new()?;
    let previous = &tree.query;
    let mut scan = DirectoryScan {
        previous,
        next: QueryDiscovery::new(previous.root.clone(), previous.limits),
        cutoff: Some(settled_directories(previous.root.canonical_path())?),
        recording: None,
    };
    scan.next.retained = CACHE_BYTES - 1;
    let path = tree.path("a");
    let children = scan.child_directories(&path, &mut || false)?;
    assert_eq!(children, vec![path.join("deep")]);
    assert!(scan.next.directories.is_empty());
    assert_eq!(scan.next.retained, CACHE_BYTES - 1);
    let mut visits = 0;
    let result = scan.visit(&path, false, &mut || true, |_| {
        visits += 1;
        Ok(())
    });
    assert_eq!(result, Err(SourceDiscoveryError::Cancelled));
    assert_eq!(visits, 0);
    let limits = DiscoveryLimits::new(1, 4096)?;
    assert!(matches!(
        QueryDiscovery::new(previous.root.clone(), limits).discover(|| false),
        Err(SourceDiscoveryError::Limit)
    ));
    Ok(())
}

#[test]
fn normalized_aliases_keep_the_full_walks_deterministic_size() -> TestResult {
    let fixture = tempfile::tempdir()?;
    fs::create_dir(fixture.path().join("src"))?;
    fs::write(fixture.path().join("src/a.rs"), "first")?;
    fs::write(fixture.path().join("src\\a.rs"), "different size")?;
    let root = SourceRoot::open(fixture.path())?;
    let single = DiscoveredSource::new(NormalizedPath::parse("src/a.rs")?, 5);
    let limits = DiscoveryLimits::new(1, single.modeled_retained_bytes())?;
    let full = root.discover(limits)?;
    let empty = QueryDiscovery::new(root.clone(), limits);
    let mut scan = DirectoryScan {
        previous: &empty,
        next: QueryDiscovery::new(root.clone(), limits),
        cutoff: Some(settled_directories(root.canonical_path())?),
        recording: None,
    };
    let mut collector =
        SourceCollector::new(root.canonical_path(), root.discovery_policy(), limits);
    collector.alternate_limit = 0;
    collector.collect_walk(
        WalkRequest {
            root: root.canonical_path(),
            prefix: None,
            nested_roots: &std::collections::BTreeSet::new(),
        },
        Some(&mut scan),
        &mut || false,
    )?;
    assert_eq!(collector.finish()?.0, full);
    let (query, _, _, _) = QueryDiscovery::new(root.clone(), limits).observe(|| false)?;
    assert_eq!(query, full);
    let replay = QueryDiscovery::new(root, DiscoveryLimits::new(1, 65_536)?);
    let (_, _, cache, witness) = replay.observe(|| false)?;
    assert_eq!(cache.verify(&witness, || false)?.0, full);
    assert_eq!(query.len(), 1);
    assert_eq!(query[0].byte_size(), 5);
    Ok(())
}

#[test]
fn a_closing_fence_rejects_new_subtrees_and_keeps_the_original_root_and_memory_bound() -> TestResult
{
    let tree = Tree::warm()?;
    let (original, _, cached, witness) = tree.query.observe(|| false)?;
    assert_eq!(cached.verify(&witness, || false)?.0, original);
    fs::create_dir(tree.path("a/new"))?;
    tree.assert_listing_changed(&["a"])?;
    // A literal Unix name can contain a parent component after CodeVetra path
    // normalization. A fresh discovery would reach and reject this directory.
    fs::create_dir(tree.path("a/new").join(r"invalid\..\child"))?;
    assert!(matches!(
        cached.verify(&witness, || false),
        Err(SourceDiscoveryError::Changed)
    ));
    assert!(matches!(
        cached.root.discover(cached.limits),
        Err(SourceDiscoveryError::InvalidPath)
    ));
    let other = Tree::new()?;
    assert!(matches!(
        other.query.verify(&witness, || false),
        Err(SourceDiscoveryError::Changed)
    ));
    let empty = tempfile::tempdir()?;
    let tiny = QueryDiscovery::new(
        SourceRoot::open(empty.path())?,
        DiscoveryLimits::new(10, 1)?,
    );
    let (sources, _, current, witness) = tiny.observe(|| false)?;
    assert_eq!(sources, [] as [DiscoveredSource; 0]);
    assert!(matches!(
        current.verify(&witness, || false),
        Err(SourceDiscoveryError::ResourceLimit)
    ));
    Ok(())
}

#[test]
fn closing_validation_rechecks_linked_worktree_excludes_and_newly_tracked_paths() -> TestResult {
    let project = tempfile::tempdir()?;
    let checkout = project.path().join("linked");
    let main = project.path().join("main");
    fs::create_dir(&main)?;
    let git = |directory: &Path, args: &[&std::ffi::OsStr]| -> TestResult {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(directory)
                .args(args)
                .status()?
                .success()
        );
        Ok(())
    };
    git(&main, &["init".as_ref(), "--quiet".as_ref()])?;
    fs::write(main.join("seed.rs"), "pub fn seed() {}\n")?;
    git(&main, &["add".as_ref(), "seed.rs".as_ref()])?;
    let commit = [
        "-c",
        "user.name=Example",
        "-c",
        "user.email=example@example.invalid",
        "-c",
        "commit.gpgSign=false",
        "-c",
        "core.hooksPath=/dev/null",
        "commit",
        "--quiet",
        "-m",
        "fixture",
    ];
    git(&main, &commit.iter().map(AsRef::as_ref).collect::<Vec<_>>())?;
    git(
        &main,
        &[
            "worktree".as_ref(),
            "add".as_ref(),
            "--quiet".as_ref(),
            "--detach".as_ref(),
            checkout.as_os_str(),
            "HEAD".as_ref(),
        ],
    )?;
    let exclude = main.join(".git/info/exclude");
    fs::write(&exclude, "hidden.rs\n")?;
    fs::write(checkout.join("hidden.rs"), "pub fn hidden() {}\n")?;
    let limits = DiscoveryLimits::new(10, 65_536)?;
    let root = SourceRoot::open(&checkout)?;
    settled_directories(root.canonical_path())?;
    let (files, _, cached, witness) =
        QueryDiscovery::new(root.clone(), limits).observe(|| false)?;
    assert_eq!(
        files.iter().map(|f| f.path().as_str()).collect::<Vec<_>>(),
        ["seed.rs"]
    );
    assert_eq!(cached.verify(&witness, || false)?.0, files);
    let directory_mtime = fs::metadata(&checkout)?.modified()?;
    fs::write(&exclude, "other.rs\n")?;
    assert_eq!(fs::metadata(&checkout)?.modified()?, directory_mtime);
    assert!(matches!(
        cached.verify(&witness, || false),
        Err(SourceDiscoveryError::Changed)
    ));
    assert_eq!(cached.discover(|| false)?.0, root.discover(limits)?);
    fs::write(&exclude, "hidden.rs\n")?;
    git(
        &checkout,
        &["add".as_ref(), "--force".as_ref(), "hidden.rs".as_ref()],
    )?;
    assert!(matches!(
        cached.verify(&witness, || false),
        Err(SourceDiscoveryError::Changed)
    ));
    assert_eq!(cached.discover(|| false)?.0.len(), 2);
    Ok(())
}

#[test]
fn a_witness_rejects_a_different_policy_at_the_same_root() -> TestResult {
    let tree = Tree::warm()?;
    let (_, _, _, witness) = tree.query.observe(|| false)?;
    let policy = DiscoveryPolicy::new(
        &["a/**".to_owned()],
        crate::NestedRepositoryPolicy::new(false, false),
    )?;
    let changed = QueryDiscovery::new(
        SourceRoot::open_with_policy(tree.fixture.path(), policy)?,
        tree.query.limits,
    );
    assert!(matches!(
        changed.verify(&witness, || false),
        Err(SourceDiscoveryError::Changed)
    ));
    let equivalent = QueryDiscovery::new(SourceRoot::open(tree.fixture.path())?, tree.query.limits);
    assert_eq!(equivalent.verify(&witness, || false)?.0.len(), 3);
    Ok(())
}

//! Reuse of content observations for unchanged files in query freshness scans.
//!
//! A query scan still discovers every file and reads every file's metadata.
//! An earlier content hash is reused only when the file's device, inode, size,
//! modification time and status-change time all equal the stamp taken before
//! its bytes were last read, every directory between the project root and the
//! file is a plain directory, and both times preceded that earlier scan by
//! more than the racy-write window. Any later write advances the status-change
//! time, which userspace cannot set, so an equal stamp proves the bytes are the
//! ones already hashed. Index publication and its verification never reuse
//! observations; they always read every byte.

use codevetra_config::ProjectSourceSettings;
use codevetra_domain::{ContentDigest, NormalizedPath};
use codevetra_extract::DiscoveredSource;
use std::{
    collections::{HashMap, hash_map::Entry},
    fs::Metadata,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A write this close to a scan's start can share a coarse filesystem
/// timestamp with a later write. Two seconds covers FAT's granularity.
const RACY_WRITE_WINDOW: Duration = Duration::from_secs(2);
/// Modeled retained bytes of one owner's observations.
const MAXIMUM_RETAINED_BYTES: usize = 64 * 1_048_576;
/// Modeled bytes of one retained observation beyond its path text.
const OBSERVATION_BYTES: usize = 192;

/// Seconds and nanoseconds since the Unix epoch.
type Instant = (i64, i64);

/// Metadata identity of a regular file, taken before its bytes are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: Instant,
    changed: Instant,
}

impl FileStamp {
    /// Stamp a regular file without following a final symlink. Platforms
    /// without a status-change time and inode never produce a stamp.
    fn read(path: &Path) -> Option<Self> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        if !metadata.file_type().is_file() {
            return None;
        }
        let (device, inode, modified, changed) = platform_identity(&metadata)?;
        Some(Self {
            device,
            inode,
            bytes: metadata.len(),
            modified,
            changed,
        })
    }

    /// Both times precede `cutoff`, so any later write must change the stamp.
    fn settled(&self, cutoff: Instant) -> bool {
        self.modified < cutoff && self.changed < cutoff
    }
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "platforms without an inode and status-change time return None"
)]
fn platform_identity(metadata: &Metadata) -> Option<(u64, u64, Instant, Instant)> {
    use std::os::unix::fs::MetadataExt as _;
    Some((
        metadata.dev(),
        metadata.ino(),
        (metadata.mtime(), metadata.mtime_nsec()),
        (metadata.ctime(), metadata.ctime_nsec()),
    ))
}

#[cfg(not(unix))]
fn platform_identity(_metadata: &Metadata) -> Option<(u64, u64, Instant, Instant)> {
    None
}

/// Every input that can change an unchanged file's observation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ObservationPolicy {
    settings: ProjectSourceSettings,
    excludes: Vec<String>,
    maximum_bytes: usize,
}

impl ObservationPolicy {
    pub(crate) fn new(
        settings: ProjectSourceSettings,
        excludes: Vec<String>,
        maximum_bytes: usize,
    ) -> Self {
        Self {
            settings,
            excludes,
            maximum_bytes,
        }
    }
}

/// One admitted file's content observation and the stamp taken before reading it.
#[derive(Clone)]
pub(crate) struct ObservedFile {
    pub(crate) stamp: FileStamp,
    pub(crate) hash: ContentDigest,
    pub(crate) bytes: u64,
    pub(crate) v1: bool,
}

/// Settled observations of one complete scan under one source policy.
pub(crate) struct ObservedSources {
    policy: ObservationPolicy,
    files: HashMap<NormalizedPath, ObservedFile>,
    retained_bytes: usize,
    maximum_retained_bytes: usize,
    racy_write_window: Duration,
}

impl ObservedSources {
    /// An empty set that records observations made under `policy`.
    pub(crate) fn new(policy: ObservationPolicy) -> Self {
        Self {
            policy,
            files: HashMap::new(),
            retained_bytes: 0,
            maximum_retained_bytes: MAXIMUM_RETAINED_BYTES,
            racy_write_window: RACY_WRITE_WINDOW,
        }
    }

    /// Let a test observe files it has just written.
    #[cfg(all(test, unix))]
    pub(crate) const fn with_racy_write_window(mut self, window: Duration) -> Self {
        self.racy_write_window = window;
        self
    }

    /// Replace one recorded hash to prove a later scan reused it.
    #[cfg(all(test, unix))]
    pub(crate) fn forge_hash(&mut self, path: &NormalizedPath, hash: ContentDigest) -> bool {
        self.files
            .get_mut(path)
            .map(|file| file.hash = hash)
            .is_some()
    }

    /// `latest` only when it was observed under exactly `policy`.
    pub(crate) fn matching(
        latest: Option<Arc<Self>>,
        policy: &ObservationPolicy,
    ) -> Option<Arc<Self>> {
        latest.filter(|latest| &latest.policy == policy)
    }

    /// Retain one settled observation while the modeled bound allows it.
    pub(crate) fn record(&mut self, path: NormalizedPath, file: ObservedFile) {
        let bytes = path.as_str().len().saturating_add(OBSERVATION_BYTES);
        if self.retained_bytes.saturating_add(bytes) > self.maximum_retained_bytes {
            return;
        }
        if let Entry::Vacant(slot) = self.files.entry(path) {
            slot.insert(file);
            self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        }
    }

    fn get(&self, path: &NormalizedPath, stamp: &FileStamp) -> Option<&ObservedFile> {
        self.files.get(path).filter(|file| &file.stamp == stamp)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
}

/// The latest complete observation set of one project owner.
#[derive(Default)]
pub(crate) struct ObservationCache(Mutex<Option<Arc<ObservedSources>>>);

impl ObservationCache {
    pub(crate) fn latest(&self) -> Option<Arc<ObservedSources>> {
        self.0.lock().ok().and_then(|latest| latest.clone())
    }

    pub(crate) fn replace(&self, next: ObservedSources) {
        if let Ok(mut latest) = self.0.lock() {
            *latest = Some(Arc::new(next));
        }
    }
}

/// One scan's view of earlier observations and of plain source directories.
pub(crate) struct ObservationReuse<'a> {
    root: &'a Path,
    previous: Option<&'a ObservedSources>,
    cutoff: Instant,
    plain_directories: HashMap<String, bool>,
}

impl<'a> ObservationReuse<'a> {
    /// Fix the racy-write cutoff before any file in this scan is stamped and
    /// verify every source directory below the root is not a symlink.
    pub(crate) fn new(
        root: &'a Path,
        previous: Option<&'a ObservedSources>,
        next: &ObservedSources,
        files: &[DiscoveredSource],
    ) -> Self {
        let cutoff = SystemTime::now()
            .checked_sub(next.racy_write_window)
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or((i64::MIN, 0), |elapsed| {
                (
                    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MIN),
                    i64::from(elapsed.subsec_nanos()),
                )
            });
        let mut reuse = Self {
            root,
            previous,
            cutoff,
            plain_directories: HashMap::new(),
        };
        for file in files {
            if let Some((parent, _)) = file.path().as_str().rsplit_once('/') {
                reuse.verify_directory(parent);
            }
        }
        reuse
    }

    fn verify_directory(&mut self, directory: &str) -> bool {
        if let Some(plain) = self.plain_directories.get(directory) {
            return *plain;
        }
        let parent_plain = directory
            .rsplit_once('/')
            .is_none_or(|(parent, _)| self.verify_directory(parent));
        let plain = parent_plain
            && std::fs::symlink_metadata(self.root.join(directory))
                .is_ok_and(|metadata| metadata.file_type().is_dir());
        self.plain_directories.insert(directory.to_owned(), plain);
        plain
    }

    /// A settled stamp for a file below plain directories, or `None` when its
    /// bytes must be read without recording the observation.
    pub(crate) fn stamp(&self, path: &NormalizedPath) -> Option<FileStamp> {
        let plain = path
            .as_str()
            .rsplit_once('/')
            .is_none_or(|(parent, _)| self.plain_directories.get(parent) == Some(&true));
        if !plain {
            return None;
        }
        FileStamp::read(&self.root.join(path.as_str())).filter(|stamp| stamp.settled(self.cutoff))
    }

    /// The earlier observation of exactly this stamped file, if any.
    pub(crate) fn previous(
        &self,
        path: &NormalizedPath,
        stamp: &FileStamp,
    ) -> Option<&ObservedFile> {
        self.previous?.get(path, stamp)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn policy(maximum_bytes: usize) -> ObservationPolicy {
        ObservationPolicy::new(ProjectSourceSettings::default(), Vec::new(), maximum_bytes)
    }

    #[test]
    fn a_recent_write_is_never_settled_and_a_changed_policy_drops_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("src"))?;
        std::fs::write(root.path().join("src/a.rs"), "pub fn a() {}\n")?;
        let files = vec![DiscoveredSource::new(
            NormalizedPath::parse("src/a.rs")?,
            14,
        )];
        let next = ObservedSources::new(policy(10));
        let reuse = ObservationReuse::new(root.path(), None, &next, &files);
        // Just written: inside the racy window, so it must be read and not recorded.
        assert_eq!(reuse.stamp(files[0].path()), None);
        let latest = Arc::new(ObservedSources::new(policy(10)));
        assert!(ObservedSources::matching(Some(Arc::clone(&latest)), &policy(10)).is_some());
        assert!(ObservedSources::matching(Some(latest), &policy(11)).is_none());
        Ok(())
    }

    #[test]
    fn stamps_change_with_any_rewrite_and_symlinked_directories_are_never_stamped()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("src"))?;
        std::fs::write(root.path().join("src/a.rs"), "pub fn a() {}\n")?;
        std::fs::write(outside.path().join("b.rs"), "pub fn b() {}\n")?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked"))?;
        let before = FileStamp::read(&root.path().join("src/a.rs")).ok_or("no stamp")?;
        // Same length, rewritten in place: the status-change time must advance.
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(root.path().join("src/a.rs"), "pub fn b() {}\n")?;
        let after = FileStamp::read(&root.path().join("src/a.rs")).ok_or("no stamp")?;
        assert_ne!(before, after);
        let files = vec![
            DiscoveredSource::new(NormalizedPath::parse("src/a.rs")?, 14),
            DiscoveredSource::new(NormalizedPath::parse("linked/b.rs")?, 14),
        ];
        let next = ObservedSources::new(policy(10)).with_racy_write_window(Duration::ZERO);
        let reuse = ObservationReuse {
            cutoff: (i64::MAX, 0),
            ..ObservationReuse::new(root.path(), None, &next, &files)
        };
        assert!(reuse.stamp(files[0].path()).is_some());
        assert_eq!(reuse.stamp(files[1].path()), None);
        Ok(())
    }

    #[test]
    fn only_an_identical_stamp_reuses_an_observation_and_retention_is_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("a.rs"), "pub fn a() {}\n")?;
        let path = NormalizedPath::parse("a.rs")?;
        let stamp = FileStamp::read(&root.path().join("a.rs")).ok_or("no stamp")?;
        let observed = ObservedFile {
            stamp,
            hash: ContentDigest::from_bytes([7; 32]),
            bytes: 14,
            v1: true,
        };
        let mut sources = ObservedSources::new(policy(10));
        sources.record(path.clone(), observed.clone());
        let files = vec![DiscoveredSource::new(path.clone(), 14)];
        let reuse = ObservationReuse::new(root.path(), Some(&sources), &sources, &files);
        assert!(reuse.previous(&path, &stamp).is_some());
        let moved = FileStamp {
            inode: stamp.inode.wrapping_add(1),
            ..stamp
        };
        assert!(reuse.previous(&path, &moved).is_none());
        let mut bounded = ObservedSources::new(policy(10));
        assert_eq!(bounded.maximum_retained_bytes, MAXIMUM_RETAINED_BYTES);
        bounded.maximum_retained_bytes = 3 * (OBSERVATION_BYTES + 8);
        for index in 0..5 {
            bounded.record(
                NormalizedPath::parse(&format!("f{index}.rs"))?,
                observed.clone(),
            );
        }
        assert_eq!(bounded.len(), 3);
        assert!(bounded.retained_bytes <= bounded.maximum_retained_bytes);
        Ok(())
    }
}

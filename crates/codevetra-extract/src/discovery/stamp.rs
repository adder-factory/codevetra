//! Filesystem identity shared by query file hashing and directory discovery.

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// A recent write can share a coarse timestamp with a later write.
pub const RACY_WRITE_WINDOW: Duration = Duration::from_secs(2);

/// Device, inode, size, modification and status-change times observed before a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceStamp {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl SourceStamp {
    /// Stamp only a regular file without following a final symlink.
    #[must_use]
    pub fn read(path: &Path) -> Option<Self> {
        let metadata = fs::symlink_metadata(path).ok()?;
        metadata
            .is_file()
            .then(|| Self::from_metadata(&metadata))
            .flatten()
    }

    pub(super) fn directory(metadata: &fs::Metadata) -> Option<Self> {
        metadata
            .is_dir()
            .then(|| Self::from_metadata(metadata))
            .flatten()
    }

    #[cfg(all(test, unix))]
    pub(super) fn directory_times(&self) -> ((i64, i64), (i64, i64)) {
        (self.modified, self.changed)
    }

    #[cfg(unix)]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "a platform without an inode and change time cannot supply this identity"
    )]
    fn from_metadata(metadata: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    #[cfg(not(unix))]
    fn from_metadata(_: &fs::Metadata) -> Option<Self> {
        None
    }

    /// Both filesystem times must strictly precede the scan's racy-write cutoff.
    #[must_use]
    pub fn settled(&self, cutoff: SystemTime) -> bool {
        let Ok(elapsed) = cutoff.duration_since(UNIX_EPOCH) else {
            return false;
        };
        let Ok(secs) = i64::try_from(elapsed.as_secs()) else {
            return false;
        };
        let time = (secs, i64::from(elapsed.subsec_nanos()));
        self.modified < time && self.changed < time
    }
}

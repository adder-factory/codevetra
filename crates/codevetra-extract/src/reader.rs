use std::{
    fmt,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

use codevetra_domain::NormalizedPath;
use thiserror::Error;

use crate::{
    DiscoveryPolicy, SnapshotError, SourceLimits, SourceSnapshot, snapshot::StreamedSource,
};

const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_UTF8_CARRY_BYTES: usize = 3;

/// Canonical project root used for symlink-aware bounded source reads.
#[derive(Clone)]
pub struct SourceRoot {
    canonical: Arc<PathBuf>,
    discovery_policy: DiscoveryPolicy,
}

/// Validated size policy plus a caller-owned cooperative read-cancellation probe.
pub struct SourceReadOptions<Cancel> {
    limits: SourceLimits,
    cancelled: Cancel,
}

impl<Cancel> SourceReadOptions<Cancel> {
    /// Bind source-size and cancellation policy for one bounded read.
    pub const fn new(limits: SourceLimits, cancelled: Cancel) -> Self {
        Self { limits, cancelled }
    }
}

impl SourceRoot {
    /// Resolve and validate one directory root before any project-relative reads.
    /// # Errors
    ///
    /// Returns an error if the default discovery policy cannot be built or
    /// `root` cannot be canonicalized as a readable directory.
    pub fn open(root: &Path) -> Result<Self, SourceReadError> {
        let policy = DiscoveryPolicy::v1_defaults().map_err(|_| SourceReadError::InvalidPolicy)?;
        Self::open_with_policy(root, policy)
    }

    /// Resolve a directory root with one validated project discovery policy.
    /// # Errors
    ///
    /// Returns an error if `root` cannot be canonicalized, statted, or proven
    /// to be a directory.
    pub fn open_with_policy(
        root: &Path,
        discovery_policy: DiscoveryPolicy,
    ) -> Result<Self, SourceReadError> {
        let canonical = fs::canonicalize(root).map_err(|_| SourceReadError::RootUnavailable)?;
        let metadata = fs::metadata(&canonical).map_err(|_| SourceReadError::RootUnavailable)?;
        if !metadata.is_dir() {
            return Err(SourceReadError::RootUnavailable);
        }
        Ok(Self {
            canonical: Arc::new(canonical),
            discovery_policy,
        })
    }

    /// Read one supported source file under the configured root.
    /// # Errors
    ///
    /// Returns an error if policy rejects the path, resolution escapes the
    /// root, the file is unsafe/unreadable/oversized, or snapshot validation fails.
    pub fn read(
        &self,
        path: &NormalizedPath,
        limits: SourceLimits,
    ) -> Result<SourceSnapshot, SourceReadError> {
        self.read_with_cancellation(path, SourceReadOptions::new(limits, || false))
    }

    /// Read in bounded chunks while polling a supervisor-owned cancellation probe.
    /// # Errors
    ///
    /// Returns an error on cancellation, policy rejection, root escape,
    /// symlink/non-file input, read/size drift, I/O failure, or invalid snapshot bytes.
    pub fn read_with_cancellation<Cancel>(
        &self,
        path: &NormalizedPath,
        options: SourceReadOptions<Cancel>,
    ) -> Result<SourceSnapshot, SourceReadError>
    where
        Cancel: FnMut() -> bool,
    {
        self.read_listed_with_cancellation(path, options)?
            .ok_or(SourceReadError::FileUnavailable)
    }

    /// Read an enumerated file. An absent path or parent at the actual read returns
    /// `None`, even when another writer recreates the path immediately afterwards.
    /// # Errors
    /// Propagates cancellation, root escapes, invalid source, limits and other I/O failures.
    pub fn read_listed_with_cancellation<Cancel: FnMut() -> bool>(
        &self,
        path: &NormalizedPath,
        options: SourceReadOptions<Cancel>,
    ) -> Result<Option<SourceSnapshot>, SourceReadError> {
        let SourceReadOptions {
            limits,
            mut cancelled,
        } = options;
        if cancelled() {
            return Err(SourceReadError::Cancelled);
        }
        let Some((mut file, capacity)) = self.open_source(path, limits)? else {
            return Ok(None);
        };
        let mut utf8 = Utf8Accumulator::with_capacity(capacity)?;
        let mut hasher = blake3::Hasher::new();
        let mut byte_size = 0_usize;
        let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
        loop {
            if cancelled() {
                return Err(SourceReadError::Cancelled);
            }
            let Some(read) = existing_source(file.read(&mut chunk))? else {
                return Ok(None);
            };
            if read == 0 {
                break;
            }
            let next_size = byte_size
                .checked_add(read)
                .ok_or(SourceReadError::SourceTooLarge)?;
            if next_size > limits.max_source_bytes() {
                return Err(SourceReadError::SourceTooLarge);
            }
            hasher.update(&chunk[..read]);
            utf8.push(&chunk[..read])?;
            byte_size = next_size;
        }
        if cancelled() {
            return Err(SourceReadError::Cancelled);
        }
        let source = utf8.finish()?;
        let content_hash =
            codevetra_domain::ContentDigest::from_bytes(*hasher.finalize().as_bytes());
        let snapshot = SourceSnapshot::from_streamed_source(
            path.as_str(),
            StreamedSource::new(source, content_hash),
            limits,
        )
        .map_err(map_snapshot_error)?;
        if !self.discovery_policy.allows_language(snapshot.language()) {
            return Err(SourceReadError::UnsupportedLanguage);
        }
        Ok(Some(snapshot))
    }

    /// Size of an enumerated file that this root admits, without reading its content.
    /// An absent path returns `None`.
    /// # Errors
    /// Propagates unsupported files, root escapes and I/O failures.
    pub fn listed_size(&self, path: &NormalizedPath) -> Result<Option<u64>, SourceReadError> {
        Ok(self.admitted_target(path)?.map(|(_, size)| size))
    }

    fn admitted_target(
        &self,
        path: &NormalizedPath,
    ) -> Result<Option<(PathBuf, u64)>, SourceReadError> {
        if !self.discovery_policy.supports_path(path.as_str()) {
            return Err(SourceReadError::UnsupportedLanguage);
        }
        if self.discovery_policy.excludes(path.as_str()) {
            return Err(SourceReadError::UnsupportedLanguage);
        }
        let Some(target) = self.resolve_target(path)? else {
            return Ok(None);
        };
        let Some(metadata) = existing_source(fs::metadata(&target))? else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Err(SourceReadError::NotRegularFile);
        }
        Ok(Some((target, metadata.len())))
    }

    fn open_source(
        &self,
        path: &NormalizedPath,
        limits: SourceLimits,
    ) -> Result<Option<(File, usize)>, SourceReadError> {
        let Some((target, _)) = self.admitted_target(path)? else {
            return Ok(None);
        };
        let Some(file) = existing_source(File::open(&target))? else {
            return Ok(None);
        };
        let Some(metadata) = existing_source(file.metadata())? else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Err(SourceReadError::NotRegularFile);
        }
        let max_source_bytes = u64::try_from(limits.max_source_bytes())
            .map_err(|_| SourceReadError::SourceTooLarge)?;
        if metadata.len() > max_source_bytes {
            return Err(SourceReadError::SourceTooLarge);
        }

        let capacity = usize::try_from(metadata.len())
            .unwrap_or(limits.max_source_bytes())
            .min(limits.max_source_bytes());
        Ok(Some((file, capacity)))
    }

    /// Locate a bounded set of sorted byte offsets in one streaming pass over
    /// the exact source used for extraction. Results are released only after
    /// verifying the recorded content hash.
    /// # Errors
    /// Returns admission, cancellation, changed-content or invalid-offset errors.
    pub fn verified_source_columns<Cancel: FnMut() -> bool>(
        &self,
        path: &NormalizedPath,
        digest: &codevetra_domain::ContentDigest,
        offsets: &[u64],
        options: SourceReadOptions<Cancel>,
    ) -> Result<Vec<u32>, SourceReadError> {
        if offsets.len() > 32 || !offsets.is_sorted() {
            return Err(SourceReadError::ResourceLimit);
        }
        let SourceReadOptions {
            limits,
            mut cancelled,
        } = options;
        let (mut file, _) = self
            .open_source(path, limits)?
            .ok_or(SourceReadError::FileUnavailable)?;
        let mut scan = ColumnScan {
            offsets,
            columns: Vec::with_capacity(offsets.len()),
            consumed: 0,
            line_start: 0,
        };
        let mut hash = blake3::Hasher::new();
        let mut bytes = [0_u8; 4096];
        loop {
            if cancelled() {
                return Err(SourceReadError::Cancelled);
            }
            let read = file
                .read(&mut bytes)
                .map_err(|_| SourceReadError::FileUnavailable)?;
            let end = scan
                .consumed
                .checked_add(read)
                .ok_or(SourceReadError::SourceTooLarge)?;
            if end > limits.max_source_bytes() {
                return Err(SourceReadError::SourceTooLarge);
            }
            hash.update(&bytes[..read]);
            let start = scan.locate(&bytes, end)?;
            if read == 0 {
                break;
            }
            scan.note_newline(&bytes[start..read], start);
            scan.consumed = end;
        }
        scan.finish(&hash, digest)
    }

    /// Whether the project configuration exempts this indexed path from clone biomarkers.
    #[must_use]
    pub fn duplicate_code_allowlisted(&self, path: &str) -> bool {
        self.discovery_policy.duplicate_code_allowlisted(path)
    }

    fn resolve_target(&self, path: &NormalizedPath) -> Result<Option<PathBuf>, SourceReadError> {
        let candidate = self.canonical.join(path.as_str());
        let Some(target) = existing_source(fs::canonicalize(candidate))? else {
            return Ok(None);
        };
        if !target.starts_with(self.canonical.as_path()) {
            return Err(SourceReadError::OutsideRoot);
        }
        Ok(Some(target))
    }

    pub(crate) fn canonical_path(&self) -> &Path {
        self.canonical.as_path()
    }

    pub(crate) const fn discovery_policy(&self) -> &DiscoveryPolicy {
        &self.discovery_policy
    }
}

/// Column state for one streaming pass over a source: sorted offsets are located
/// in order, and the start of the current line persists across fixed-size reads.
struct ColumnScan<'offsets> {
    offsets: &'offsets [u64],
    columns: Vec<u32>,
    /// Source bytes read before the current chunk.
    consumed: usize,
    line_start: usize,
}

impl ColumnScan<'_> {
    /// Record the column of every pending offset up to `end`, the source position
    /// after the current chunk. Returns the chunk index up to which newlines have
    /// been scanned: the last located offset, or 0 when none was located.
    fn locate(&mut self, chunk: &[u8], end: usize) -> Result<usize, SourceReadError> {
        let mut start = 0;
        while let Some(&offset) = self.offsets.get(self.columns.len()) {
            let offset = usize::try_from(offset).map_err(|_| SourceReadError::InvalidSnapshot)?;
            if offset > end {
                break;
            }
            let local = offset
                .checked_sub(self.consumed)
                .ok_or(SourceReadError::InvalidSnapshot)?;
            self.note_newline(&chunk[start..local], start);
            self.columns.push(
                u32::try_from(offset - self.line_start)
                    .map_err(|_| SourceReadError::InvalidSnapshot)?,
            );
            start = local;
        }
        Ok(start)
    }

    /// Move the line start past the last newline in `bytes`, which begin at
    /// chunk index `from`.
    fn note_newline(&mut self, bytes: &[u8], from: usize) {
        if let Some(newline) = bytes.iter().rposition(|&ch| ch == b'\n') {
            self.line_start = self.consumed + from + newline + 1;
        }
    }

    /// Release the columns only when every offset was located in the exact
    /// recorded content.
    fn finish(
        self,
        hash: &blake3::Hasher,
        digest: &codevetra_domain::ContentDigest,
    ) -> Result<Vec<u32>, SourceReadError> {
        if self.columns.len() != self.offsets.len()
            || &codevetra_domain::ContentDigest::from_bytes(*hash.finalize().as_bytes()) != digest
        {
            return Err(SourceReadError::InvalidSnapshot);
        }
        Ok(self.columns)
    }
}

impl fmt::Debug for SourceRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SourceRoot")
            .field("canonical", &"<redacted>")
            .finish()
    }
}

/// Credential-safe project-root or bounded source-read failure.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum SourceReadError {
    /// The configured root could not be canonicalized as a directory.
    #[error("native source root is unavailable")]
    RootUnavailable,
    /// A built-in or project exclusion policy could not be compiled.
    #[error("native source discovery policy is invalid")]
    InvalidPolicy,
    /// A file listed by discovery vanished before or during the read.
    #[error("listed source is missing")]
    Missing,
    /// The requested source could not be opened as a canonical path.
    #[error("native source file is unavailable")]
    FileUnavailable,
    /// A symlink or canonical path escaped the configured project root.
    #[error("native source path escapes the project root")]
    OutsideRoot,
    /// The canonical target was not a regular file.
    #[error("native source target is not a regular file")]
    NotRegularFile,
    /// Metadata or streamed bytes exceeded the configured bound.
    #[error("native source exceeds the configured size limit")]
    SourceTooLarge,
    /// Parent, sibling, or deadline cancellation interrupted the read.
    #[error("native source read was cancelled")]
    Cancelled,
    /// A bounded source buffer could not be reserved without aborting the process.
    #[error("native source buffer could not be reserved")]
    ResourceLimit,
    /// The path was a discovery candidate, but bounded content classification
    /// did not select a native-indexable language.
    #[error("native source language is unsupported")]
    UnsupportedLanguage,
    /// The bounded bytes failed path or UTF-8 snapshot validation.
    #[error("native source snapshot is invalid")]
    InvalidSnapshot,
}

impl SourceReadError {
    /// Credential-safe class for a failed bounded source read.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Missing => "file_missing",
            Self::RootUnavailable => "root_unavailable",
            Self::InvalidPolicy => "invalid_policy",
            Self::FileUnavailable => "file_unavailable",
            Self::OutsideRoot => "outside_root",
            Self::NotRegularFile => "not_regular_file",
            Self::SourceTooLarge => "source_too_large",
            Self::Cancelled => "cancelled",
            Self::ResourceLimit => "resource_limit",
            Self::UnsupportedLanguage => "unsupported_language",
            Self::InvalidSnapshot => "invalid_snapshot",
        }
    }

    /// For a previously admitted file, a replacement or partial write can
    /// cause these errors. Only a successful recheck establishes recovery.
    #[must_use]
    pub const fn may_be_edit(self) -> bool {
        matches!(
            self,
            Self::Missing
                | Self::NotRegularFile
                | Self::SourceTooLarge
                | Self::InvalidSnapshot
                | Self::UnsupportedLanguage
        )
    }
}

fn existing_source<T>(result: std::io::Result<T>) -> Result<Option<T>, SourceReadError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(SourceReadError::FileUnavailable),
    }
}

fn map_snapshot_error(error: SnapshotError) -> SourceReadError {
    match error {
        SnapshotError::SourceTooLarge => SourceReadError::SourceTooLarge,
        SnapshotError::UnsupportedLanguage => SourceReadError::UnsupportedLanguage,
        SnapshotError::InvalidPath | SnapshotError::InvalidUtf8 => SourceReadError::InvalidSnapshot,
        SnapshotError::ResourceLimit => SourceReadError::ResourceLimit,
    }
}

struct Utf8Accumulator {
    source: String,
    window: Vec<u8>,
    carry: Vec<u8>,
}

impl Utf8Accumulator {
    fn with_capacity(capacity: usize) -> Result<Self, SourceReadError> {
        let mut source = String::new();
        source
            .try_reserve(capacity)
            .map_err(|_| SourceReadError::ResourceLimit)?;
        let mut window = Vec::new();
        window
            .try_reserve(READ_CHUNK_BYTES.saturating_add(MAX_UTF8_CARRY_BYTES))
            .map_err(|_| SourceReadError::ResourceLimit)?;
        let mut carry = Vec::new();
        carry
            .try_reserve(MAX_UTF8_CARRY_BYTES)
            .map_err(|_| SourceReadError::ResourceLimit)?;
        Ok(Self {
            source,
            window,
            carry,
        })
    }

    fn push(&mut self, chunk: &[u8]) -> Result<(), SourceReadError> {
        self.window.clear();
        self.window.extend_from_slice(&self.carry);
        self.window.extend_from_slice(chunk);
        self.carry.clear();
        match std::str::from_utf8(&self.window) {
            Ok(valid) => {
                self.source
                    .try_reserve(valid.len())
                    .map_err(|_| SourceReadError::ResourceLimit)?;
                self.source.push_str(valid);
            }
            Err(error) if error.error_len().is_some() => {
                return Err(SourceReadError::InvalidSnapshot);
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                let valid = std::str::from_utf8(&self.window[..valid_up_to])
                    .map_err(|_| SourceReadError::InvalidSnapshot)?;
                self.source
                    .try_reserve(valid.len())
                    .map_err(|_| SourceReadError::ResourceLimit)?;
                self.source.push_str(valid);
                self.carry.extend_from_slice(&self.window[valid_up_to..]);
                if self.carry.len() > MAX_UTF8_CARRY_BYTES {
                    return Err(SourceReadError::InvalidSnapshot);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<String, SourceReadError> {
        if self.carry.is_empty() {
            Ok(self.source)
        } else {
            Err(SourceReadError::InvalidSnapshot)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SourceReadError, SourceRoot, existing_source};
    use codevetra_domain::NormalizedPath;
    use std::io::{Error, ErrorKind};

    #[test]
    fn the_size_of_a_listed_file_obeys_the_same_admission_as_its_content()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let project = directory.path().join("project");
        std::fs::create_dir_all(project.join("folder.rs"))?;
        std::fs::write(project.join("lib.rs"), "fn main() {}\n")?;
        std::fs::write(project.join("image.bin"), "binary")?;
        std::fs::write(directory.path().join("outside.rs"), "fn outside() {}\n")?;
        let root = SourceRoot::open(&project)?;
        let size = |path| {
            Ok::<_, Box<dyn std::error::Error>>(NormalizedPath::parse(path)?)
                .map(|path| root.listed_size(&path))
        };
        assert_eq!(size("lib.rs")?, Ok(Some(13)));
        assert_eq!(size("removed.rs")?, Ok(None));
        assert_eq!(size("folder.rs")?, Err(SourceReadError::NotRegularFile));
        assert_eq!(
            size("image.bin")?,
            Err(SourceReadError::UnsupportedLanguage)
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("../outside.rs", project.join("link.rs"))?;
            assert_eq!(size("link.rs")?, Err(SourceReadError::OutsideRoot));
        }
        Ok(())
    }

    #[test]
    fn missing_components_and_permission_failures_stay_distinct_for_listed_files() {
        for kind in [ErrorKind::NotFound, ErrorKind::NotADirectory] {
            assert_eq!(existing_source::<()>(Err(Error::from(kind))), Ok(None));
        }
        assert_eq!(
            existing_source::<()>(Err(Error::from(ErrorKind::PermissionDenied))),
            Err(SourceReadError::FileUnavailable)
        );
    }
}

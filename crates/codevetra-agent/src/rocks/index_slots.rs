//! The kernel owns each user's index slots. Lock files keep their identity across
//! restarts, including when a writer dies before it can run cleanup.
use codevetra_db::rocks::{RocksError, StorageRequest};
use codevetra_indexer::{NativeBuildProgress, NativeIndexPhase};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    path::Path,
    time::Duration,
};
use tokio::sync::watch;

const HOST_INDEX_SLOTS: &str = "CODEVETRA_HOST_INDEX_SLOTS";
const MAX_SLOTS: u8 = 4;
const POLL: Duration = Duration::from_millis(50);

/// Simultaneous native index jobs admitted for this user's host state root.
#[must_use]
pub fn host_index_slots() -> u8 {
    slot_count(
        codevetra_config::product_var(HOST_INDEX_SLOTS)
            .ok()
            .as_deref(),
    )
}

fn slot_count(value: Option<&str>) -> u8 {
    value
        .and_then(|text| text.parse().ok())
        .filter(|n| (1..=MAX_SLOTS).contains(n))
        .unwrap_or(1)
}

fn directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let created = fs::create_dir(path);
    match created {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt as _;
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

fn open_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_SHARE_READ_WRITE: u32 = 0x0000_0003;
        options
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ_WRITE);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(file)
}

struct Slots {
    turn: File,
    files: Vec<File>,
}

impl Slots {
    fn open(home: &Path, count: u8) -> io::Result<Self> {
        let state = home.join(".codevetra");
        directory(&state)?;
        let root = state.join("index-slots");
        directory(&root)?;
        Ok(Self {
            turn: open_lock(&root.join("turn.lock"))?,
            files: (0..count)
                .map(|index| open_lock(&root.join(format!("{index}.lock"))))
                .collect::<io::Result<_>>()?,
        })
    }

    async fn acquire(
        mut self,
        request: &StorageRequest,
        progress: &NativeBuildProgress,
        shutdown: Option<&watch::Receiver<bool>>,
    ) -> Result<File, RocksError> {
        // Keep the next waiter's place until a slot actually becomes free. A
        // publisher cannot immediately retake the slot ahead of that waiter.
        let mut waiting = false;
        let mut next = false;
        loop {
            request.check()?;
            if shutdown.is_some_and(|stop| *stop.borrow()) {
                return Err(RocksError::Cancelled);
            }
            next = next || try_acquire(&self.turn)?;
            if next && let Some(slot) = self.try_slot()? {
                return Ok(slot);
            }
            wait(request, progress, &mut waiting).await?;
        }
    }

    fn try_slot(&mut self) -> Result<Option<File>, RocksError> {
        for (index, file) in self.files.iter().enumerate() {
            if try_acquire(file)? {
                return Ok(Some(self.files.swap_remove(index)));
            }
        }
        Ok(None)
    }
}

fn unavailable() -> RocksError {
    RocksError::Operation {
        operation: "host_index_admission",
    }
}

fn try_acquire(file: &File) -> Result<bool, RocksError> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(_)) => Err(unavailable()),
    }
}

async fn wait(
    request: &StorageRequest,
    progress: &NativeBuildProgress,
    waiting: &mut bool,
) -> Result<(), RocksError> {
    if !*waiting {
        *waiting = true;
        progress.observe(NativeIndexPhase::Waiting).await;
    }
    tokio::select! {
        biased;
        error = request.stopped() => Err(error),
        () = tokio::time::sleep(POLL) => Ok(()),
    }
}

pub(super) async fn acquire(
    request: &StorageRequest,
    progress: &NativeBuildProgress,
    shutdown: Option<&watch::Receiver<bool>>,
) -> Result<File, RocksError> {
    request.check()?;
    let slots = tokio::task::spawn_blocking(|| {
        let home = std::env::home_dir()
            .filter(|home| home.is_absolute())
            .ok_or(io::ErrorKind::NotFound)?;
        Slots::open(&home, host_index_slots())
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    slots.acquire(request, progress, shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn host_slot_setting_is_bounded_and_defaults_to_one() {
        for value in [None, Some(""), Some("invalid"), Some("0"), Some("5")] {
            assert_eq!(slot_count(value), 1);
        }
        assert_eq!(slot_count(Some("4")), 4);
    }

    #[tokio::test]
    async fn a_cancelled_waiter_releases_its_turn_and_both_slots_can_reopen() -> TestResult {
        let home = tempfile::tempdir()?;
        let open = || Slots::open(home.path(), 2);
        let progress = NativeBuildProgress::default();
        let active = StorageRequest::new(Duration::from_secs(5))?;
        let first = open()?.acquire(&active, &progress, None).await?;
        let second = open()?.acquire(&active, &progress, None).await?;
        let cancel = StorageRequest::new(Duration::from_secs(5))?;
        let mut waiting = Box::pin(open()?.acquire(&cancel, &progress, None));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        let next = open()?;
        assert!(!try_acquire(&next.turn)?);
        cancel.cancel();
        assert!(matches!(waiting.await, Err(RocksError::Cancelled)));
        drop(second);
        let third = next.acquire(&active, &progress, None).await?;
        drop(first);
        drop(open()?.acquire(&active, &progress, None).await?);
        drop(third);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn host_slot_refuses_a_redirected_lock() -> TestResult {
        let home = tempfile::tempdir()?;
        let target = home.path().join("example");
        fs::write(&target, "untouched")?;
        std::os::unix::fs::symlink(&target, home.path().join(".codevetra"))?;
        assert!(Slots::open(home.path(), 1).is_err());
        assert_eq!(fs::read_to_string(target)?, "untouched");
        Ok(())
    }
}

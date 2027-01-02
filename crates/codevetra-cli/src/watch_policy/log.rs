use std::os::unix::fs::MetadataExt as _;
use std::{
    fs::{self, File},
    io::{self, ErrorKind, Write as _},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat, renameat};

const SEGMENT_BYTES: u64 = 1024 * 1024;
const PRIVATE_DIR: Mode = Mode::RWXU;
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
const CURRENT: &str = "watch.log";
const PREVIOUS: &str = "watch.log.1";

fn denied() -> io::Error {
    ErrorKind::PermissionDenied.into()
}

fn directory(parent: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    match mkdirat(parent, name, PRIVATE_DIR) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let dir = File::from(openat(parent, name, DIRECTORY, Mode::empty())?);
    let meta = dir.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(denied());
    }
    Ok(dir)
}

fn open_log(dir: &File, name: &str, flags: OFlags) -> io::Result<File> {
    let file = File::from(openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        PRIVATE_FILE,
    )?);
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(denied());
    }
    Ok(file)
}

pub(super) fn append(
    root: &Path,
    event: &'static str,
    code: Option<&'static str>,
    detail: Option<super::Detail>,
) -> io::Result<()> {
    let root = fs::canonicalize(root)?;
    let state = codevetra_config::project_state_directory(&root).map_err(|_| denied())?;
    let project = File::from(openat(CWD, &root, DIRECTORY, Mode::empty())?);
    let state = directory(&project, state.file_name().ok_or_else(denied)?)?;
    let dir = directory(&state, "logs".as_ref())?;
    // The directory remains the same inode across rotation and concurrent launches.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match dir.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return Err(denied()),
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut fields = serde_json::json!({"event":event, "code":code});
    match detail {
        Some(super::Detail::Warning(warning)) => fields = warning,
        None => {}
        Some(super::Detail::Sample(peaks)) => {
            fields["operationId"] = serde_json::json!(peaks.id);
            fields["stage"] = serde_json::json!(peaks.stage);
            fields["peakRssKiB"] = serde_json::json!(peaks.rss_kib);
            if !peaks.stages.is_empty() {
                fields["stagePeakRssKiB"] = serde_json::json!(peaks.stages);
            }
        }
    }
    fields["atUnixMillis"] = serde_json::json!(now);
    let entry = format!("{fields}\n");
    let bytes = u64::try_from(entry.len()).map_err(|_| denied())?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND;
    let mut file = open_log(&dir, CURRENT, flags)?;
    if file.metadata()?.len().saturating_add(bytes) > SEGMENT_BYTES {
        match open_log(&dir, PREVIOUS, OFlags::RDONLY) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // Refuse an oversized external replacement instead of retaining it as a segment.
        if file.metadata()?.len() > SEGMENT_BYTES {
            return Err(denied());
        }
        renameat(&dir, CURRENT, &dir, PREVIOUS)?;
        file = open_log(&dir, CURRENT, flags | OFlags::EXCL)?;
    }
    file.write_all(entry.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_managed_log_writers_preserve_entries_across_rotation()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        append(root, "ready", None, None)?;
        let dir = root.join(".codevetra/logs");
        fs::OpenOptions::new()
            .write(true)
            .open(dir.join(CURRENT))?
            .set_len(SEGMENT_BYTES)?;
        let mut writes = tokio::task::JoinSet::new();
        // Each policy has its own local mutex, as separate watcher launches do.
        for _ in 0..16 {
            let policy = super::super::WatchPolicy::new("5s".parse()?, Some(root.to_owned()));
            writes.spawn(async move {
                policy.record("owner_already_serving", None).await;
                assert_eq!(policy.log_unavailable_reason(), None);
            });
        }
        while let Some(done) = writes.join_next().await {
            done?;
        }
        assert_eq!(fs::metadata(dir.join(PREVIOUS))?.len(), SEGMENT_BYTES);
        let current = fs::read_to_string(dir.join(CURRENT))?;
        assert_eq!(current.lines().count(), 16);
        assert!(u64::try_from(current.len())? < SEGMENT_BYTES);
        Ok(())
    }

    #[test]
    fn watch_log_rotates_at_the_byte_limit_and_refuses_links()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let root = project.path();
        append(root, "ready", None, None)?;
        let dir = root.join(".codevetra/logs");
        let log = dir.join(CURRENT);
        fs::OpenOptions::new()
            .write(true)
            .open(&log)?
            .set_len(SEGMENT_BYTES)?;
        append(root, "index_failure", Some("parse_failed"), None)?;
        assert_eq!(fs::metadata(dir.join(PREVIOUS))?.len(), SEGMENT_BYTES);
        assert_eq!(fs::metadata(&log)?.mode() & 0o777, 0o600);
        assert!(fs::read_to_string(&log)?.contains("parse_failed"));
        fs::remove_file(&log)?;
        let foreign = root.join("preserve");
        fs::write(&foreign, b"untouched")?;
        std::os::unix::fs::symlink(&foreign, &log)?;
        assert!(append(root, "ready", None, None).is_err());
        assert_eq!(fs::read(&foreign)?, b"untouched");
        Ok(())
    }
}

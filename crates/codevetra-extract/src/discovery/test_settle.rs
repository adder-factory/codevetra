use super::{SourceStamp, internal_name};
use crate::RACY_WRITE_WINDOW;
use std::{error::Error, fs, path::Path, time::SystemTime};
#[path = "../../test_support/settled_stamps.rs"]
mod settled_stamps;

// A scan using this cutoff can only record listings whose actual mtime and
// ctime are already older than the production window before the next edit.
pub(super) fn settled_directories(root: &Path) -> Result<SystemTime, Box<dyn Error>> {
    let mut pending = vec![root.to_owned()];
    let mut stamps = Vec::new();
    while let Some(dir) = pending.pop() {
        stamps.push(
            SourceStamp::directory(&fs::symlink_metadata(&dir)?)
                .ok_or("missing directory stamp")?,
        );
        let project_root = dir == root;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() && (!project_root || !internal_name(&entry.file_name()))
            {
                pending.push(entry.path());
            }
        }
    }
    Ok(settled_stamps::settled_cutoff(
        RACY_WRITE_WINDOW,
        |cutoff| stamps.iter().all(|s| s.settled(cutoff)),
    )?)
}

//! Every command refuses a state that a newer CodeVetra wrote and leaves it unchanged.

use super::{TestResult, cli, json, project};
use codevetra_domain::GenerationDigestVersion;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::{Path, PathBuf},
};

const LOG_BLOCK_BYTES: usize = 32 * 1_024;
const LOG_HEADER_BYTES: usize = 7;

/// `RocksDB` masks each write-ahead log checksum: CRC-32C over the record type and payload.
fn log_checksum(kind: u8, payload: &[u8]) -> [u8; 4] {
    let crc = !std::iter::once(&kind)
        .chain(payload)
        .fold(u32::MAX, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0x82f6_3b78 * (crc & 1))
            })
        });
    crc.rotate_right(15).wrapping_add(0xa282_ead8).to_le_bytes()
}

/// Replace `known` in one log block and repair the checksum of each changed record.
fn rewrite_block(mut block: &mut [u8], known: &[u8], newer: &[u8]) -> usize {
    let mut changed = 0;
    while let Some((header, rest)) = block.split_at_mut_checked(LOG_HEADER_BYTES) {
        let length = usize::from(u16::from_le_bytes([header[4], header[5]]));
        let Some((payload, rest)) = rest.split_at_mut_checked(length) else {
            break;
        };
        while let Some(start) = payload
            .windows(known.len())
            .position(|window| window == known)
        {
            payload[start..start + newer.len()].copy_from_slice(newer);
            changed += 1;
            let checksum = log_checksum(header[6], payload);
            header[..4].copy_from_slice(&checksum);
        }
        block = rest;
    }
    changed
}

/// Give the published generation the contract after this executable's own. After one index
/// run the revision exists only in the write-ahead log, where it is stored as plain JSON.
fn store_newer_contract(root: &Path) -> Result<String, Box<dyn Error>> {
    let current = GenerationDigestVersion::CURRENT.database_value();
    let [known, newer] =
        [current, current + 1].map(|contract| format!("\"digest_version\":\"V{contract}\""));
    assert_eq!(known.len(), newer.len());
    let mut changed = 0;
    for entry in fs::read_dir(root.join(".codevetra/data"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "log") {
            let mut log = fs::read(&path)?;
            for block in log.chunks_mut(LOG_BLOCK_BYTES) {
                changed += rewrite_block(block, known.as_bytes(), newer.as_bytes());
            }
            fs::write(path, log)?;
        }
    }
    assert!(changed > 0, "no stored revision names the current contract");
    Ok(format!("V{}", current + 1))
}

fn state_files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.join(".codevetra")];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                found.insert(path.clone(), fs::read(path)?);
            }
        }
    }
    Ok(found)
}

#[test]
fn every_command_refuses_a_newer_state_and_leaves_it_unchanged() -> TestResult {
    let project = project()?;
    let root = project.path();
    json(root, &["index", "--format", "json"])?;
    let contract = store_newer_contract(root)?;
    // A source change would make an index run publish over the newer generation.
    fs::write(root.join("src/provider.rs"), "pub fn replacement() {}\n")?;
    let before = state_files(root)?;
    let commands: [&[&str]; 9] = [
        &["index"],
        &["index", "--force"],
        &["admin", "init", "--index"],
        &["status", "--json"],
        &["doctor", "--json"],
        &["context", "target"],
        &["db", "usage"],
        &["db", "migrate", "--to", "rocksdb"],
        &[
            "db",
            "prune",
            "--maximum-deletions",
            "4",
            "--confirm",
            "prune-old-generations",
        ],
    ];
    for command in commands {
        let output = cli(root, command)?;
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(!output.status.success(), "{command:?}: {text}");
        assert!(
            text.contains(&format!(
                "written by a newer CodeVetra (contract {contract})"
            )) && text.contains("move this state aside and reindex"),
            "{command:?}: {text}"
        );
        assert!(!text.contains("violates"), "{command:?}: {text}");
        let after = state_files(root)?;
        let changed = before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .collect::<BTreeSet<_>>();
        assert!(changed.is_empty(), "{command:?} changed {changed:?}");
    }

    // The documented way back: move the state aside, then rebuild from source.
    fs::rename(root.join(".codevetra"), root.join("newer-state"))?;
    let rebuilt = json(root, &["index", "--format", "json"])?;
    assert_eq!(rebuilt["published"], true);
    Ok(())
}

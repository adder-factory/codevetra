//! One bounded change window committed with the graph pointer. Superseded
//! graphs may be pruned long before the next detector refresh.
use super::{
    ProjectStore, ReadBudget, Result, RocksError, StateNamespace, StateTransaction, StoredRevision,
    WriteBatch, state,
};
use codevetra_domain::NormalizedPath;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const KEY: &[u8] = b"source_publications";
const MAX_PATHS: usize = 64;
const MAX_PATH_BYTES: usize = 8192;
const MAX_RECORD_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(in crate::rocks) struct FileEdits {
    paths: Vec<NormalizedPath>,
    bytes: usize,
    truncated: bool,
}

impl FileEdits {
    pub(in crate::rocks) const fn full(&self) -> bool {
        self.truncated
    }

    pub(in crate::rocks) fn push(&mut self, path: NormalizedPath) {
        self.bytes = self.bytes.saturating_add(path.as_str().len());
        if self.paths.len() >= MAX_PATHS || self.bytes > MAX_PATH_BYTES {
            self.truncated = true;
        } else {
            self.paths.push(path);
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Publications {
    sequence: u64,
    // Last current sequence before this counter started. A lost record
    // must never make a reused count look like an earlier run's baseline.
    #[serde(default)]
    pub(crate) origin: u64,
    pub(crate) count: u64,
    dropped_through: u64,
    paths: BTreeMap<NormalizedPath, u64>,
}

fn corrupt() -> RocksError {
    RocksError::Corrupt {
        field: "source_publications",
    }
}

impl Publications {
    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(corrupt());
        }
        let value: Self = serde_json::from_slice(bytes).map_err(|_| corrupt())?;
        if value.paths.len() > MAX_PATHS
            || value.path_bytes() > MAX_PATH_BYTES
            || value.dropped_through > value.count
            || value.count > value.sequence
            || value.origin > value.sequence - value.count
            || value
                .paths
                .values()
                .any(|number| *number == 0 || *number > value.count)
        {
            return Err(corrupt());
        }
        Ok(value)
    }

    fn path_bytes(&self) -> usize {
        self.paths.keys().map(|path| path.as_str().len()).sum()
    }

    fn load(bytes: Option<&[u8]>, base: Option<u64>) -> Self {
        let sequence = base.unwrap_or_default();
        // Only the advisory window may be discarded. The caller still
        // propagates storage, budget and current-pointer failures.
        let Some(mut history) = bytes
            .and_then(|value| Self::decode(value).ok())
            .filter(|history| history.sequence <= sequence)
        else {
            return Self {
                sequence,
                origin: sequence,
                ..Self::default()
            };
        };
        if history.sequence != sequence {
            history.paths.clear();
            history.dropped_through = history.count;
        }
        history
    }

    fn advance(&mut self, sequence: u64, edits: FileEdits) -> Result<()> {
        self.sequence = sequence;
        self.count = self.count.checked_add(1).ok_or_else(corrupt)?;
        if edits.truncated {
            self.dropped_through = self.count;
        }
        for path in edits.paths {
            self.paths.insert(path, self.count);
        }
        let mut bytes = self.path_bytes();
        while self.paths.len() > MAX_PATHS || bytes > MAX_PATH_BYTES {
            let (path, number) = self
                .paths
                .iter()
                .min_by_key(|(_, n)| **n)
                .map(|(path, number)| (path.clone(), *number))
                .ok_or_else(corrupt)?;
            bytes = bytes.saturating_sub(path.as_str().len());
            self.paths.remove(&path);
            self.dropped_through = self.dropped_through.max(number);
        }
        Ok(())
    }

    pub(super) fn publish(
        store: &ProjectStore,
        batch: &mut WriteBatch,
        revision: &StoredRevision,
        edits: FileEdits,
    ) -> Result<()> {
        let key = state::key_bytes(StateNamespace::Metadata, KEY)?;
        let mut history = Self::load(store.get_meta(&key)?.as_deref(), revision.base_sequence);
        let gap = revision
            .base_sequence
            .is_some_and(|base| history.sequence != base);
        history.advance(revision.sequence, edits)?;
        if gap {
            history.dropped_through = history.count;
        }
        let bytes = serde_json::to_vec(&history).map_err(|_| corrupt())?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(corrupt());
        }
        batch.put_cf(&store.meta()?, key, bytes);
        Ok(())
    }

    pub(crate) fn since(&self, baseline: Option<u64>) -> (Vec<NormalizedPath>, bool) {
        let start = baseline.unwrap_or_default();
        let paths = self
            .paths
            .iter()
            .filter(|(_, last)| **last > start)
            .map(|(path, _)| path.clone())
            .collect();
        (
            paths,
            baseline.is_none() || start < self.dropped_through || start >= self.count,
        )
    }
}

impl StateTransaction<'_> {
    pub(crate) fn publications(&self, budget: &mut ReadBudget) -> Result<Publications> {
        let current = self.current_sequence()?;
        let bytes = self.get(StateNamespace::Metadata, KEY, budget)?;
        Ok(Publications::load(bytes.as_deref(), current))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_file_history_prunes_old_paths_without_counting_failed_reservations() -> Result<()> {
        let mut history = Publications::default();
        let mut edits = FileEdits::default();
        for n in 0..=MAX_PATHS {
            edits.push(NormalizedPath::parse(&format!("src/file{n}.rs")).map_err(|_| corrupt())?);
        }
        history.advance(3, edits)?;
        let (paths, truncated) = history.since(Some(0));
        assert_eq!(paths.len(), MAX_PATHS);
        assert!(truncated);
        let mut next = FileEdits::default();
        let path = NormalizedPath::parse("engine.rs").map_err(|_| corrupt())?;
        next.push(path.clone());
        history.advance(7, next)?;
        assert_eq!(history.count, 2);
        assert_eq!(history.since(Some(1)), (vec![path], false));
        assert!(history.since(Some(0)).1);
        assert!(history.since(None).1);
        Ok(())
    }
}

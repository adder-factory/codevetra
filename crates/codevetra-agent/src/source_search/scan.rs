use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Read as _,
    path::Path,
    thread,
};

use codevetra_db::FileInput;
use codevetra_domain::NormalizedPath;

use super::{
    MAXIMUM_FILE_BYTES, SCAN_CONCURRENCY, ScanContext, SourceSearchError, SourceSearchHit,
    SourceSearchReport, clipped_snippet,
};

#[derive(Default)]
pub(super) struct SourceScan {
    // The nth hit in each path precedes the (n + 1)th in every path. Retaining
    // the best K at each merge gives the same order across pages and workers.
    hits: BTreeMap<(usize, NormalizedPath), SourceSearchHit>,
    matched: u64,
    scanned: u64,
    large: u64,
    too_short: u64,
    unreadable: u64,
    bytes_considered: u64,
    pub(super) byte_budget_truncated: bool,
}

impl SourceScan {
    pub(super) fn scan_page(
        &mut self,
        context: &ScanContext,
        mut files: &[FileInput],
        total_budget: u64,
    ) -> Result<(), SourceSearchError> {
        if !context.root.is_dir() {
            return Err(SourceSearchError::ProjectUnavailable);
        }
        while !files.is_empty() && !self.byte_budget_truncated {
            context.check()?;
            let remaining = total_budget - self.bytes_considered;
            // Each of these files may have grown to the per-file maximum. Once
            // less than one full file fits, admit actual live lengths serially.
            let count = usize::try_from(remaining / MAXIMUM_FILE_BYTES)
                .unwrap_or(usize::MAX)
                .clamp(1, files.len());
            let (batch, rest) = files.split_at(count);
            let maximum = remaining.min(MAXIMUM_FILE_BYTES);
            if batch.len() == 1 {
                self.scan_file(context, &batch[0], maximum)?;
            } else {
                self.scan_batch(context, batch, maximum)?;
            }
            files = rest;
        }
        Ok(())
    }

    /// Scans `batch` on scoped workers and merges their parts in worker order.
    fn scan_batch(
        &mut self,
        context: &ScanContext,
        batch: &[FileInput],
        maximum: u64,
    ) -> Result<(), SourceSearchError> {
        thread::scope(|scope| {
            let mut workers = Vec::new();
            for chunk in batch.chunks(batch.len().div_ceil(SCAN_CONCURRENCY)) {
                workers.push(
                    thread::Builder::new()
                        .spawn_scoped(scope, move || Self::scan_chunk(context, chunk, maximum))
                        .map_err(|_| SourceSearchError::WorkerFailed)?,
                );
            }
            for worker in workers {
                let part = worker
                    .join()
                    .map_err(|_| SourceSearchError::WorkerFailed)??;
                self.merge(part, context.limit);
            }
            Ok(())
        })
    }

    /// One worker's share of a batch, scanned into its own part.
    fn scan_chunk(
        context: &ScanContext,
        chunk: &[FileInput],
        maximum: u64,
    ) -> Result<Self, SourceSearchError> {
        let mut part = Self::default();
        for file in chunk {
            context.check()?;
            part.scan_file(context, file, maximum)?;
        }
        Ok(part)
    }

    fn scan_file(
        &mut self,
        context: &ScanContext,
        file: &FileInput,
        maximum: u64,
    ) -> Result<(), SourceSearchError> {
        if file.byte_size > MAXIMUM_FILE_BYTES {
            self.large += 1;
            return Ok(());
        }
        let path = NormalizedPath::parse(&file.normalized_path)
            .map_err(|_| SourceSearchError::StorageUnavailable)?;
        let Some(canonical) = context
            .root
            .join(path.as_str())
            .canonicalize()
            .ok()
            .filter(|canonical| canonical.starts_with(&context.root))
        else {
            self.unreadable += 1;
            return Ok(());
        };
        let Ok(metadata) = canonical.metadata() else {
            self.unreadable += 1;
            return Ok(());
        };
        let bytes = metadata.len();
        if !metadata.is_file() {
            self.unreadable += 1;
        } else if bytes > MAXIMUM_FILE_BYTES {
            self.large += 1;
        } else if bytes < context.minimum_bytes {
            // Extracted BM25 terms omit source text. Regex minimum length is
            // a necessary condition, including for Unicode case folding.
            self.too_short += 1;
        } else if bytes > maximum {
            self.byte_budget_truncated = true;
        } else {
            let Some(handle) = open_regular_file(&canonical, bytes) else {
                self.unreadable += 1;
                return Ok(());
            };
            self.bytes_considered += bytes;
            if let Some(source) = read_live_text(handle, bytes) {
                self.match_lines(context, &path, file, &source)?;
                self.scanned += 1;
            } else {
                self.unreadable += 1;
            }
        }
        Ok(())
    }

    fn match_lines(
        &mut self,
        context: &ScanContext,
        path: &NormalizedPath,
        file: &FileInput,
        source: &str,
    ) -> Result<(), SourceSearchError> {
        let mut depth = 0;
        for (index, line) in source.lines().enumerate() {
            if index % 256 == 0 {
                context.check()?;
            }
            if context.regex.is_match(line) {
                self.matched += 1;
                if self.admits(depth, path, context.limit) {
                    let (snippet, snippet_truncated) = clipped_snippet(line);
                    let hit = SourceSearchHit {
                        file_id: file.file_id.clone(),
                        path: path.clone(),
                        language: file.language.clone(),
                        line: u32::try_from(index + 1)
                            .map_err(|_| SourceSearchError::WorkerFailed)?,
                        snippet,
                        snippet_truncated,
                        enclosing_symbol: None,
                    };
                    self.insert((depth, path.clone()), hit, context.limit);
                }
                depth += 1;
            }
        }
        Ok(())
    }

    fn admits(&self, depth: usize, path: &NormalizedPath, limit: usize) -> bool {
        self.hits.len() < limit
            || self
                .hits
                .last_key_value()
                .is_some_and(|((last, last_path), _)| (depth, path) < (*last, last_path))
    }

    fn insert(&mut self, key: (usize, NormalizedPath), hit: SourceSearchHit, limit: usize) {
        if self.hits.len() == limit {
            self.hits.pop_last();
        }
        self.hits.insert(key, hit);
    }

    fn merge(&mut self, other: Self, limit: usize) {
        self.bytes_considered += other.bytes_considered;
        self.matched += other.matched;
        self.scanned += other.scanned;
        self.large += other.large;
        self.too_short += other.too_short;
        self.unreadable += other.unreadable;
        for (key, hit) in other.hits {
            if !self.admits(key.0, &key.1, limit) {
                break;
            }
            self.insert(key, hit, limit);
        }
    }

    pub(super) fn into_report(self, indexed_files: u64) -> SourceSearchReport {
        let result_truncated = self.matched > u64::try_from(self.hits.len()).unwrap_or(u64::MAX);
        let mut warnings = Vec::new();
        if self.byte_budget_truncated {
            warnings.push("The 256 MiB source byte budget stopped the scan. Narrow the search with pathFilter (--path-filter).");
        }
        if result_truncated {
            warnings.push("The source result limit omitted matching lines. Narrow the search with pathFilter (--path-filter) or a more specific query.");
        }
        if self.large != 0 {
            warnings.push("The 1,000,000-byte per-file limit excluded oversized files. Inspect those files directly or use pathFilter (--path-filter) to search smaller files.");
        }
        if self.unreadable != 0 {
            warnings.push("Some indexed files could not be read safely as UTF-8. Check file access and retry with pathFilter (--path-filter).");
        }
        SourceSearchReport {
            hits: self.hits.into_values().collect(),
            total_matches_in_scanned_files: self.matched,
            indexed_files,
            files_scanned: self.scanned,
            files_skipped_large: self.large,
            files_pruned_by_size: self.too_short,
            files_unreadable_or_unsafe: self.unreadable,
            bytes_considered: self.bytes_considered,
            file_inventory_truncated: false,
            byte_budget_truncated: self.byte_budget_truncated,
            result_truncated,
            warnings,
            regex_engine: "rust_regex_linear_time",
            attribution: "smallest_current_generation_enclosing_symbol",
        }
    }
}

fn open_regular_file(canonical: &Path, bytes: u64) -> Option<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.read(true).open(canonical).ok()?;
    let metadata = file.metadata().ok()?;
    (metadata.is_file() && metadata.len() == bytes).then_some(file)
}

fn read_live_text(mut handle: File, bytes: u64) -> Option<String> {
    let mut source = String::new();
    let read = handle
        .by_ref()
        .take(bytes)
        .read_to_string(&mut source)
        .ok()?;
    (u64::try_from(read).ok()? == bytes && handle.metadata().ok()?.len() == bytes).then_some(source)
}

//! Status shares its declaration pass between file inventory, summary coverage and roles.
use super::{
    AggregateKey, FILE_ENTRY_BYTES, FILE_QUERY_TIMEOUT, FILE_WORKSPACE_BYTES, FileAggregates,
    FileLanguageAggregate, FileSurfaceResult, FileSurfaceRow, GraphSnapshot, NativeDatabase,
    ReadBudget, RocksError, StorageError, charge_file, visit_declarations, visit_files,
};
use codevetra_domain::{FileId, GenerationId, ProjectId};
use std::collections::HashMap;

type Inventory = (FileSurfaceResult, Vec<FileLanguageAggregate>);

impl NativeDatabase {
    /// Read status inventory totals, one path-ordered file and all language totals.
    /// # Errors
    /// Rejects a changed generation, missing owners or exhausted native bounds.
    pub async fn current_status_inventory(
        &self,
        project: &ProjectId,
        generation: &GenerationId,
    ) -> Result<Inventory, StorageError> {
        self.require_project(project)?;
        self.graph(generation, FILE_QUERY_TIMEOUT, |graph, budget| {
            let files = StatusFiles::read(graph, budget)?;
            let mut counts = FileSymbolCounts::default();
            visit_declarations(graph, budget, |symbol, _| {
                counts.observe(symbol.file_id, &symbol.symbol_kind)
            })?;
            files.finish(counts, budget)
        })
        .await
    }
}

/// The status join can retain a declaration count per owning file alongside
/// the 32 MiB file workspace. At 256 modeled bytes per count entry,
/// 131,072 entries add another 32 MiB, or 64 MiB across these two workspaces.
const MAXIMUM_COUNT_FILES: usize = FILE_WORKSPACE_BYTES / FILE_ENTRY_BYTES;

/// Non-file declarations per owning file during the readiness scan.
#[derive(Default)]
pub(crate) struct FileSymbolCounts(HashMap<FileId, u64>);

impl FileSymbolCounts {
    pub(crate) fn observe(&mut self, file: FileId, kind: &str) -> Result<(), RocksError> {
        if kind != "file" {
            let full = self.0.len() >= MAXIMUM_COUNT_FILES;
            let entry = self.0.entry(file);
            if full && matches!(entry, std::collections::hash_map::Entry::Vacant(_)) {
                return Err(RocksError::Limit {
                    resource: "file_workspace_bytes",
                });
            }
            let count = entry.or_default();
            *count = count.checked_add(1).ok_or(RocksError::Format)?;
        }
        Ok(())
    }
}

/// File-only projections prepared independently of the declaration and artifact pass.
/// The file workspace charge includes each retained ID and language.
pub(crate) struct StatusFiles {
    owners: HashMap<FileId, String>,
    first: Option<(FileId, FileSurfaceRow)>,
    total_bytes: u64,
    aggregates: FileAggregates,
}

impl StatusFiles {
    pub(crate) fn read(
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
    ) -> Result<Self, RocksError> {
        let mut files = Self {
            owners: HashMap::new(),
            first: None,
            total_bytes: 0,
            aggregates: FileAggregates::default(),
        };
        let mut workspace = 0;
        visit_files(graph, budget, |file, _| {
            charge_file(&mut workspace, &file)?;
            files.total_bytes = files
                .total_bytes
                .checked_add(file.byte_size)
                .ok_or(RocksError::Format)?;
            files
                .aggregates
                .add(AggregateKey::Language(&file.language), &file, 0)?;
            if files
                .first
                .as_ref()
                .is_none_or(|(_, first)| file.normalized_path < first.path)
            {
                files.first = Some((
                    file.file_id.clone(),
                    FileSurfaceRow {
                        path: file.normalized_path,
                        language: file.language.clone(),
                        byte_size: file.byte_size,
                        parse_status: file.parse_status.as_str().to_owned(),
                        symbol_count: 0,
                    },
                ));
            }
            if files.owners.insert(file.file_id, file.language).is_some() {
                return Err(RocksError::Format);
            }
            Ok(())
        })?;
        Ok(files)
    }

    pub(crate) fn finish(
        mut self,
        counts: FileSymbolCounts,
        budget: &ReadBudget,
    ) -> Result<Inventory, RocksError> {
        let mut total_symbols = 0_u64;
        for (id, symbols) in counts.0 {
            budget.checkpoint()?;
            let language = self.owners.get(&id).ok_or(RocksError::Format)?;
            let (_, count, _) = self
                .aggregates
                .languages
                .get_mut(language)
                .ok_or(RocksError::Format)?;
            *count = count.checked_add(symbols).ok_or(RocksError::Format)?;
            total_symbols = total_symbols
                .checked_add(symbols)
                .ok_or(RocksError::Format)?;
            if let Some((_, first)) = self.first.as_mut().filter(|(file, _)| *file == id) {
                first.symbol_count = symbols;
            }
        }
        let total_files = u64::try_from(self.owners.len()).map_err(|_| RocksError::Format)?;
        let inventory = FileSurfaceResult {
            files: self.first.into_iter().map(|(_, row)| row).collect(),
            total_files,
            total_symbols,
            total_bytes: self.total_bytes,
            truncated: total_files > 1,
        };
        let mut languages = self
            .aggregates
            .languages
            .into_iter()
            .map(
                |(language, (files, symbols, bytes))| FileLanguageAggregate {
                    language,
                    files,
                    symbols,
                    bytes,
                },
            )
            .collect::<Vec<_>>();
        languages.sort_by(|a, b| b.files.cmp(&a.files).then(a.language.cmp(&b.language)));
        Ok((inventory, languages))
    }
}

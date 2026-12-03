//! Paged source metadata for scanning a complete generation under one read allowance.

use super::FILE_QUERY_TIMEOUT;
use crate::{
    CurrentGenerationLookup, FileInput, NativeDatabase, StorageError,
    native_database::{budget, storage_error},
    retrieval::native::{RankedRows, visit_declarations},
    rocks::{ReadRemainder, RecordKey},
};
use codevetra_domain::{FileId, GenerationId, ProjectId, SymbolId, SymbolKind};
use std::collections::BTreeMap;

/// A single-use continuation bound to one project's immutable file inventory.
pub struct SourceFileCursor {
    project: ProjectId,
    generation: GenerationId,
    after: RecordKey,
    remaining: ReadRemainder,
}

/// One bounded page in canonical file-key order.
pub struct SourceFilePage {
    /// Indexed source metadata, with no symbol or search-document reads.
    pub files: Vec<FileInput>,
    /// More physical records may remain even when this page has no visible files.
    pub next: Option<SourceFileCursor>,
}

/// Compact member of the same start-line/identity prefix as a single source-range lookup.
pub struct SourceLineCandidate {
    /// Stable symbol identity for bounded hydration.
    pub symbol_id: SymbolId,
    /// Known declaration kind. Custom stored kinds remain eligible for fallback attribution.
    pub kind: Option<SymbolKind>,
    start_line: u32,
}

impl NativeDatabase {
    /// Resolve the first twenty overlapping declarations for each of up to 500 lines
    /// in one generation scan. The outer result retains the order of the input sites.
    ///
    /// # Errors
    /// Rejects invalid inputs, a changed publication or exhausted native reads.
    pub async fn current_source_line_candidates(
        &self,
        lookup: CurrentGenerationLookup<'_>,
        sites: &[(FileId, u32)],
    ) -> Result<Vec<Vec<SourceLineCandidate>>, StorageError> {
        self.require_project(lookup.project_id())?;
        if sites.len() > 500 || sites.iter().any(|(_, line)| *line == 0) {
            return Err(StorageError::InvalidInput {
                field: "source_line_sites",
            });
        }
        let mut by_file: BTreeMap<FileId, Vec<(u32, usize)>> = BTreeMap::new();
        for (index, (id, line)) in sites.iter().enumerate() {
            by_file.entry(id.clone()).or_default().push((*line, index));
        }
        for lines in by_file.values_mut() {
            lines.sort_unstable();
        }
        let mut candidates: Vec<_> = (0..sites.len())
            .map(|_| {
                RankedRows::new(20, |a: &SourceLineCandidate, b| {
                    a.start_line
                        .cmp(&b.start_line)
                        .then_with(|| a.symbol_id.cmp(&b.symbol_id))
                })
            })
            .collect();
        self.graph(
            lookup.expected_generation_id(),
            FILE_QUERY_TIMEOUT,
            move |graph, budget| {
                visit_declarations(graph, budget, |symbol, _| {
                    if let Some(lines) = by_file.get(&symbol.file_id) {
                        let start = lines.partition_point(|(line, _)| *line < symbol.start_line);
                        for &(_, index) in lines[start..]
                            .iter()
                            .take_while(|(line, _)| *line <= symbol.end_line)
                        {
                            candidates[index].insert(SourceLineCandidate {
                                symbol_id: symbol.symbol_id.clone(),
                                start_line: symbol.start_line,
                                kind: SymbolKind::from_stable_str(&symbol.symbol_kind),
                            });
                        }
                    }
                    Ok(())
                })?;
                Ok(candidates.into_iter().map(RankedRows::into_vec).collect())
            },
        )
        .await
    }

    /// Read the next file page under the original generation, row, byte and time bounds.
    ///
    /// # Errors
    /// Rejects a mismatched continuation, changed publication or exhausted native read.
    pub async fn current_source_file_page(
        &self,
        lookup: CurrentGenerationLookup<'_>,
        cursor: Option<SourceFileCursor>,
    ) -> Result<SourceFilePage, StorageError> {
        self.require_project(lookup.project_id())?;
        let project = lookup.project_id().clone();
        let generation = lookup.expected_generation_id().clone();
        let control = Self::request_control(FILE_QUERY_TIMEOUT)?;
        let mut allowance = budget(FILE_QUERY_TIMEOUT)?;
        let after = if let Some(cursor) = cursor {
            if cursor.project != project || cursor.generation != generation {
                return Err(StorageError::InvalidInput {
                    field: "source_file_cursor",
                });
            }
            cursor
                .remaining
                .apply_to(&mut allowance)
                .map_err(storage_error)?;
            Some(cursor.after)
        } else {
            None
        };
        self.store
            .with_request(&control)
            .read(
                Some(generation.clone()),
                allowance,
                move |revision, budget| {
                    let graph = revision.graph(budget)?;
                    let (files, next) = graph.files(after.as_ref(), 256, budget)?;
                    Ok(SourceFilePage {
                        files,
                        next: next.map(|after| SourceFileCursor {
                            project,
                            generation,
                            after,
                            remaining: budget.take_remaining(),
                        }),
                    })
                },
            )
            .await
            .map_err(storage_error)
    }
}

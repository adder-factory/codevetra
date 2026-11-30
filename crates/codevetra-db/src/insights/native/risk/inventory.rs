//! Generation-scoped structural file inventory shared by every hotspot lens.
//!
//! Structural pressure does not depend on Git history, so one immutable
//! generation computes it once. Each read stage is separately admitted with
//! its own row allowance, keeps the original generation fence, and shares one
//! request deadline. Requests join the current durable churn rows afresh.

use super::super::{corrupt, workspace};
use crate::{
    NativeDatabase, StorageError,
    native_database::storage_error,
    rocks::{
        EdgeSite, GraphSnapshot, ReadBudget, RecordKey, RocksError, StateAccess, StorageRequest,
        SymbolKey, packed_uuid,
    },
};
use codevetra_domain::{EdgeKind, GenerationId};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

/// Modeled bytes of every retained or transient inventory structure.
const WORKSPACE_BYTES: usize = 48 * 1_048_576;
/// One retained file row with vector growth, plus its transient identity-index entry.
const FILE_ROW_BYTES: usize = 2 * std::mem::size_of::<FileRisk>() + 48;
/// One transient symbol-to-file index entry.
const SYMBOL_ENTRY_BYTES: usize = 48;
/// One distinct dependent-file pair.
const DEPENDENT_PAIR_BYTES: usize = 24;
/// Each page opens a fresh native iterator that reloads the index blocks of
/// the files it touches, so whole-table inventory scans use large pages. A
/// page still stops at the engine's four MiB byte target.
const INVENTORY_PAGE_ROWS: u16 = 4096;
/// Logical rows one admitted stage may aggregate. Physical reads, including
/// superseded versions a scan steps over, stay well inside one allowance.
const STAGE_ROWS: usize = 400_000;

/// Structural facts for every current file of one generation.
pub(crate) struct StructuralInventory {
    pub(super) generation: GenerationId,
    pub(super) files: Vec<FileRisk>,
}

/// History-independent structural pressure of one current file.
pub(super) struct FileRisk {
    pub(super) path: String,
    pub(super) language: String,
    pub(super) symbols: u64,
    pub(super) routes: u64,
    pub(super) centrality: u32,
    pub(super) incoming: u64,
    pub(super) outgoing: u64,
    pub(super) unresolved: u64,
    pub(super) dependents: u64,
}

/// At most one retained inventory per owner, and one computation at a time.
///
/// An inventory is reused only for its exact generation; a different current
/// generation releases it. No timer or filesystem event can make it current.
#[derive(Default)]
pub(crate) struct StructuralInventoryCache {
    latest: Mutex<Option<Arc<StructuralInventory>>>,
    computation: tokio::sync::Mutex<()>,
}

impl StructuralInventoryCache {
    fn current(&self, generation: &GenerationId) -> Option<Arc<StructuralInventory>> {
        let mut latest = self.latest.lock().ok()?;
        if latest
            .as_ref()
            .is_some_and(|inventory| &inventory.generation != generation)
        {
            *latest = None;
        }
        latest.clone()
    }

    fn store(&self, inventory: &Arc<StructuralInventory>) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = Some(Arc::clone(inventory));
        }
    }
}

/// Bounded model of retained and transient inventory memory.
#[derive(Default)]
struct Workspace(usize);

impl Workspace {
    fn charge(&mut self, bytes: usize) -> Result<(), RocksError> {
        self.0 = self.0.saturating_add(bytes);
        if self.0 > WORKSPACE_BYTES {
            return Err(workspace());
        }
        Ok(())
    }
}

/// File identities share the 16-byte UUID encoding of graph keys.
type FileKey = SymbolKey;

/// Table currently being aggregated by a resumable inventory build.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Files,
    Symbols,
    Edges,
    References,
    Complete,
}

/// Partial inventory carried between separately admitted read stages.
struct Build {
    phase: Phase,
    cursor: Option<RecordKey>,
    workspace: Workspace,
    files: Vec<FileRisk>,
    file_index: HashMap<FileKey, u32>,
    symbol_files: HashMap<SymbolKey, u32>,
    dependents: HashSet<(u32, u32)>,
}

impl NativeDatabase {
    /// Return the current generation's inventory, computing it at most once.
    ///
    /// `Ok(None)` means the project has no published generation.
    /// # Errors
    /// Rejects cancellation, a generation change between stages, corrupt
    /// topology, or an exhausted row, byte, workspace, or deadline bound.
    pub(super) async fn structural_inventory(
        &self,
        request: &StorageRequest,
    ) -> Result<Option<Arc<StructuralInventory>>, StorageError> {
        let Some(generation) = self.current_generation_id(request).await? else {
            return Ok(None);
        };
        if let Some(inventory) = self.hotspot_inventory.current(&generation) {
            return Ok(Some(inventory));
        }
        let _computing = tokio::select! {
            biased;
            error = request.stopped() => return Err(storage_error(error)),
            guard = self.hotspot_inventory.computation.lock() => guard,
        };
        // Another request may have completed this generation while this one waited.
        if let Some(inventory) = self.hotspot_inventory.current(&generation) {
            return Ok(Some(inventory));
        }
        let mut build = Build::new();
        while build.phase != Phase::Complete {
            build = self
                .state_with_request(
                    StateAccess::read_only(Some(generation.clone())),
                    request,
                    move |transaction, budget| {
                        let snapshot = transaction.graph_snapshot()?;
                        let mut build = build;
                        build.stage(&snapshot.graph(budget)?, budget)?;
                        Ok(build)
                    },
                )
                .await?;
        }
        let mut files = build.files;
        files.shrink_to_fit();
        let inventory = Arc::new(StructuralInventory { generation, files });
        self.hotspot_inventory.store(&inventory);
        Ok(Some(inventory))
    }

    async fn current_generation_id(
        &self,
        request: &StorageRequest,
    ) -> Result<Option<GenerationId>, StorageError> {
        self.state_with_request(StateAccess::read_only(None), request, |transaction, _| {
            Ok(transaction
                .current()?
                .map(|revision| revision.generation_id))
        })
        .await
    }
}

impl Build {
    fn new() -> Self {
        Self {
            phase: Phase::Files,
            cursor: None,
            workspace: Workspace::default(),
            files: Vec::new(),
            file_index: HashMap::new(),
            symbol_files: HashMap::new(),
            dependents: HashSet::new(),
        }
    }

    /// Aggregate up to [`STAGE_ROWS`] logical rows, in key order, from the
    /// tables still pending. Declarations, routes, centrality, every
    /// non-containment relationship's sites, and unresolved reference sites
    /// are each counted once.
    fn stage(
        &mut self,
        graph: &GraphSnapshot<'_, '_>,
        budget: &mut ReadBudget,
    ) -> Result<(), RocksError> {
        let mut rows = 0_usize;
        while rows < STAGE_ROWS && self.phase != Phase::Complete {
            let after = self.cursor.take();
            let (read, next) = self.page(graph, after.as_ref(), budget)?;
            rows = rows.saturating_add(read).saturating_add(1);
            self.cursor = next;
            if self.cursor.is_none() {
                self.finish_phase()?;
            }
        }
        Ok(())
    }

    /// Read and aggregate one page of the current phase's table after `after`,
    /// returning the rows read and the next cursor.
    fn page(
        &mut self,
        graph: &GraphSnapshot<'_, '_>,
        after: Option<&RecordKey>,
        budget: &mut ReadBudget,
    ) -> Result<(usize, Option<RecordKey>), RocksError> {
        Ok(match self.phase {
            Phase::Files => {
                let (page, next) = graph.files(after, INVENTORY_PAGE_ROWS, budget)?;
                let read = page.len();
                for file in page {
                    budget.checkpoint()?;
                    self.file(file)?;
                }
                (read, next)
            }
            Phase::Symbols => {
                let (page, next) = graph.symbols(after, INVENTORY_PAGE_ROWS, budget)?;
                let read = page.len();
                for symbol in page {
                    budget.checkpoint()?;
                    self.symbol(&symbol)?;
                }
                (read, next)
            }
            Phase::Edges => {
                let (page, next) = graph.edge_sites(after, INVENTORY_PAGE_ROWS, budget)?;
                let read = page.len();
                for edge in page {
                    budget.checkpoint()?;
                    self.edge(&edge)?;
                }
                (read, next)
            }
            Phase::References => {
                let (page, next) = graph.reference_records(after, INVENTORY_PAGE_ROWS, budget)?;
                let read = page.len();
                for reference in page {
                    budget.checkpoint()?;
                    self.reference(&reference)?;
                }
                (read, next)
            }
            Phase::Complete => (0, None),
        })
    }

    fn finish_phase(&mut self) -> Result<(), RocksError> {
        self.phase = match self.phase {
            Phase::Files => Phase::Symbols,
            Phase::Symbols => Phase::Edges,
            Phase::Edges => {
                for (target, _) in std::mem::take(&mut self.dependents) {
                    file_row(&mut self.files, target)?.dependents += 1;
                }
                self.symbol_files = HashMap::new();
                Phase::References
            }
            Phase::References | Phase::Complete => {
                self.file_index = HashMap::new();
                Phase::Complete
            }
        };
        Ok(())
    }

    fn file(&mut self, file: crate::FileInput) -> Result<(), RocksError> {
        self.workspace.charge(
            file.normalized_path
                .len()
                .saturating_add(file.language.len())
                .saturating_add(FILE_ROW_BYTES),
        )?;
        let index = u32::try_from(self.files.len()).map_err(|_| workspace())?;
        if self
            .file_index
            .insert(packed_uuid(file.file_id.as_str())?, index)
            .is_some()
        {
            return Err(corrupt());
        }
        self.files.push(FileRisk {
            path: file.normalized_path,
            language: file.language,
            symbols: 0,
            routes: 0,
            centrality: 0,
            incoming: 0,
            outgoing: 0,
            unresolved: 0,
            dependents: 0,
        });
        Ok(())
    }

    fn symbol(&mut self, symbol: &crate::SymbolInput) -> Result<(), RocksError> {
        self.workspace.charge(SYMBOL_ENTRY_BYTES)?;
        let index = self.file_of(symbol.file_id.as_str())?;
        let row = file_row(&mut self.files, index)?;
        row.symbols += u64::from(symbol.symbol_kind != "file");
        row.routes += u64::from(symbol.symbol_kind == "route");
        row.centrality = row.centrality.max(symbol.pagerank_ppb.unwrap_or(0));
        if self
            .symbol_files
            .insert(packed_uuid(symbol.symbol_id.as_str())?, index)
            .is_some()
        {
            return Err(corrupt());
        }
        Ok(())
    }

    fn edge(&mut self, edge: &EdgeSite) -> Result<(), RocksError> {
        if edge.kind == EdgeKind::Contains {
            return Ok(());
        }
        let source = *self.symbol_files.get(&edge.source).ok_or_else(corrupt)?;
        let target = *self.symbol_files.get(&edge.target).ok_or_else(corrupt)?;
        let sites = u64::from(edge.site_count);
        let row = file_row(&mut self.files, source)?;
        row.outgoing = row.outgoing.checked_add(sites).ok_or_else(corrupt)?;
        let row = file_row(&mut self.files, target)?;
        row.incoming = row.incoming.checked_add(sites).ok_or_else(corrupt)?;
        if source != target && self.dependents.insert((target, source)) {
            self.workspace.charge(DEPENDENT_PAIR_BYTES)?;
        }
        Ok(())
    }

    fn reference(&mut self, reference: &crate::ReferenceInput) -> Result<(), RocksError> {
        if reference.target_symbol_id.is_some() {
            return Ok(());
        }
        let index = self.file_of(reference.file_id.as_str())?;
        let row = file_row(&mut self.files, index)?;
        row.unresolved = row
            .unresolved
            .checked_add(u64::from(reference.site_count))
            .ok_or_else(corrupt)?;
        Ok(())
    }

    fn file_of(&self, file_id: &str) -> Result<u32, RocksError> {
        self.file_index
            .get(&packed_uuid(file_id)?)
            .copied()
            .ok_or_else(corrupt)
    }
}

fn file_row(files: &mut [FileRisk], index: u32) -> Result<&mut FileRisk, RocksError> {
    usize::try_from(index)
        .ok()
        .and_then(|index| files.get_mut(index))
        .ok_or_else(corrupt)
}

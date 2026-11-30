//! Native file pressure and orphan analysis preserve source and ranking fences.

mod inventory;

pub(crate) use inventory::StructuralInventoryCache;

use super::{corrupt, workspace};
use crate::{
    FileHistoryMetrics, FileInput, GraphDirection, NativeDatabase, StorageError, SymbolInput,
    artifacts::native::summaries::visit_documents,
    insights::{
        DEFAULT_INSIGHT_TIMEOUT, DeadCodeCandidate, DeadCodeQuery, StructuralHotspot,
        StructuralHotspotCategory as Category, StructuralHotspotQuery, StructuralHotspotReport,
        StructuralHotspotSort as Sort, validate_limit,
    },
    native_database::{request_for, storage_error},
    retrieval::native::{simple_name, visit_symbols},
    rocks::{GraphSnapshot, ReadBudget, RocksError, StateAccess, StateTransaction},
};
use codevetra_domain::{DocumentKind, EdgeKind, ProjectId, Visibility};
use inventory::{FileRisk, StructuralInventory};
use num_traits::ToPrimitive as _;
use std::collections::{BTreeMap, BTreeSet, HashMap};

impl NativeDatabase {
    /// Rank current files under the default structural/change-risk policy.
    /// # Errors
    /// Rejects invalid bounds, malformed graph/history evidence, or exhausted native reads.
    pub async fn current_structural_hotspots(
        &self,
        project: &ProjectId,
        limit: u16,
    ) -> Result<Vec<StructuralHotspot>, StorageError> {
        self.query_structural_hotspots(project, StructuralHotspotQuery::new(limit)?)
            .await
    }

    /// Apply every churn, recency, category, and centrality filter before ranking.
    /// # Errors
    /// Rejects invalid bounds, arithmetic overflow, or exhausted native workspace.
    pub async fn query_structural_hotspots(
        &self,
        project: &ProjectId,
        request: StructuralHotspotQuery,
    ) -> Result<Vec<StructuralHotspot>, StorageError> {
        let report = self.structural_hotspot_report(project, &[request]).await?;
        Ok(report.into_lenses().into_iter().next().unwrap_or_default())
    }

    /// Rank each lens over one current generation and report history coverage.
    ///
    /// The generation's structural inventory is computed once and retained for
    /// that generation; durable churn rows are joined on every request. When no
    /// churn snapshot exists and every lens requires one, no lens can match and
    /// the inventory is not read.
    /// # Errors
    /// Rejects invalid bounds, malformed graph/history evidence, a generation
    /// change between stages, or exhausted native reads or workspace.
    pub async fn structural_hotspot_report(
        &self,
        project: &ProjectId,
        queries: &[StructuralHotspotQuery],
    ) -> Result<StructuralHotspotReport, StorageError> {
        self.require_project(project)?;
        for query in queries {
            validate_limit(query.limit)?;
        }
        let request = request_for(DEFAULT_INSIGHT_TIMEOUT).map_err(storage_error)?;
        let empty = |history_available| StructuralHotspotReport {
            history_available,
            lenses: vec![Vec::new(); queries.len()],
        };
        let history_available = self
            .state_with_request(
                StateAccess::read_only(None),
                &request,
                |transaction, budget| {
                    crate::history::native::history_available(transaction, budget)
                },
            )
            .await?;
        if !history_available && queries.iter().all(StructuralHotspotQuery::requires_history) {
            return Ok(empty(false));
        }
        let Some(inventory) = self.structural_inventory(&request).await? else {
            return Ok(empty(history_available));
        };
        let joined = std::sync::Arc::clone(&inventory);
        let (history_available, history) = self
            .state_with_request(
                StateAccess::read_only(Some(inventory.generation.clone())),
                &request,
                move |transaction, budget| join_history(transaction, budget, &joined),
            )
            .await?;
        let now = jiff::Timestamp::now().as_second();
        let lenses = queries
            .iter()
            .map(|query| rank_lens(&inventory, &history, *query, now))
            .collect::<Result<Vec<_>, _>>()
            .map_err(storage_error)?;
        Ok(StructuralHotspotReport {
            history_available,
            lenses,
        })
    }

    /// Select structurally unreferenced current implementations with conservative exclusions.
    /// # Errors
    /// Rejects invalid bounds, inconsistent source, or exhausted native graph reads.
    pub async fn current_dead_code(
        &self,
        project: &ProjectId,
        limit: u16,
        include_tests: bool,
    ) -> Result<Vec<DeadCodeCandidate>, StorageError> {
        self.query_current_dead_code(
            project,
            DeadCodeQuery::new(limit)?.with_include_tests(include_tests),
        )
        .await
    }

    /// Apply orphan exclusions before selecting and hydrating the bounded candidate page.
    /// # Errors
    /// Rejects invalid bounds, corrupt topology, or exhausted native workspace.
    pub async fn query_current_dead_code(
        &self,
        project: &ProjectId,
        request: DeadCodeQuery,
    ) -> Result<Vec<DeadCodeCandidate>, StorageError> {
        validate_limit(request.limit)?;
        self.current_graph(project, DEFAULT_INSIGHT_TIMEOUT, move |graph, budget| {
            let mut selected = crate::retrieval::native::RankedRows::new(
                usize::from(request.limit),
                |a: &(SymbolInput, FileInput), b| {
                    b.0.pagerank_ppb
                        .cmp(&a.0.pagerank_ppb)
                        .then(a.1.normalized_path.cmp(&b.1.normalized_path))
                        .then(a.0.start_line.cmp(&b.0.start_line))
                        .then(a.0.symbol_id.cmp(&b.0.symbol_id))
                },
            );
            visit_symbols(graph, budget, |symbol, budget| {
                if symbol.export.exported
                    || !matches!(
                        symbol.symbol_kind.as_str(),
                        "function" | "method" | "class" | "struct" | "component" | "resource"
                    )
                {
                    return Ok(());
                }
                let file = graph.file(&symbol.file_id, budget)?.ok_or(corrupt())?;
                if excluded(&symbol, &file, request) || claimed(graph, &symbol, budget)? {
                    return Ok(());
                }
                selected.insert((symbol, file));
                Ok(())
            })?;
            hydrate_orphans(graph, budget, selected.into_vec())
        })
        .await
        .map(Option::unwrap_or_default)
    }
}

fn matches_hotspot(row: &StructuralHotspot, request: &StructuralHotspotQuery, now: i64) -> bool {
    row.commit_count >= request.minimum_commits
        && row.centrality >= request.minimum_centrality
        && request.recency_days.is_none_or(|days| {
            row.last_touched_unix_seconds
                .and_then(|value| i64::try_from(value).ok())
                .is_some_and(|value| value >= now.saturating_sub(i64::from(days) * 86400))
        })
}

struct RiskScale {
    maximum_pressure: u64,
    maximum_churn: u64,
}

impl RiskScale {
    fn rank(
        &self,
        rows: Vec<StructuralHotspot>,
        request: StructuralHotspotQuery,
    ) -> Result<Vec<StructuralHotspot>, RocksError> {
        let mut selected =
            crate::retrieval::native::RankedRows::new(usize::from(request.limit), |a, b| {
                hotspot_order(a, b, request)
            });
        for mut row in rows {
            row.structural_pressure = ratio(row.structural_risk, self.maximum_pressure)?;
            row.churn_score = ratio(churn(&row)?, self.maximum_churn)?;
            let base = row.centrality * 0.7 + row.structural_pressure * 0.3;
            row.risk_score = base * row.churn_score;
            row.maintenance_score = row.churn_score * (1.0 - row.centrality);
            row.brittle_score = base / (1.0 + row.churn_score);
            if request.category == Category::Brittle && row.external_dependents == 0 {
                continue;
            }
            selected.insert(row);
        }
        Ok(selected.into_vec())
    }
}

/// Durable churn presence and each inventory file's current metrics.
fn join_history(
    transaction: &StateTransaction<'_>,
    budget: &mut ReadBudget,
    inventory: &StructuralInventory,
) -> Result<(bool, Vec<Option<FileHistoryMetrics>>), RocksError> {
    let paths = inventory
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| (file.path.as_str(), index))
        .collect::<HashMap<_, _>>();
    let mut history = vec![None; inventory.files.len()];
    let available = crate::history::native::visit_metrics(transaction, budget, |path, metrics| {
        if let Some(slot) = paths.get(path).and_then(|index| history.get_mut(*index)) {
            *slot = Some(metrics);
        }
        Ok(())
    })?;
    Ok((available, history))
}

fn rank_lens(
    inventory: &StructuralInventory,
    history: &[Option<FileHistoryMetrics>],
    request: StructuralHotspotQuery,
    now: i64,
) -> Result<Vec<StructuralHotspot>, RocksError> {
    let mut rows = Vec::new();
    let (mut maximum_pressure, mut maximum_churn) = (0_u64, 0_u64);
    for (file, history) in inventory.files.iter().zip(history) {
        let row = hotspot(file, *history)?;
        if !matches_hotspot(&row, &request, now) {
            continue;
        }
        maximum_pressure = maximum_pressure.max(row.structural_risk);
        maximum_churn = maximum_churn.max(churn(&row)?);
        rows.push(row);
    }
    RiskScale {
        maximum_pressure,
        maximum_churn,
    }
    .rank(rows, request)
}

const STRUCTURAL_COMPOSITE_WEIGHT: u64 = 100;
const COMMIT_COMPOSITE_CAP: u64 = 1000;
const COMMIT_COMPOSITE_WEIGHT: u64 = 10;
const CHANGED_LINE_COMPOSITE_SCALE: u64 = 10;
const CHANGED_LINE_COMPOSITE_CAP: u64 = 1000;

fn hotspot(
    row: &FileRisk,
    history: Option<FileHistoryMetrics>,
) -> Result<StructuralHotspot, RocksError> {
    let available = history.is_some();
    let history = history.unwrap_or(FileHistoryMetrics {
        commit_count: 0,
        author_count: 0,
        insertions: 0,
        deletions: 0,
        last_touched_at: None,
    });
    let structural = row
        .incoming
        .checked_mul(3)
        .and_then(|value| {
            row.outgoing
                .checked_mul(2)
                .and_then(|out| value.checked_add(out))
        })
        .and_then(|value| value.checked_add(row.unresolved))
        .and_then(|value| {
            row.routes
                .checked_mul(4)
                .and_then(|routes| value.checked_add(routes))
        })
        .ok_or(corrupt())?;
    let composite = structural
        .checked_mul(STRUCTURAL_COMPOSITE_WEIGHT)
        .and_then(|value| {
            value.checked_add(
                history.commit_count.min(COMMIT_COMPOSITE_CAP) * COMMIT_COMPOSITE_WEIGHT,
            )
        })
        .and_then(|value| {
            history
                .insertions
                .checked_add(history.deletions)
                .and_then(|lines| {
                    value.checked_add(
                        (lines / CHANGED_LINE_COMPOSITE_SCALE).min(CHANGED_LINE_COMPOSITE_CAP),
                    )
                })
        })
        .ok_or(corrupt())?;
    let touched = history
        .last_touched_at
        .map(|seconds| {
            i64::try_from(seconds)
                .map_err(|_| corrupt())
                .and_then(|seconds| jiff::Timestamp::from_second(seconds).map_err(|_| corrupt()))
                .map(|timestamp| timestamp.to_string())
        })
        .transpose()?;
    Ok(StructuralHotspot {
        path: row.path.clone(),
        language: row.language.clone(),
        symbols: row.symbols,
        incoming_edges: row.incoming,
        outgoing_edges: row.outgoing,
        unresolved_references: row.unresolved,
        routes: row.routes,
        structural_risk: structural,
        commit_count: history.commit_count,
        author_count: history.author_count,
        insertions: history.insertions,
        deletions: history.deletions,
        last_touched_at: touched,
        last_touched_unix_seconds: history.last_touched_at,
        history_available: available,
        composite_risk: composite,
        centrality: f64::from(row.centrality) / 1e9,
        structural_pressure: 0.0,
        churn_score: 0.0,
        risk_score: 0.0,
        maintenance_score: 0.0,
        brittle_score: 0.0,
        external_dependents: row.dependents,
    })
}
fn churn(row: &StructuralHotspot) -> Result<u64, RocksError> {
    row.commit_count
        .checked_mul(10)
        .and_then(|value| value.checked_add(row.insertions))
        .and_then(|value| value.checked_add(row.deletions))
        .ok_or(corrupt())
}
fn ratio(value: u64, maximum: u64) -> Result<f64, RocksError> {
    Ok(if maximum == 0 {
        0.0
    } else {
        value.to_f64().ok_or(corrupt())? / maximum.to_f64().ok_or(corrupt())?
    })
}
fn hotspot_order(
    a: &StructuralHotspot,
    b: &StructuralHotspot,
    request: StructuralHotspotQuery,
) -> std::cmp::Ordering {
    let (first_a, first_b, second_a, second_b) = match (request.category, request.sort) {
        (Category::Risk, Sort::Centrality) => {
            (a.centrality, b.centrality, a.risk_score, b.risk_score)
        }
        (Category::Risk, Sort::Churn) => (a.churn_score, b.churn_score, a.risk_score, b.risk_score),
        (Category::Risk, Sort::Risk) => (a.risk_score, b.risk_score, a.centrality, b.centrality),
        (Category::Maintenance, _) => (
            a.maintenance_score,
            b.maintenance_score,
            a.churn_score,
            b.churn_score,
        ),
        (Category::Brittle, _) => (a.brittle_score, b.brittle_score, a.centrality, b.centrality),
    };
    first_b
        .total_cmp(&first_a)
        .then(second_b.total_cmp(&second_a))
        .then(a.path.cmp(&b.path))
}

fn excluded(symbol: &SymbolInput, file: &FileInput, request: DeadCodeQuery) -> bool {
    let segments = file
        .normalized_path
        .to_ascii_lowercase()
        .split('/')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let test = crate::retrieval::native::test_path(&file.normalized_path)
        || segments.iter().any(|part| {
            matches!(
                part.as_str(),
                "script"
                    | "scripts"
                    | "bench"
                    | "benches"
                    | "benchmark"
                    | "benchmarks"
                    | "example"
                    | "examples"
                    | "sample"
                    | "samples"
                    | "demo"
                    | "demos"
            )
        })
        || (file.language == "rust"
            && symbol
                .qualified_name
                .split("::")
                .any(|part| part == "tests"));
    let fixture = segments.iter().any(|part| {
        matches!(
            part.as_str(),
            "fixture" | "fixtures" | "test-bed" | "test-beds" | "__mocks__" | "mock" | "mocks"
        )
    });
    let name = simple_name(&symbol.qualified_name);
    (!request.include_tests && test)
        || (request.exclude_fixtures && fixture)
        || (file.language == "rust"
            && name == "main"
            && (matches!(
                file.normalized_path.rsplit('/').next(),
                Some("build.rs" | "main.rs")
            ) || file.normalized_path.contains("/bin/")))
        || (file.normalized_path.starts_with("src/installer/targets/")
            && symbol.symbol_kind == "method"
            && matches!(
                name,
                "supportsLocation"
                    | "detect"
                    | "install"
                    | "uninstall"
                    | "printConfig"
                    | "describePaths"
            ))
}
fn claimed(
    graph: &GraphSnapshot<'_, '_>,
    symbol: &SymbolInput,
    budget: &mut ReadBudget,
) -> Result<bool, RocksError> {
    let mut claimed = false;
    graph
        .adjacency(&symbol.symbol_id, GraphDirection::Incoming)
        .visit(budget, |link, budget| {
            if link.source_symbol_id() != &symbol.symbol_id
                && matches!(
                    link.kind().as_str(),
                    "calls"
                        | "references"
                        | "instantiates"
                        | "tests"
                        | "exports"
                        | "implements"
                        | "extends"
                        | "overrides"
                        | "decorates"
                        | "type_of"
                        | "returns"
                        | "field_access"
                )
            {
                claimed = true;
            }
            if link.kind() == EdgeKind::Contains
                && symbol.symbol_kind == "method"
                && !matches!(
                    symbol.visibility,
                    Some(Visibility::Private | Visibility::Protected)
                )
            {
                let parent = graph
                    .symbol(link.source_symbol_id(), budget)?
                    .ok_or(corrupt())?;
                if parent.export.exported
                    && matches!(
                        parent.symbol_kind.as_str(),
                        "class" | "struct" | "trait" | "protocol" | "interface"
                    )
                {
                    claimed = true;
                }
            }
            Ok(())
        })?;
    Ok(claimed)
}

fn hydrate_orphans(
    graph: &GraphSnapshot<'_, '_>,
    budget: &mut ReadBudget,
    selected: Vec<(SymbolInput, FileInput)>,
) -> Result<Vec<DeadCodeCandidate>, RocksError> {
    let ids = selected
        .iter()
        .map(|(symbol, _)| symbol.symbol_id.clone())
        .collect::<BTreeSet<_>>();
    let mut code = BTreeMap::new();
    let mut bytes = 0_usize;
    visit_documents(graph, budget, |document, _| {
        if matches!(document.kind, DocumentKind::Symbol | DocumentKind::Test)
            && let Some(id) = document.symbol_id
            && ids.contains(&id)
            && !code.contains_key(&id)
        {
            bytes = bytes.saturating_add(document.code.len() + 128);
            if bytes > 32 * 1_048_576 {
                return Err(workspace());
            }
            code.insert(id, document.code);
        }
        Ok(())
    })?;
    let mut output = Vec::new();
    for (symbol, file) in selected {
        let mut outgoing = 0_u64;
        let mut dispatch = false;
        graph
            .adjacency(&symbol.symbol_id, GraphDirection::Outgoing)
            .visit(budget, |link, _| {
                outgoing += u64::from(!matches!(link.kind().as_str(), "contains" | "def_use"));
                Ok(())
            })?;
        graph
            .adjacency(&symbol.symbol_id, GraphDirection::Incoming)
            .visit(budget, |link, budget| {
                if link.kind() == EdgeKind::Contains {
                    graph
                        .adjacency(link.source_symbol_id(), GraphDirection::Outgoing)
                        .visit(budget, |parent, _| {
                            dispatch |= matches!(parent.kind().as_str(), "implements" | "extends");
                            Ok(())
                        })?;
                }
                Ok(())
            })?;
        let safe_code = code.remove(&symbol.symbol_id).unwrap_or_default();
        output.push((
            DeadCodeCandidate {
                symbol_id: symbol.symbol_id.to_string(),
                path: file.normalized_path,
                language: file.language,
                symbol_kind: symbol.symbol_kind,
                qualified_name: symbol.qualified_name,
                start_line: symbol.start_line,
                incoming_edges: 0,
                outgoing_edges: outgoing,
                safe_code,
                interface_dispatch_risk: dispatch,
                reason: "no_incoming_structural_evidence",
            },
            symbol.pagerank_ppb,
        ));
    }
    output.sort_by(|a, b| {
        b.0.outgoing_edges
            .cmp(&a.0.outgoing_edges)
            .then(b.1.cmp(&a.1))
            .then(a.0.path.cmp(&b.0.path))
            .then(a.0.start_line.cmp(&b.0.start_line))
            .then(a.0.symbol_id.cmp(&b.0.symbol_id))
    });
    Ok(output.into_iter().map(|(row, _)| row).collect())
}

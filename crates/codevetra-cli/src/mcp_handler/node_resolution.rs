//! Single and batch node lookups share one generation and candidate policy.
use super::*;

pub(super) async fn resolve_node_records(
    request: NodeResolutionRequest<'_>,
) -> Result<NodeResolution, ToolError> {
    let mut records = Vec::new();
    let mut unresolved = Vec::new();
    let mut ambiguous = Vec::new();
    let mut seen = BTreeSet::new();
    for requested in &request.parsed.requested {
        if request.cancellation.is_cancelled() {
            return Err(safe_error(
                ToolErrorCode::Unavailable,
                "CodeVetra request was cancelled",
            ));
        }
        match resolve_input(&request, requested).await? {
            NodeNameResolution::Resolved(symbol) => {
                if seen.insert(symbol.symbol_id().clone()) {
                    records.push((requested.clone(), *symbol));
                }
            }
            NodeNameResolution::Unresolved => {
                let error = node_symbol_not_found_error();
                if !request.parsed.batch {
                    return Err(error);
                }
                unresolved.push(json!({"requested":requested,"error":error.wire_message()}));
            }
            NodeNameResolution::Ambiguous {
                candidates,
                truncated,
            } => {
                if !request.parsed.batch {
                    return Err(ambiguity_error(&candidates, truncated));
                }
                ambiguous.push(json!({
                    "requested": requested,
                    "candidates": candidates.iter().map(node_ambiguous_candidate).collect::<Vec<_>>(),
                    "truncated": truncated,
                }));
            }
        }
    }
    Ok(NodeResolution {
        records,
        unresolved,
        ambiguous,
        deduplicated: seen.len(),
    })
}

async fn resolve_input(
    request: &NodeResolutionRequest<'_>,
    requested: &str,
) -> Result<NodeNameResolution, ToolError> {
    let database = request.handler.runtime.database();
    let generation = request.generation.generation_id();
    let kind = request.parsed.kind;
    let matches = if let Ok(symbol_id) = SymbolId::parse(requested) {
        let mut records = database
            .current_symbols_by_ids(CurrentSymbolSetLookup::new(
                request.project_id,
                generation,
                std::slice::from_ref(&symbol_id),
            ))
            .await
            .map_err(internal_error)?;
        records.retain(|row| kind.is_none_or(|kind| kind.as_str() == row.symbol_kind()));
        records
    } else {
        let scope = worktree_scope::active();
        database
            .resolve_current_symbols_by_name(
                codevetra_db::ExactTextLookup::new(
                    CurrentGenerationLookup::new(request.project_id, generation),
                    requested,
                    NODE_AMBIGUOUS_CANDIDATE_LIMIT + 1,
                ),
                kind,
                move |path| scope.as_ref().is_some_and(|scope| scope.matches_path(path)),
            )
            .await
            .map_err(internal_error)?
    };
    NodeNameResolution::from_matches(matches)
}

pub(super) fn ambiguity_error(candidates: &[CurrentSymbolRecord], truncated: bool) -> ToolError {
    const ADVICE: &str = "Ambiguous symbol. Inspect a listed symbolId with codevetra_node or codevetra node --symbol-id. ";
    let mut rows = candidates
        .iter()
        .map(node_ambiguous_candidate)
        .collect::<Vec<_>>();
    let message = |rows: &[Value], omitted| {
        let details = json!({"candidates":rows,"truncated":omitted});
        format!("{ADVICE}{details}")
    };
    while rows.len() >= 2 {
        let text = message(&rows, truncated || rows.len() < candidates.len());
        if text.len() <= ToolError::MAXIMUM_SAFE_MESSAGE_BYTES {
            return safe_error(ToolErrorCode::InvalidArguments, text);
        }
        if rows.len() == 2 {
            break;
        }
        rows.pop();
    }
    // Even two long Unicode or escaped names can exceed the wire ceiling.
    // Keep both IDs actionable and shorten only display labels.
    for row in &mut rows {
        for key in ["qualifiedName", "path"] {
            if let Some(text) = row[key].as_str() {
                row[key] = Value::String(short_label(text));
            }
        }
    }
    safe_error(ToolErrorCode::InvalidArguments, message(&rows, true))
}

fn short_label(text: &str) -> String {
    let mut prefix = text;
    while json!(prefix).to_string().len() > 100 {
        prefix = &text[..text.floor_char_boundary(prefix.len() / 2)];
    }
    if prefix.len() == text.len() {
        prefix.to_owned()
    } else {
        format!("{prefix}…")
    }
}

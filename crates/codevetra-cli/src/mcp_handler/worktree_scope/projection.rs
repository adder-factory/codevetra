//! Project the structured response before rendering or offering reusable source.
use super::{Scope, ToolError, ToolResult};
use crate::mcp_handler::{
    CodeVetraMcpHandler, CurrentSymbolSetLookup, GenerationId, SymbolId, ToolCallContext,
    ensure_request_active, internal_error, mapped_paths, worktree_overlay,
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Write as _,
};

type Fields = Map<String, Value>;

const PATH_KEYS: &[&str] = &[
    "path",
    "file",
    "normalizedPath",
    "normalized_path",
    "rootManifest",
    "directory",
    "oldPath",
    "newPath",
    "indexedPath",
    "old_path",
    "new_path",
    "indexed_path",
    "changedFile",
    "changed_file",
    "expectedToChange",
    "targetPath",
    "target_path",
    "graphTargetPath",
    "sourcePath",
    "source_path",
    "pathA",
    "pathB",
    "path_a",
    "path_b",
    "fromFile",
    "toFile",
    "from_file",
    "to_file",
];
const IDENTITIES: &[&str] = &[
    "symbol",
    "document",
    "file",
    "location",
    "enclosingSymbol",
    "candidate",
    "definition",
];
const ENDPOINTS: &[&str] = &[
    "from_symbol_id",
    "to_symbol_id",
    "source_symbol_id",
    "target_symbol_id",
    "owner_symbol_id",
    "fromSymbolId",
    "toSymbolId",
    "sourceSymbolId",
    "targetSymbolId",
    "ownerSymbolId",
    "edge_source_symbol_id",
    "edge_target_symbol_id",
];

fn path_field(key: &str) -> bool {
    PATH_KEYS.contains(&key) || key.ends_with("Path") || key.ends_with("_path")
}

fn path_list(key: &str) -> bool {
    matches!(
        key,
        "paths"
            | "files"
            | "changedFiles"
            | "changedPaths"
            | "inputFiles"
            | "matchedInputs"
            | "unmatchedFiles"
            | "unmatchedInputs"
            | "reachedBarrels"
            | "indexed_changed_files"
            | "indexedChangedFiles"
            | "importPaths"
            | "workspaceManifests"
            | "nestedManifestHints"
            | "changed_paths"
            | "changed_files"
    )
}

fn source_field(key: &str) -> bool {
    matches!(
        key,
        "text"
            | "excerpt"
            | "snippet"
            | "preview"
            | "signature"
            | "safeCode"
            | "safe_code"
            | "codeText"
            | "code_text"
            | "naturalText"
            | "natural_text"
            | "sourceText"
            | "source_text"
            | "representedSite"
            | "represented_site"
            | "body"
            | "docComment"
            | "doc_comment"
            | "sourceHandle"
            | "sourceReference"
    )
}

fn direct_path(fields: &Fields) -> Option<&str> {
    ["path", "file", "normalizedPath", "normalized_path"]
        .into_iter()
        .find_map(|key| fields.get(key)?.as_str())
}

/// Items can wrap an identity (for example a judgement wraps its candidate).
/// Separate result envelopes and adjacent file records keep their own provenance.
fn owner_path(fields: &Fields) -> Option<&str> {
    direct_path(fields).or_else(|| {
        IDENTITIES
            .iter()
            .find_map(|key| direct_path(fields.get(*key)?.as_object()?))
    })
}

// Free text in a changed record is withheld by default. These are location,
// symbol identity, enum or digest fields of the public evidence types.
fn retained_string(key: &str) -> bool {
    path_field(key)
        || ENDPOINTS.contains(&key)
        || matches!(
            key,
            "name"
                | "qualifiedName"
                | "qualified_name"
                | "symbolName"
                | "symbol_name"
                | "package"
                | "declaredRuntime"
                | "declaredDevelopment"
                | "declaredOptional"
                | "declaredPeer"
                | "unusedRuntimeCandidates"
                | "unusedDevelopmentCandidates"
                | "unusedOptionalCandidates"
                | "unusedPeerCandidates"
                | "enclosingQualifiedName"
                | "kind"
                | "symbolKind"
                | "symbol_kind"
                | "referenceKind"
                | "reference_kind"
                | "edgeKind"
                | "edge_kind"
                | "edgeKinds"
                | "stepKind"
                | "relation"
                | "direction"
                | "id"
                | "symbolId"
                | "symbol_id"
                | "fileId"
                | "file_id"
                | "generationId"
                | "generation_id"
                | "documentId"
                | "document_id"
                | "enclosingSymbolId"
                | "from"
                | "to"
                | "target"
                | "language"
                | "visibility"
                | "representation"
                | "parseStatus"
                | "status"
                | "state"
                | "freshness"
                | "sourceRevision"
                | "source_revision"
                | "contentHash"
                | "content_hash"
                | "commit"
                | "sha"
                | "precision"
                | "channel"
                | "role"
                | "resolution"
                | "adapter"
                | "model"
                | "finishReason"
                | "operation"
                | "hazard"
                | "evidenceLevel"
                | "severity"
                | "verdict"
                | "finding"
                | "format"
                | "mode"
                | "scope"
                | "coordinateSystem"
                | "changedEndpointPaths"
                | "matchedAnchorIds"
                | "symbolIds"
        )
}

fn endpoints(fields: &Fields) -> impl Iterator<Item = &str> {
    ENDPOINTS
        .iter()
        .filter_map(|key| fields.get(*key)?.as_str())
        .chain(
            fields
                .get(super::COMPACT_ENDPOINTS)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
        .chain(
            ["from", "to"]
                .into_iter()
                .filter(|_| fields.contains_key("edgeKind"))
                .filter_map(|key| fields.get(key)?.as_str()),
        )
        .chain(
            fields
                .get("target")
                .filter(|_| fields.contains_key("expanded") && fields.contains_key("step"))
                .and_then(Value::as_str),
        )
        .chain(
            fields
                .get("matchedAnchorIds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
}

fn endpoint_read_error(error: &codevetra_db::StorageError) -> ToolError {
    use super::{ToolErrorCode, safe_error};
    use codevetra_db::StorageError;
    match error {
        StorageError::CurrentGenerationChanged | StorageError::GenerationNotFound => safe_error(
            ToolErrorCode::Conflict,
            "Index generation changed while locating worktree scope endpoints. Repeat the query.",
        ),
        StorageError::StatementTimeout { .. } => safe_error(
            ToolErrorCode::Timeout,
            "Worktree scope endpoint lookup reached its native deadline.",
        ),
        StorageError::NativeCapacityExceeded { resource } => safe_error(
            ToolErrorCode::Unavailable,
            format!(
                "Worktree scope endpoints exceed the native {resource} limit. Request fewer items."
            ),
        ),
        _ => ToolError::internal(),
    }
}

/// An evidence item's path can be its usage site while its symbol ID names a
/// declaration elsewhere. Resolve opaque endpoints against the opening generation.
#[derive(Default)]
struct Endpoints {
    wanted: BTreeSet<SymbolId>,
    incomplete: bool,
}

impl Endpoints {
    // Native symbol-set reads admit at most 500 IDs. Retain at most four batches.
    const BATCH_SIZE: usize = 500;
    const MAX_BATCHES: usize = 4;

    fn collect(&mut self, value: &Value, context: &ToolCallContext) -> Result<(), ToolError> {
        ensure_request_active(context)?;
        match value {
            Value::Object(fields) => {
                for id in endpoints(fields).filter_map(|id| SymbolId::parse(id).ok()) {
                    if self.wanted.len() < Self::BATCH_SIZE * Self::MAX_BATCHES {
                        self.wanted.insert(id);
                    } else if !self.wanted.contains(&id) {
                        self.incomplete = true;
                    }
                }
                for child in fields.values() {
                    self.collect(child, context)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.collect(item, context)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn resolve(
        self,
        handler: &CodeVetraMcpHandler,
        generation: Option<&GenerationId>,
        context: &ToolCallContext,
    ) -> Result<HashMap<String, String>, ToolError> {
        let ids = self.wanted.into_iter().collect::<Vec<_>>();
        let mut paths = HashMap::new();
        if !ids.is_empty() {
            let db = handler.runtime.database();
            // Each read fences this same generation. A shorter page means the other
            // IDs have no symbol there (for example an overlay or document identity).
            if let Some(generation) = generation {
                for batch in ids.chunks(Self::BATCH_SIZE) {
                    ensure_request_active(context)?;
                    let rows = db
                        .current_symbols_by_ids(CurrentSymbolSetLookup::new(
                            db.project_id(),
                            generation,
                            batch,
                        ))
                        .await
                        .map_err(|error| endpoint_read_error(&error))?;
                    for symbol in rows {
                        paths.insert(
                            symbol.symbol_id().as_str().to_owned(),
                            symbol.path().as_str().to_owned(),
                        );
                    }
                }
            }
            let current = db
                .current_generation_record(db.project_id())
                .await
                .map_err(|error| endpoint_read_error(&error))?;
            if current
                .as_ref()
                .map(codevetra_db::CurrentGenerationRecord::generation_id)
                != generation
            {
                return Err(endpoint_read_error(
                    &codevetra_db::StorageError::CurrentGenerationChanged,
                ));
            }
        }
        Ok(paths)
    }
}

struct Projection<'a> {
    scope: &'a Scope,
    root: &'a str,
    mapped_root: &'a str,
    symbols: HashMap<String, String>,
    marked: usize,
    local_files: BTreeSet<String>,
    context: &'a ToolCallContext,
}

/// Live excerpts. With an overlay the handler read them from the linked worktree
/// itself, so they hold no stale text to withhold.
const LIVE_EXCERPTS: &str = "workingTree";

impl Projection<'_> {
    fn relative_path<'a>(&self, path: &'a str) -> &'a str {
        [self.root, self.mapped_root]
            .into_iter()
            .filter(|root| !root.is_empty())
            .find_map(|root| {
                path.strip_prefix(root.trim_end_matches('/'))?
                    .strip_prefix('/')
            })
            .unwrap_or(path)
    }

    fn matched_path<'a>(&self, path: &'a str) -> Option<&'a str> {
        let relative = self.relative_path(path);
        self.scope.paths.matches(relative).then_some(relative)
    }

    // A list row or single-result envelope can wrap its file several objects deep.
    // Stop at arrays: each row will establish its own owner during projection.
    fn has_changed_identity(&self, fields: &Fields) -> bool {
        fields.values().filter_map(Value::as_object).any(|child| {
            direct_path(child).map_or_else(
                || self.has_changed_identity(child),
                |path| self.matched_path(path).is_some(),
            )
        })
    }

    fn visit(
        &mut self,
        value: &mut Value,
        key: &str,
        inherited: bool,
        list_item: bool,
    ) -> Result<(), ToolError> {
        ensure_request_active(self.context)?;
        match value {
            Value::Array(items) => {
                for item in items {
                    self.visit(item, key, inherited, true)?;
                }
            }
            Value::Object(fields) => self.object(
                fields,
                inherited,
                list_item,
                matches!(key, "evidence" | "result"),
            )?,
            Value::String(path) if list_item => {
                if let Some(relative) = self.matched_path(path) {
                    // A new string-valued column may itself contain a source line that
                    // looks like a path. Only echo known location fields or exact declarations.
                    if path_list(key) || self.scope.paths.exact.contains(relative) {
                        self.local_files.insert(relative.to_owned());
                        *value = json!({"path":path,"scope":"changed"});
                    } else {
                        *value = json!({"scope":"changed"});
                    }
                    self.marked += 1;
                } else if inherited && !retained_string(key) && !path_list(key) {
                    *value = json!({"scope":"changed"});
                    self.marked += 1;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn object(
        &mut self,
        fields: &mut Fields,
        inherited: bool,
        file_item: bool,
        payload: bool,
    ) -> Result<(), ToolError> {
        let (changed, inherited) = self.classify(fields, inherited, file_item, payload);
        let edge_changed = self.mark_edge_endpoints(fields);
        let owned = edge_changed || changed || inherited;
        if owned {
            self.mark_owned(fields, changed || edge_changed, file_item);
        }
        self.visit_children(fields, owned)?;
        finish_source_reports(fields)
    }

    // Returns whether the record itself is changed and whether its children inherit
    // the changed owner, recording every changed path it names for local reading.
    fn classify(
        &mut self,
        fields: &Fields,
        inherited: bool,
        file_item: bool,
        payload: bool,
    ) -> (bool, bool) {
        // A dependency edge has both the enclosing file and its own target path.
        let from_changed_file = inherited && fields.contains_key("edgeKinds");
        let location = owner_path(fields);
        let (module, changed_module) = self.module_paragraph(fields);
        let inherited = if module {
            changed_module
        } else {
            location.map_or(inherited, |path| self.matched_path(path).is_some())
        };
        let mut changed = from_changed_file
            || changed_module
            || (location.is_none() && (file_item || payload) && self.has_changed_identity(fields));
        if let Some(path) = location.and_then(|path| self.matched_path(path)) {
            self.local_files.insert(path.to_owned());
            changed = true;
        }
        changed |= self.mark_path_fields(fields, file_item && location.is_none());
        (changed, inherited)
    }

    // A cached module paragraph can quote any descendant, including a caller-only
    // file. Returns whether the record is one and whether its directory is changed.
    fn module_paragraph(&mut self, fields: &Fields) -> (bool, bool) {
        let Some(directory) = fields
            .get("directory")
            .and_then(Value::as_str)
            .filter(|_| fields.get("summary").is_some_and(Value::is_string))
        else {
            return (false, false);
        };
        let directory = self.relative_path(directory);
        if !self.scope.paths.intersects_directory(directory) {
            return (true, false);
        }
        self.local_files.insert(format!("{directory}/"));
        (true, true)
    }

    // Checks path-valued fields, or every string field of a list row without its own
    // location, and returns whether any names a changed file.
    fn mark_path_fields(&mut self, fields: &Fields, any_field: bool) -> bool {
        let mut changed = false;
        for (key, value) in fields {
            if (any_field || path_field(key))
                && let Some(relative) = value.as_str().and_then(|text| self.matched_path(text))
            {
                changed = true;
                if path_field(key) || self.scope.paths.exact.contains(relative) {
                    self.local_files.insert(relative.to_owned());
                }
            }
        }
        changed
    }

    fn mark_owned(&mut self, fields: &mut Fields, changed: bool, file_item: bool) {
        let withheld = redact(fields);
        if changed {
            // A few domain records already expose their own scope (for example
            // a router identity). Keep it if this record itself also needs a mark.
            if let Some(previous) = fields.insert("scope".into(), json!("changed")) {
                fields.insert("indexedScope".into(), previous);
            }
            self.marked += 1;
        } else if !fields.contains_key("scope")
            && (withheld || (file_item && fields.values().any(Value::is_string)))
        {
            fields.insert("scope".into(), json!("changed"));
            self.marked += 1;
        }
    }

    fn visit_children(&mut self, fields: &mut Fields, owned: bool) -> Result<(), ToolError> {
        let drift = fields.contains_key("addedCount")
            && fields.contains_key("modifiedCount")
            && fields.contains_key("deletedCount");
        let before_children = self.marked;
        for (key, child) in fields.iter_mut() {
            if key == "fileSummaries" {
                self.file_summaries(child);
            } else if (key != LIVE_EXCERPTS || self.scope.overlay.is_none())
                && key != "changedEndpointPaths"
            {
                let key = if drift && matches!(key.as_str(), "added" | "modified" | "deleted") {
                    "paths"
                } else {
                    key
                };
                self.visit(child, key, owned, false)?;
            }
        }
        if self.marked > before_children
            && fields.contains_key("grounding")
            && let Some(answer) = fields.get_mut("answer")
        {
            // An answer has no per-sentence locations and can quote any grounding row.
            self.visit(answer, "answer", true, true)?;
        }
        Ok(())
    }

    fn mark_edge_endpoints(&mut self, fields: &mut Fields) -> bool {
        let changed_endpoints = endpoints(fields)
            .filter_map(|id| self.symbols.get(id))
            .filter_map(|path| self.matched_path(path))
            .collect::<BTreeSet<_>>();
        let edge_changed = !changed_endpoints.is_empty();
        if edge_changed {
            self.local_files
                .extend(changed_endpoints.iter().map(|path| (*path).to_owned()));
            fields.insert("changedEndpointPaths".into(), json!(changed_endpoints));
        }
        fields.remove(super::COMPACT_ENDPOINTS);
        edge_changed
    }

    fn file_summaries(&mut self, value: &mut Value) {
        if let Some(summaries) = value.as_object_mut() {
            for (path, summary) in summaries {
                if let Some(path) = self.matched_path(path) {
                    self.local_files.insert(path.to_owned());
                    *summary = json!({"path":path,"scope":"changed"});
                    self.marked += 1;
                }
            }
        }
    }
}

fn finish_source_reports(fields: &mut Fields) -> Result<(), ToolError> {
    reconcile_windows(fields);
    if fields.contains_key("windows")
        && fields.contains_key("encodedBytes")
        && let Some(maximum) = fields.get("maximumBytes").and_then(Value::as_u64)
    {
        account_report(fields, maximum)?;
    }
    if fields
        .get("source")
        .and_then(|source| source.get("scope"))
        .and_then(Value::as_str)
        == Some("changed")
        && let Some(recovery) = fields.get_mut("recovery").and_then(Value::as_object_mut)
    {
        recovery.insert(
            "state".into(),
            json!("revalidated_source_withheld_for_scope"),
        );
    }
    Ok(())
}

/// Allocation metadata describes the bodies prepared on the indexed host. Keep its
/// counts with that provenance when delivery withholds one or more source windows.
fn reconcile_windows(fields: &mut Fields) {
    let windows = fields
        .get("sourceWindows")
        .or_else(|| fields.get("windows"))
        .and_then(Value::as_array);
    let Some(windows) = windows else { return };
    let withheld = windows
        .iter()
        .filter(|window| window.get("scope").and_then(Value::as_str) == Some("changed"))
        .count();
    if withheld == 0 {
        return;
    }
    let full = windows
        .iter()
        .filter(|window| window.get("representation").and_then(Value::as_str) == Some("full"))
        .count();
    let incomplete = windows.len() - full;
    let metadata = if fields.contains_key("sourceWindowStatus") {
        fields
            .get_mut("sourceWindowStatus")
            .and_then(Value::as_object_mut)
    } else if fields.contains_key("sourceAllocation") {
        fields
            .get_mut("sourceAllocation")
            .and_then(Value::as_object_mut)
    } else {
        Some(fields)
    };
    if let Some(metadata) = metadata.filter(|object| object.contains_key("requiredBodiesComplete"))
    {
        metadata.insert("scopeWithheldWindows".into(), json!(withheld));
        metadata.insert("requiredBodiesComplete".into(), json!(false));
        metadata.insert("fullBodies".into(), json!(full));
        metadata.insert("incompleteBodies".into(), json!(incomplete));
    }
}

// Both trace and source allocation report their exact compact JSON size. Their existing
// byte ceilings apply after projection, including any self-reported count digits.
pub(in crate::mcp_handler) fn account_report(
    fields: &mut Fields,
    maximum: u64,
) -> Result<(), ToolError> {
    let limit = usize::try_from(maximum).map_err(internal_error)?;
    for _ in 0..4 {
        let size = super::encoded_bytes(fields, limit).ok_or_else(|| {
            super::safe_error(
                super::ToolErrorCode::Unavailable,
                "Scoped evidence exceeds the requested report byte limit. Request fewer items.",
            )
        })?;
        let size = u64::try_from(size).map_err(internal_error)?;
        if fields.get("encodedBytes").and_then(Value::as_u64) == Some(size) {
            return Ok(());
        }
        fields.insert("encodedBytes".into(), json!(size));
    }
    Err(ToolError::internal())
}

fn escape_display_paths(value: &mut Value, key: &str) {
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                escape_display_paths(child, key);
            }
        }
        Value::Array(items) => {
            for item in items {
                escape_display_paths(item, key);
            }
        }
        Value::String(path)
            if path_field(key) || path_list(key) || key == "changedEndpointPaths" =>
        {
            if let std::borrow::Cow::Owned(escaped) = super::display_path(path) {
                *path = escaped;
            }
        }
        _ => {}
    }
}

fn redact(fields: &mut Fields) -> bool {
    let had_excerpt = fields.contains_key("excerpt");
    // The span remains available even when the text of a source window is withheld.
    if let Some(Value::Object(mut bounds)) = fields.remove("excerpt") {
        bounds.remove("text");
        fields.insert("sourceRange".into(), Value::Object(bounds));
        if fields.contains_key("representation")
            && let Some(symbol) = fields.get("symbol")
            && let Some((start, end)) = symbol
                .get("start_byte")
                .and_then(Value::as_u64)
                .zip(symbol.get("end_byte").and_then(Value::as_u64))
        {
            fields.insert(
                "omitted_ranges".into(),
                json!([{"startByte":start,"endByte":end}]),
            );
            fields.insert("representation".into(), json!("unavailable"));
        }
    }
    let named_edge = fields.contains_key("edgeKind")
        && fields.get("source").is_some_and(Value::is_string)
        && fields.get("target").is_some_and(Value::is_string);
    let before = fields.len();
    fields.retain(|key, value| {
        !source_field(key)
            && key != "code"
            && (!value.is_string() || retained_string(key) || (named_edge && key == "source"))
    });
    had_excerpt || before != fields.len()
}

fn check_explore_budget(fields: &Fields) -> Result<(), ToolError> {
    if fields
        .get("evidence")
        .and_then(|e| e.get("lowTokens"))
        .and_then(Value::as_bool)
        == Some(true)
        && let Some(packet) = fields
            .get("evidence")
            .and_then(|e| e.get("packet"))
            .filter(|p| p.get("omittedEvidence").is_some())
        && let Some(rows) = packet.get("evidence").and_then(Value::as_array)
    {
        let mut remaining = super::super::COMPACT_EXPLORE_EVIDENCE_BYTES;
        for row in rows {
            let bytes = super::encoded_bytes(row, remaining).ok_or_else(|| {
                    super::safe_error(super::ToolErrorCode::Unavailable, "Scoped evidence exceeds the compact exploration byte limit. Request fewer items.")
                })?;
            remaining -= bytes;
        }
    }
    Ok(())
}

impl Scope {
    pub(in crate::mcp_handler) async fn opening_generation(
        &self,
        handler: &CodeVetraMcpHandler,
    ) -> Result<Option<GenerationId>, ToolError> {
        if self.paths.len() == 0 {
            return Ok(None);
        }
        let db = handler.runtime.database();
        Ok(db
            .current_generation_record(db.project_id())
            .await
            .map_err(|error| endpoint_read_error(&error))?
            .map(|record| record.generation_id().clone()))
    }

    pub(in crate::mcp_handler) async fn present(
        &self,
        mut result: ToolResult,
        handler: &CodeVetraMcpHandler,
        output: Option<mapped_paths::Output>,
        generation: Option<&GenerationId>,
        context: &ToolCallContext,
    ) -> Result<ToolResult, ToolError> {
        if result.is_error() || result.structured_content().is_none() {
            return Ok(result);
        }
        let root = handler
            .runtime
            .project_root_for_host_operations()
            .to_str()
            .unwrap_or_default();
        let mapped_root = handler
            .project_cache
            .path_map
            .get()
            .map(|map| map.to_client(root))
            .transpose()
            .map_err(|_| super::super::invalid_arguments())?;
        let fields = result
            .structured_content_mut()
            .ok_or_else(ToolError::internal)?;
        let mut symbols = Endpoints::default();
        let mut fields = Value::Object(std::mem::take(fields));
        if self.paths.len() > 0 {
            symbols.collect(&fields, context)?;
        }
        let incomplete_edges = symbols.incomplete;
        let mut projection = Projection {
            scope: self,
            root,
            mapped_root: mapped_root.as_deref().unwrap_or(root),
            context,
            symbols: symbols.resolve(handler, generation, context).await?,
            marked: 0,
            local_files: BTreeSet::new(),
        };
        if self.paths.len() > 0 {
            projection.visit(&mut fields, "", false, false)?;
        }
        let Value::Object(mut fields) = fields else {
            return Err(ToolError::internal());
        };
        if self.summarized {
            if fields.contains_key("scope") {
                fields = Map::from_iter([("result".into(), Value::Object(fields))]);
            }
            fields.insert(
                "scope".into(),
                self.summary(projection.marked, incomplete_edges),
            );
        }
        if let Some(overlay) = &self.overlay {
            fields.insert(
                worktree_overlay::FIELD.into(),
                overlay.reply(handler).await?,
            );
        }
        check_explore_budget(&fields)?;
        if let Some(limit) = self.trace_byte_limit {
            account_report(&mut fields, limit)?;
        }
        let text = scoped_reply_text(
            output,
            result.primary_text().unwrap_or_default(),
            &fields,
            &projection.local_files,
        )?;
        let projected = ToolResult::text(text).with_structured_content(fields);
        if projection.marked == 0 {
            return Ok(projected.with_additional_text_from(&result));
        }
        // Untyped secondary prose has no file provenance. Reconstruct the known
        // path-mapping diagnostic from the projected fields when it was emitted.
        if let Some(warning) = mapped_paths::PathMappingWarning::from_result(&projected) {
            let text = warning.text();
            if result.additional_text().any(|block| block == text) {
                return Ok(projected.with_additional_text(text));
            }
        }
        Ok(projected)
    }
}

// Markdown replies list the changed files to read locally and end with the scope summary.
fn scoped_reply_text(
    output: Option<mapped_paths::Output>,
    original: &str,
    fields: &Fields,
    local_files: &BTreeSet<String>,
) -> Result<String, ToolError> {
    let markdown = !original.starts_with(['{', '[']);
    let display = if markdown
        && local_files
            .iter()
            .any(|path| path.chars().any(char::is_control))
    {
        let mut display = fields.clone();
        for (key, child) in &mut display {
            escape_display_paths(child, key);
        }
        Some(display)
    } else {
        None
    };
    let mut text = mapped_paths::scoped_text(output, original, display.as_ref().unwrap_or(fields))?;
    if markdown {
        for path in local_files {
            let _ = write!(text, "\n[changed] {}", super::display_path(path));
        }
        text.push('\n');
        text.push_str(&super::reply_summary(fields).ok_or_else(ToolError::internal)?);
    }
    Ok(text)
}

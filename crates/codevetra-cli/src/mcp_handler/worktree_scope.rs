//! Client declarations affect presentation of one query, across local and routed owners.
use super::{
    CodeVetraMcpHandler, ToolCall, ToolDefinition, ToolError, ToolErrorCode, ToolResult,
    safe_error,
    worktree_overlay::{self, Overlay},
};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    sync::Arc,
};

mod projection;

pub(crate) const MAX_SCOPE_BYTES: usize = 32 * 1024;
pub(crate) const MAX_ENTRIES: usize = 2000;
const MAX_PATH_BYTES: usize = 4096;
const MAX_LABEL_BYTES: usize = 200;
const NOTE: &str = "Results marked changed come from the indexed checkout and may differ in your worktree. Read those files locally. Files added only in your worktree are absent from the index. Counts, rankings and absence claims may be incomplete for changed files.";
/// Marking note when the worktree itself is readable and its content is in the same reply.
const OVERLAY_NOTE: &str = "Results marked changed come from the indexed checkout and differ in the linked worktree. worktreeOverlay states which changed files were read live and holds their evidence. Counts, rankings and absence claims may be incomplete for changed files.";
const ABSENCE: &str = " Absence is not proven for changed files.";
const MARKING_INCOMPLETE: &str =
    " Other results can come from changed files too, because not every changed path is marked.";

pub(super) fn supported(name: &str) -> bool {
    matches!(
        name,
        super::ASK_TOOL
            | super::BLAME_TOOL
            | super::CHANGED_SINCE_TOOL
            | super::CONTEXT_TOOL
            | super::COMPARE_TO_REF_TOOL
            | super::DIGEST_TOOL
            | super::EXPLORE_TOOL
            | super::FIND_TOOL
            | super::NODE_TOOL
            | super::FILES_TOOL
            | super::ENTRY_POINTS_TOOL
            | super::AT_RANGE_TOOL
            | super::NAVIGATE_TOOL
            | super::GRAPH_TOOL
            | super::AFFECTED_TOOL
            | super::TESTS_FOR_TOOL
            | super::BIOMARKERS_TOOL
            | super::NUMERICAL_TOOL
            | super::COVERAGE_TOOL
            | super::DEAD_CODE_TOOL
            | super::DEPS_TOOL
            | super::HOTSPOTS_TOOL
            | super::HISTORY_TOOL
            | super::IMPORTS_TOOL
            | super::PROPOSE_RENAME_TOOL
            | super::SUMMARIES_TOOL
            | super::TRACE_TO_CULPRITS_TOOL
            | super::VERIFY_TOOL
            | super::REVIEW_TOOL
    )
}

pub(super) fn schema(name: &str, properties: &mut Value) {
    if supported(name) {
        properties["scope"] = json!({
            "type":"object","additionalProperties":false,"required":["changedPaths"],
            "properties":{
                "changedPaths":{"type":"array","maxItems":MAX_ENTRIES,"items":{"type":"string","minLength":1,"maxLength":MAX_PATH_BYTES}},
                "label":{"type":"string","maxLength":MAX_LABEL_BYTES}
            },
            "description":"Paths relative to the indexed project root, with Git's case and Unicode spelling. A trailing / covers descendants. 32 KiB compact JSON. Path and label limits use UTF-8 bytes. Read marked files locally."
        });
    }
}

pub(super) fn summary_schema() -> Value {
    json!({"type":"object","properties":{"label":{"type":"string","maxLength":MAX_LABEL_BYTES},
        "changedPathCount":{"type":"integer","minimum":0,"maximum":MAX_ENTRIES},
        "markedItemCount":{"type":"integer","minimum":0},
        "edgeMarkingIncomplete":{"type":"boolean","description":"True when the bounded endpoint lookup left relationships unchecked."},
        "markingIncomplete":{"type":"boolean","description":"True when a linked worktree has changed files that are not marked."},"note":{"type":"string"}},
        "required":["changedPathCount","markedItemCount","note"]})
}

pub(crate) fn invalid(reason: &'static str) -> ToolError {
    safe_error(
        ToolErrorCode::ScopeInvalid,
        format!("scope_invalid: {reason}"),
    )
}

/// Count the compact wire encoding, including escaped strings, before deduplication.
/// Stop the serializer at the bound without allocating a second copy of the input.
fn encoded_bytes(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(io::ErrorKind::InvalidInput)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(limit - budget.0)
}

#[derive(Default)]
struct PrefixNode {
    children: HashMap<Box<str>, usize>,
    descendants: bool,
}

/// Flat component trie avoids both repeated hashing of overlapping path prefixes and
/// recursive drop for a deeply nested (but valid) declaration.
#[derive(Default)]
struct ChangedPaths {
    exact: HashSet<String>,
    prefixes: Vec<PrefixNode>,
    prefix_count: usize,
}

impl ChangedPaths {
    fn insert(&mut self, path: String) {
        if let Some(directory) = path.strip_suffix('/') {
            let node = self.directory_node(directory);
            if !self.prefixes[node].descendants {
                self.prefixes[node].descendants = true;
                self.prefix_count += 1;
            }
        } else {
            // Record ancestors as well, so testing a cached directory summary
            // against changed files costs only one walk down its own path.
            if let Some((directory, _)) = path.rsplit_once('/') {
                self.directory_node(directory);
            }
            self.exact.insert(path);
        }
    }

    fn directory_node(&mut self, directory: &str) -> usize {
        if self.prefixes.is_empty() {
            self.prefixes.push(PrefixNode::default());
        }
        let mut node = 0;
        for part in directory.split('/') {
            node = if let Some(&child) = self.prefixes[node].children.get(part) {
                child
            } else {
                let child = self.prefixes.len();
                self.prefixes.push(PrefixNode::default());
                self.prefixes[node].children.insert(part.into(), child);
                child
            };
        }
        node
    }

    fn intersects_directory(&self, directory: &str) -> bool {
        if matches!(directory, "" | ".") {
            return self.len() != 0;
        }
        let Some(mut node) = self.prefixes.first() else {
            return false;
        };
        for component in directory.trim_end_matches('/').split('/') {
            let Some(&child) = node.children.get(component) else {
                return false;
            };
            node = &self.prefixes[child];
            if node.descendants {
                return true;
            }
        }
        true
    }

    fn matches(&self, path: &str) -> bool {
        if self.exact.contains(path) {
            return true;
        }
        let Some(mut node) = self.prefixes.first() else {
            return false;
        };
        let mut suffix = path;
        while let Some((directory, rest)) = suffix.split_once('/') {
            let Some(&child) = node.children.get(directory) else {
                return false;
            };
            node = &self.prefixes[child];
            if node.descendants && !rest.is_empty() {
                return true;
            }
            suffix = rest;
        }
        false
    }

    fn len(&self) -> usize {
        self.exact.len() + self.prefix_count
    }

    /// The declared entries, with a trailing slash for a directory.
    fn entries(&self) -> BTreeSet<String> {
        let mut entries = self.exact.iter().cloned().collect::<BTreeSet<_>>();
        let mut pending = vec![(0, String::new())];
        while let Some((index, prefix)) = pending.pop() {
            let Some(node) = self.prefixes.get(index) else {
                continue;
            };
            if node.descendants {
                entries.insert(prefix.clone());
            }
            pending.extend(
                node.children
                    .iter()
                    .map(|(name, child)| (*child, format!("{prefix}{name}/"))),
            );
        }
        entries
    }
}

pub(super) struct Scope {
    label: Option<String>,
    /// Paths whose results are marked as changed.
    paths: Arc<ChangedPaths>,
    /// The part of `paths` that the caller sent. Only these say which files it means.
    declared: Arc<ChangedPaths>,
    /// Whether a linked worktree has changed files that `paths` does not hold.
    marking_incomplete: bool,
    trace_byte_limit: Option<u64>,
    /// Report the declaration's own summary next to the marked rows.
    summarized: bool,
    /// Live content of the linked worktree this request is about.
    overlay: Option<Arc<Overlay>>,
}

// Compact field masks can discard the sole file identity before the shared output
// projection sees a row. Retain that location only on a changed row. This binding
// follows the dispatched future, including an explicitly routed project.
tokio::task_local! { static ACTIVE: Arc<Scope>; }

const COMPACT_ENDPOINTS: &str = "_worktreeReferenceEndpoints";

/// Compact presentation discards reference IDs before it emits its list. Keep
/// them only until the shared projector can identify the endpoints of this row.
pub(super) fn keep_reference_endpoints(row: &mut Value, item: &codevetra_search::EvidenceItem) {
    if let Some(reference) = item.reference()
        && ACTIVE
            .try_with(|scope| scope.paths.len() != 0)
            .unwrap_or(false)
    {
        row["reference"][COMPACT_ENDPOINTS] =
            json!([reference.owner_symbol_id(), reference.target_symbol_id()]);
    }
}

pub(super) fn hidden_path_changed(path: &str) -> bool {
    ACTIVE
        .try_with(|scope| scope.paths.matches(path))
        .unwrap_or(false)
}

pub(super) fn active() -> Option<Arc<Scope>> {
    ACTIVE.try_with(Arc::clone).ok()
}

/// Whether this exact call returns indexed evidence that can differ in a worktree.
pub(super) fn accepts(definitions: &[ToolDefinition], call: &ToolCall) -> bool {
    supported(&call.name)
        && super::read_only_call_allowed(definitions, call)
        && !(call.name == super::ASK_TOOL
            && call.arguments.get("mode").and_then(Value::as_str) == Some("local_chat"))
}

pub(super) fn take(
    call: &mut ToolCall,
    definitions: &[ToolDefinition],
) -> Result<Option<Scope>, ToolError> {
    let Some(value) = call.arguments.remove("scope") else {
        return Ok(None);
    };
    if !accepts(definitions, call) {
        return Err(invalid("this operation does not accept a worktree scope"));
    }
    let mut scope = Scope::parse(value)?;
    scope.trace_byte_limit = trace_byte_limit(call);
    Ok(Some(scope))
}

fn trace_byte_limit(call: &ToolCall) -> Option<u64> {
    // The trace handler owns argument validation. Only a successful report reaches accounting.
    (call.name == super::NAVIGATE_TOOL
        && call.arguments.get("operation").and_then(Value::as_str) == Some("trace"))
    .then(|| {
        call.arguments
            .get("maxBytes")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(super::position_tools::DEFAULT_TRACE_BYTES))
    })
}

/// Whether the handler reads the linked worktree itself instead of indexed rows.
fn reads_the_worktree(name: &str) -> bool {
    matches!(name, super::STATUS_TOOL | super::COMPARE_TO_REF_TOOL)
}

/// Whether this request answers for a linked worktree whose changes are live evidence.
pub(super) fn overlay_active() -> bool {
    ACTIVE
        .try_with(|scope| scope.overlay.is_some())
        .unwrap_or(false)
}

fn valid_path(path: &str) -> bool {
    let drive = matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    if path.is_empty()
        || path.len() > MAX_PATH_BYTES
        || drive
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return false;
    }
    path.strip_suffix('/')
        .unwrap_or(path)
        .split('/')
        .all(|part| !matches!(part, "" | "." | ".."))
}

pub(crate) fn validate(value: &Value) -> Result<(), ToolError> {
    if encoded_bytes(value, MAX_SCOPE_BYTES).is_none() {
        return Err(invalid("scope exceeds 32768 encoded bytes"));
    }
    let fields = value
        .as_object()
        .ok_or_else(|| invalid("scope must be an object"))?;
    let entries = fields
        .get("changedPaths")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("changedPaths must be a path array"))?;
    if entries.len() > MAX_ENTRIES {
        return Err(invalid("changedPaths exceeds 2000 entries"));
    }
    if fields
        .get("label")
        .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > MAX_LABEL_BYTES))
    {
        return Err(invalid("label must be a string of at most 200 UTF-8 bytes"));
    }
    if fields
        .keys()
        .any(|k| !matches!(k.as_str(), "label" | "changedPaths"))
    {
        return Err(invalid("unknown scope field"));
    }
    if !entries.iter().all(|v| v.as_str().is_some_and(valid_path)) {
        return Err(invalid("invalid project-relative path in changedPaths"));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Declaration {
    label: Option<String>,
    changed_paths: Vec<String>,
}

impl Scope {
    /// Whether the caller named this path. Paths derived from a worktree never count,
    /// because they include files that the worktree deleted.
    pub(super) fn declares(&self, path: &codevetra_domain::NormalizedPath) -> bool {
        self.declared.matches(path.as_str())
    }

    fn parse(value: Value) -> Result<Self, ToolError> {
        validate(&value)?;
        let input: Declaration =
            serde_json::from_value(value).map_err(|_| invalid("invalid scope declaration"))?;
        let mut paths = ChangedPaths::default();
        for path in input.changed_paths {
            paths.insert(path);
        }
        let paths = Arc::new(paths);
        Ok(Self {
            label: input.label,
            declared: Arc::clone(&paths),
            paths,
            marking_incomplete: false,
            trace_byte_limit: None,
            summarized: true,
            overlay: None,
        })
    }

    /// Scope of a linked worktree, joined with the client's own declaration if it sent one.
    pub(super) fn for_overlay(
        call: &ToolCall,
        overlay: Arc<Overlay>,
        declared: Option<&Self>,
    ) -> Self {
        let derived = !reads_the_worktree(&call.name);
        let mut entries = declared.map_or_else(BTreeSet::new, |scope| scope.declared.entries());
        let mut marking_incomplete = false;
        if derived {
            let differing = overlay.differing_paths().map(str::to_owned).collect();
            let (differing, fits) = within_entry_limit(differing, MAX_ENTRIES - entries.len());
            marking_incomplete = !(fits && overlay.names_every_difference());
            entries.extend(differing);
        }
        let mut paths = ChangedPaths::default();
        for entry in entries {
            paths.insert(entry);
        }
        Self {
            label: declared.and_then(|scope| scope.label.clone()),
            paths: Arc::new(paths),
            declared: declared.map_or_else(Arc::default, |scope| Arc::clone(&scope.declared)),
            marking_incomplete,
            trace_byte_limit: trace_byte_limit(call),
            summarized: derived || declared.is_some(),
            overlay: Some(overlay),
        }
    }

    pub(super) async fn run(
        self,
        operation: impl Future<Output = Result<ToolResult, ToolError>>,
    ) -> Result<ToolResult, ToolError> {
        ACTIVE.scope(Arc::new(self), operation).await
    }

    /// Let the worktree answer a lookup whose subject the index does not hold.
    pub(super) async fn recover(
        &self,
        handler: &CodeVetraMcpHandler,
        error: ToolError,
    ) -> Result<ToolResult, ToolError> {
        match &self.overlay {
            Some(overlay) => overlay.recover(handler, error).await,
            None => Err(error),
        }
    }

    fn summary(&self, marked: usize, incomplete_edges: bool) -> Value {
        let mut note = self.note();
        let mut summary = json!({"changedPathCount":self.paths.len(),"markedItemCount":marked});
        if incomplete_edges {
            summary["edgeMarkingIncomplete"] = json!(true);
            note.push_str(
                " Edge marking is incomplete because the endpoint lookup limit was reached.",
            );
        }
        if self.marking_incomplete {
            summary["markingIncomplete"] = json!(true);
            note.push_str(MARKING_INCOMPLETE);
        }
        summary["note"] = Value::String(note);
        if let Some(label) = &self.label {
            summary["label"] = json!(label);
        }
        summary
    }

    fn note(&self) -> String {
        let note = if self.overlay.is_some() {
            OVERLAY_NOTE
        } else {
            NOTE
        };
        if self.paths.len() == 0 {
            note.into()
        } else {
            format!("{note}{ABSENCE}")
        }
    }
}

/// Replace the deepest entries by their parent directory until `limit` holds. Marking
/// then covers more files than changed, but never fewer. Entries at the project root
/// have no parent, so the surplus is dropped and the second value is false.
fn within_entry_limit(mut entries: BTreeSet<String>, limit: usize) -> (BTreeSet<String>, bool) {
    while entries.len() > limit {
        let depth = |entry: &str| entry.trim_end_matches('/').matches('/').count();
        let Some(deepest) = entries
            .iter()
            .map(|entry| depth(entry))
            .max()
            .filter(|deepest| *deepest > 0)
        else {
            return (entries.into_iter().take(limit).collect(), false);
        };
        entries = entries
            .into_iter()
            .map(|entry| {
                let path = entry.trim_end_matches('/');
                match path.rsplit_once('/') {
                    Some((parent, _)) if depth(&entry) == deepest => format!("{parent}/"),
                    _ => entry,
                }
            })
            .collect();
    }
    (entries, true)
}

pub(crate) fn display_path(path: &str) -> std::borrow::Cow<'_, str> {
    if path.chars().any(char::is_control) {
        std::borrow::Cow::Owned(path.escape_debug().to_string())
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

pub(crate) fn text_mark(row: &Value) -> &'static str {
    if row.get("scope").and_then(Value::as_str) == Some("changed") {
        " [changed]"
    } else {
        ""
    }
}

/// Scope and worktree summaries for a reply that is not rendered as JSON.
pub(crate) fn reply_summary(fields: &Map<String, Value>) -> Option<String> {
    let summaries = [
        fields.get("scope").and_then(summary_text),
        worktree_overlay::reply_text(fields),
    ];
    let text = summaries.into_iter().flatten().collect::<Vec<_>>();
    (!text.is_empty()).then(|| text.join("\n"))
}

fn summary_text(summary: &Value) -> Option<String> {
    let label = summary
        .get("label")
        .and_then(Value::as_str)
        .map_or_else(String::new, |s| format!(" {s:?}"));
    Some(format!(
        "Worktree scope{label} ({} declared, {} marked). {}",
        summary.get("changedPathCount")?.as_u64()?,
        summary.get("markedItemCount")?.as_u64()?,
        summary.get("note")?.as_str()?
    ))
}

#[cfg(test)]
mod tests;

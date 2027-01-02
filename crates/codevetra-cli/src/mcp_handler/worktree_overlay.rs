//! Answer for a linked Git worktree from the index of its main checkout.
//!
//! The index stays read-only. Files the worktree changed are marked through the
//! worktree scope, and their live content is added as separately labelled evidence.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use codevetra_agent::{
    ProjectRuntime, WorktreeFileState, WorktreeOverlay, WorktreeOverlayError,
    WorktreeOverlayLimits, WorktreeOverlayState,
};
use codevetra_config::{LinkedWorktree, ProjectPathMap, linked_worktree_of};
use codevetra_db::{CurrentGenerationRecord, StorageError};
use codevetra_domain::NormalizedPath;
use codevetra_mcp::{
    BoxShutdownFuture, BoxToolFuture, ToolCall, ToolCallContext, ToolDefinition, ToolError,
    ToolErrorCode, ToolHandler, ToolResult,
};
use serde_json::{Map, Value, json};

use super::{
    CodeVetraMcpHandler, DispatchRequest, STATUS_TOOL, internal_error, invalid_arguments,
    json_result, project_error, review_error, safe_error,
    worktree_scope::{self, Scope},
};

mod affected_tests;
mod evidence;
mod query;
mod resolution;

use evidence::{Evidence, Parsed};
use query::Query;

/// Tool argument naming the linked worktree; the CLI spells it `--overlay-path`.
pub(crate) const ARGUMENT: &str = "overlayPath";
/// Reply field that carries provenance, file freshness and overlay evidence.
pub(crate) const FIELD: &str = "worktreeOverlay";

const AFFECTED_TESTS: &str = "affectedTests";
const MAXIMUM_PATH_BYTES: usize = 4_096;
/// Reading the worktree takes at most one part in this many of the caller's remaining
/// time. The rest is left for the indexed answer.
const REQUEST_TIME_SHARE: u32 = 2;
/// Changed files listed in one reply; the counts always cover all of them.
const MAXIMUM_LISTED_FILES: usize = 50;
const LIVE_NOTE: &str = "Evidence marked overlay was read from the linked worktree for this request. All other evidence comes from the index of the main checkout.";
const SCOPE_ONLY_NOTE: &str = "This request could not read the worktree's changed files within its bounds, so they are only marked. Read them in the worktree. All evidence comes from the index of the main checkout.";
/// Said by replies of tools that have no evidence to overlay.
pub(crate) const UNSUPPORTED_NOTE: &str = "This reply comes from the project of the main checkout. Changes in the linked worktree are not included.";
/// Refusal for a mutation addressed to a worktree without its own index.
pub(crate) const READ_ONLY: &str = "A linked worktree without its own index is read-only. Run this operation on the main checkout.";

/// Whether this exact call can be answered together with a linked worktree.
pub(crate) fn accepts(definitions: &[ToolDefinition], call: &ToolCall) -> bool {
    call.name == STATUS_TOOL || worktree_scope::accepts(definitions, call)
}

pub(super) fn schema(name: &str, properties: &mut Value) {
    if name == STATUS_TOOL || worktree_scope::supported(name) {
        // Repeated in about thirty tool definitions, so only the essentials are here.
        // `take` enforces the length.
        properties[ARGUMENT] = json!({
            "type": "string", "description": "Absolute path of a linked Git worktree."
        });
    }
}

/// Remove and validate the worktree named by this call.
pub(super) async fn take(
    definitions: &[ToolDefinition],
    call: &mut ToolCall,
    paths: &ProjectPathMap,
    project: &Path,
) -> Result<Option<LinkedWorktree>, ToolError> {
    if !call.arguments.contains_key(ARGUMENT) {
        return Ok(None);
    }
    if !accepts(definitions, call) {
        return Err(safe_error(
            ToolErrorCode::InvalidArguments,
            "this operation does not accept overlayPath",
        ));
    }
    let requested = call
        .arguments
        .remove(ARGUMENT)
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|path| !path.is_empty() && path.len() <= MAXIMUM_PATH_BYTES)
        .ok_or_else(invalid_arguments)?;
    let requested = paths
        .to_server(&requested)
        .map_err(|_| invalid_arguments())?;
    let requested = PathBuf::from(requested.as_ref());
    let project = project.to_path_buf();
    // Git's pointer files are read off the async workers.
    let linked = tokio::task::spawn_blocking(move || {
        requested
            .is_absolute()
            .then(|| linked_worktree_of(&project, &requested))
            .flatten()
    })
    .await
    .map_err(|_| ToolError::internal())?;
    linked.map(Some).ok_or_else(|| {
        safe_error(
            ToolErrorCode::InvalidArguments,
            "overlayPath must be an absolute path inside a linked Git worktree of this project",
        )
    })
}

/// One admitted worktree together with what the call asks about.
pub(super) struct Overlay {
    linked: LinkedWorktree,
    changes: Arc<WorktreeOverlay>,
    query: Query,
}

/// Read the worktree's changes and bind them to this call.
/// The returned runtime asks Git about the worktree and everything else about the index.
pub(super) async fn open(
    handler: &CodeVetraMcpHandler,
    linked: LinkedWorktree,
    request: &DispatchRequest,
) -> Result<(Scope, Arc<ProjectRuntime>), ToolError> {
    let remaining = request
        .context
        .deadline()
        .saturating_duration_since(tokio::time::Instant::now());
    let limits = WorktreeOverlayLimits::default();
    let limits = WorktreeOverlayLimits {
        maximum_duration: limits.maximum_duration.min(remaining / REQUEST_TIME_SHARE),
        ..limits
    };
    let changes = handler
        .runtime
        .linked_worktree_overlay(&linked, limits, request.cancellation.clone())
        .await
        .map_err(overlay_error)?;
    let changes = Arc::new(changes);
    let runtime = handler
        .runtime
        .with_change_checkout(&linked, Arc::clone(&changes));
    let overlay = Arc::new(Overlay {
        linked,
        changes,
        query: Query::from_call(&request.call),
    });
    let declared = worktree_scope::active();
    let scope = Scope::for_overlay(&request.call, overlay, declared.as_deref());
    Ok((scope, Arc::new(runtime)))
}

fn overlay_error(error: WorktreeOverlayError) -> ToolError {
    match error {
        WorktreeOverlayError::Git(error) => review_error(error),
        WorktreeOverlayError::SourcePolicy(error) => project_error(&error),
        WorktreeOverlayError::Cancelled => {
            project_error(&codevetra_agent::ProjectError::RequestCancelled)
        }
        WorktreeOverlayError::Index(error) => index_error(error),
        error @ WorktreeOverlayError::Unreadable => {
            safe_error(ToolErrorCode::Unavailable, error.to_string())
        }
    }
}

/// A reply uses one generation, so a newer publication ends it with a retryable conflict.
fn index_error(error: StorageError) -> ToolError {
    match error {
        StorageError::CurrentGenerationChanged | StorageError::GenerationNotFound => {
            generation_changed()
        }
        error => internal_error(error),
    }
}

fn generation_changed() -> ToolError {
    safe_error(
        ToolErrorCode::Conflict,
        "Index generation changed while the linked worktree was compared with it. Repeat the query.",
    )
}

/// Why a file that the reply does not name can differ from the index as well.
struct Uncertainty {
    reason: &'static str,
    note: &'static str,
}

impl Overlay {
    /// Paths whose indexed content is not what the worktree holds.
    pub(super) fn differing_paths(&self) -> impl Iterator<Item = &str> {
        self.changes
            .files
            .iter()
            .filter(|file| file.state != WorktreeFileState::SameAsIndex)
            .map(|file| file.path.as_str())
            .chain(
                self.changes
                    .checkout_only
                    .iter()
                    .map(codevetra_domain::NormalizedPath::as_str),
            )
    }

    /// Whether [`Self::differing_paths`] names every file that differs from the index.
    pub(super) fn names_every_difference(&self) -> bool {
        self.changes.differences_complete
    }

    fn parsed_files(&self) -> impl Iterator<Item = Parsed<'_>> {
        self.changes
            .files
            .iter()
            .filter_map(|file| Some((file, file.source.as_ref()?)))
    }

    /// Whether the worktree replaced or deleted the indexed declarations of this file.
    fn supersedes(&self, path: &NormalizedPath) -> bool {
        let files = &self.changes.files;
        files
            .binary_search_by(|file| file.path.cmp(path))
            .is_ok_and(|position| {
                matches!(
                    files[position].state,
                    WorktreeFileState::Fresh | WorktreeFileState::Deleted
                )
            })
    }

    fn uncertainty(&self) -> Option<Uncertainty> {
        let (reason, note) = if self.changes.differences_complete {
            return None;
        } else if !self.changes.listed {
            (
                "changes_not_listed",
                "Git did not list the worktree's changes within this request's bounds, so any file can differ from the index.",
            )
        } else if self.changes.indexed_commit.is_none() {
            (
                "indexed_commit_unknown",
                "The index does not record a commit of this repository, so files are compared with the worktree's own commit and other files can differ. Index the main checkout again to record it.",
            )
        } else {
            (
                "checkout_changes_unknown",
                "Not every change of the main checkout is known, so other files can differ from the index as well.",
            )
        };
        Some(Uncertainty { reason, note })
    }

    /// Answer a lookup the index cannot resolve when the worktree may hold its subject.
    pub(super) async fn recover(
        &self,
        handler: &CodeVetraMcpHandler,
        error: ToolError,
    ) -> Result<ToolResult, ToolError> {
        if error.code() != ToolErrorCode::NotFound || !self.may_hold_the_subject(handler).await? {
            return Err(error);
        }
        json_result(&json!({
            "indexed": {"state": "not_found", "message": error.wire_message()}
        }))
    }

    async fn may_hold_the_subject(&self, handler: &CodeVetraMcpHandler) -> Result<bool, ToolError> {
        let changes_a_listed_file = || {
            !self.changes.listed
                || self.changes.files.iter().any(|file| {
                    file.state != WorktreeFileState::SameAsIndex
                        && self.query.lists(file.path.as_str())
                })
        };
        Ok(match &self.query {
            // Unread files leave the absence unproven.
            Query::Symbols { .. } => {
                self.changes.state != WorktreeOverlayState::Live
                    || !Evidence::collect(self, handler).await?.is_empty()
            }
            // A review names no file, so its missing subject is the requested Git ref.
            Query::Files(paths) => !paths.is_empty() && changes_a_listed_file(),
            Query::Tests { .. } => changes_a_listed_file(),
            Query::Unspecific
            | Query::Name { .. }
            | Query::References(_)
            | Query::Content { .. }
            | Query::Words { .. } => false,
        })
    }

    /// The reply field for this call, in the client's path namespace.
    pub(super) async fn reply(&self, handler: &CodeVetraMcpHandler) -> Result<Value, ToolError> {
        let live = self.changes.state == WorktreeOverlayState::Live;
        let mut note = (if live { LIVE_NOTE } else { SCOPE_ONLY_NOTE }).to_owned();
        let mut reply = json!({
            "state": if live { "live" } else { "scope_only" },
            "relation": {
                "kind": "linked_worktree",
                "worktree": client_path(handler, &self.linked.worktree).await?,
                "indexedCheckout": client_path(handler, &self.linked.project).await?,
                "worktreeCommit": self.changes.worktree_commit,
                "indexedCommit": self.changes.indexed_commit,
                "comparedWithCommit": self.changes.base_commit,
            },
            "index": self.changes.index,
            "differencesComplete": self.changes.differences_complete,
            "changedOnlyInCheckoutCount": self.changes.checkout_only.len(),
        });
        self.add_files(&mut reply);
        if !live {
            reply["limit"] = json!(self.changes.state);
        }
        if let Some(uncertainty) = self.uncertainty() {
            reply["uncertainty"] = json!(uncertainty.reason);
            note.push(' ');
            note.push_str(uncertainty.note);
        }
        reply["note"] = json!(note);
        if let Some(evidence) = Evidence::collect(self, handler).await?.into_json() {
            reply["evidence"] = evidence;
        }
        if let Query::Tests { filter, .. } = &self.query {
            reply[AFFECTED_TESTS] = affected_tests::collect(self, filter.as_deref())?;
        }
        self.require_compared_generation(handler).await?;
        Ok(reply)
    }

    fn add_files(&self, reply: &mut Value) {
        let mut counts = Map::new();
        for file in &self.changes.files {
            let state = json!(file.state);
            let state = state.as_str().unwrap_or_default();
            let count = counts.get(state).and_then(Value::as_u64).unwrap_or(0);
            counts.insert(state.to_owned(), json!(count + 1));
        }
        reply["changedFileCounts"] = Value::Object(counts);
        let listed = self
            .changes
            .files
            .iter()
            .filter(|file| self.query.lists(file.path.as_str()))
            .collect::<Vec<_>>();
        reply["filesTruncated"] = json!(listed.len() > MAXIMUM_LISTED_FILES);
        reply["files"] = listed
            .iter()
            .take(MAXIMUM_LISTED_FILES)
            .map(|file| {
                json!({
                    "path": file.path,
                    "change": file.change,
                    "state": file.state,
                    "contentHash": file.content_hash,
                })
            })
            .collect();
    }

    /// The indexed part of the reply was read after the comparison. It belongs to the
    /// same generation only if that one is still current.
    async fn require_compared_generation(
        &self,
        handler: &CodeVetraMcpHandler,
    ) -> Result<(), ToolError> {
        let database = handler.runtime.database();
        let current = database
            .current_generation_record(database.project_id())
            .await
            .map_err(index_error)?;
        let current = current.as_ref().map(CurrentGenerationRecord::generation_id);
        let compared = self
            .changes
            .index
            .as_ref()
            .map(|index| &index.generation_id);
        if current == compared {
            Ok(())
        } else {
            Err(generation_changed())
        }
    }
}

async fn client_path(handler: &CodeVetraMcpHandler, path: &Path) -> Result<String, ToolError> {
    let path = path.to_string_lossy();
    handler
        .project_cache
        .path_map()
        .await?
        .to_client(&path)
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| invalid_arguments())
}

/// Text for replies that are not rendered as JSON.
pub(crate) fn reply_text(fields: &Map<String, Value>) -> Option<String> {
    let reply = fields.get(FIELD)?;
    let relation = reply.get("relation")?;
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned()
    };
    let index = reply.get("index").unwrap_or(&Value::Null);
    let mut lines = vec![format!(
        "Linked worktree {} at {}. Index of {} at generation {} (source revision {}).",
        text(relation, "worktree"),
        text(relation, "worktreeCommit"),
        text(relation, "indexedCheckout"),
        text(index, "generationId"),
        text(index, "sourceRevision"),
    )];
    lines.extend(
        reply
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|file| {
                format!(
                    "[{}] {}",
                    text(file, "state"),
                    worktree_scope::display_path(&text(file, "path"))
                )
            }),
    );
    if let Some(evidence) = reply.get("evidence") {
        lines.extend(evidence::text_lines(evidence));
    }
    if let Some(tests) = reply.get(AFFECTED_TESTS) {
        lines.extend(affected_tests::text_lines(tests));
    }
    lines.push(text(reply, "note"));
    Some(lines.join("\n"))
}

/// The worktree a client works in, as that client spells its path.
#[derive(Debug)]
pub(super) struct ClientWorktree(String);

impl ClientWorktree {
    pub(super) fn mapped(worktree: &Path, paths: &ProjectPathMap) -> Result<Self, ToolError> {
        let path = worktree.to_str().ok_or_else(invalid_arguments)?;
        paths
            .to_client(path)
            .map(|path| Self(path.into_owned()))
            .map_err(|_| invalid_arguments())
    }

    /// Point a read-only call at this worktree.
    /// Returns whether the reply needs [`UNSUPPORTED_NOTE`].
    pub(super) fn apply(
        &self,
        definitions: &[ToolDefinition],
        call: &mut ToolCall,
    ) -> Result<bool, ToolError> {
        if call.arguments.contains_key(ARGUMENT) {
            return Ok(false);
        }
        if !super::read_only_call_allowed(definitions, call) {
            return Err(safe_error(ToolErrorCode::InvalidArguments, READ_ONLY));
        }
        let accepted = accepts(definitions, call);
        if accepted {
            call.arguments
                .insert(ARGUMENT.to_owned(), Value::String(self.0.clone()));
        }
        Ok(!accepted)
    }
}

/// Tools of an MCP client whose server was started in a linked worktree.
/// A call that names no project is about that worktree.
pub(crate) struct WorktreeTools {
    inner: Arc<dyn ToolHandler>,
    definitions: Vec<ToolDefinition>,
    worktree: ClientWorktree,
}

impl WorktreeTools {
    pub(crate) fn new(inner: Arc<dyn ToolHandler>, worktree: &Path) -> Result<Self, String> {
        let worktree = worktree
            .to_str()
            .ok_or("linked worktree path is not valid UTF-8")?;
        Ok(Self {
            definitions: inner.tools(),
            inner,
            worktree: ClientWorktree(worktree.to_owned()),
        })
    }
}

impl ToolHandler for WorktreeTools {
    fn tools(&self) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }

    fn drain_cancelled_calls(&self) -> bool {
        self.inner.drain_cancelled_calls()
    }

    fn call(&self, mut call: ToolCall, context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            let unsupported = !call.arguments.contains_key("projectPath")
                && self.worktree.apply(&self.definitions, &mut call)?;
            let result = self.inner.call(call, context).await?;
            Ok(if unsupported {
                result.with_additional_text(UNSUPPORTED_NOTE.to_owned())
            } else {
                result
            })
        })
    }

    fn shutdown(&self) -> BoxShutdownFuture<'_> {
        self.inner.shutdown()
    }
}

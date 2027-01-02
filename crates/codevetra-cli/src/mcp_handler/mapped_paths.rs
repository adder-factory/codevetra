//! Translate checkout locations at MCP admission and presentation. Graph identities,
//! source text, queries, macro recipes and arbitrary operator data keep their original bytes.
use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

use codevetra_config::ProjectPathMap;
use codevetra_mcp::{ToolCall, ToolCallContext, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use super::{
    ADMIN_TOOL, AT_RANGE_TOOL, BIOMARKERS_TOOL, FILES_TOOL, FIND_TOOL, HOST_TOOL, NAVIGATE_TOOL,
    NOTE_TOOL, PLAYBOOK_TOOL, ProjectRouting, ProjectRuntimeCache, RANGE_MAXIMUM_INPUTS,
    SESSION_TOOL, STATUS_TOOL, VERIFY_TOOL, invalid_arguments, project_socket_scope_error,
};

#[derive(Clone, serde::Serialize)]
pub(super) struct PathMappingWarning {
    state: &'static str,
    reason: String,
}

impl PathMappingWarning {
    fn unavailable(reason: &str) -> Self {
        Self {
            state: "unavailable",
            reason: reason.to_owned(),
        }
    }

    pub(super) fn from_result(result: &ToolResult) -> Option<Self> {
        let mapping = result.structured_content()?.get("pathMapping")?;
        let reason = mapping.get("reason")?.as_str()?;
        (mapping.get("state")?.as_str()? == "unavailable"
            && reason.len() <= ToolError::MAXIMUM_SAFE_MESSAGE_BYTES)
            .then(|| Self::unavailable(reason))
    }

    pub(super) fn text(&self) -> String {
        format!(
            "pathMapping unavailable. {}. Absolute paths use the server namespace.",
            self.reason
        )
    }
}

/// The text renderer for the tool's structured evidence. Notes and session
/// recipes are opaque author data. Nested macro steps project their own result.
#[derive(Clone, Copy)]
pub(super) enum Output {
    Json,
    Diagnostic,
    Verify,
    Files { low_tokens: bool },
    Biomarkers { low_tokens: bool },
}

impl Output {
    pub(super) fn for_call(call: &ToolCall) -> Option<Self> {
        let low_tokens = call
            .arguments
            .get("lowTokens")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match call.name.as_str() {
            NOTE_TOOL | SESSION_TOOL | PLAYBOOK_TOOL => None,
            // Trace renders spans from typed, project-relative symbol paths.
            NAVIGATE_TOOL
                if call.arguments.get("operation").and_then(Value::as_str) == Some("trace") =>
            {
                None
            }
            STATUS_TOOL => Some(Self::Diagnostic),
            ADMIN_TOOL
                if call.arguments.get("action").and_then(Value::as_str) == Some("doctor") =>
            {
                Some(Self::Diagnostic)
            }
            FILES_TOOL => Some(Self::Files { low_tokens }),
            BIOMARKERS_TOOL => Some(Self::Biomarkers { low_tokens }),
            VERIFY_TOOL => Some(Self::Verify),
            _ => Some(Self::Json),
        }
    }

    pub(super) async fn present(
        self,
        mut result: ToolResult,
        cache: &ProjectRuntimeCache,
    ) -> Result<ToolResult, ToolError> {
        if result.is_error() {
            return Ok(result);
        }
        let shape = TextShape::of(result.primary_text().unwrap_or_default());
        let Some(fields) = result.structured_content_mut() else {
            return Ok(result);
        };
        // A pathless operation needs no config I/O unless it reports config
        // health or actually returns an absolute checkout location.
        if cache.path_map.get().is_none()
            && !matches!(self, Self::Diagnostic)
            && !project_fields(None, fields)?
        {
            return Ok(result);
        }
        match cache.path_map().await {
            Ok(map) if !map.is_empty() => {
                if !project_fields(Some(map), fields)? {
                    return Ok(result);
                }
            }
            Err(error) => {
                let warning = PathMappingWarning::unavailable(error.wire_message());
                fields.insert("pathMapping".to_owned(), json!(warning));
                if !matches!(self, Self::Diagnostic) {
                    return Ok(result.with_additional_text(warning.text()));
                }
            }
            _ => return Ok(result),
        }
        let fields = std::mem::take(fields);
        let text = self.render(shape, &fields)?;
        Ok(ToolResult::text(text).with_structured_content(fields))
    }

    /// Re-render the projected fields in the shape of the original primary text.
    fn render(self, shape: TextShape, fields: &Map<String, Value>) -> Result<String, ToolError> {
        if shape.array {
            return render_json(&fields["result"], shape.compact);
        }
        if shape.json {
            return render_json(fields, shape.compact);
        }
        match self {
            Self::Files { low_tokens } => Ok(super::render_files_markdown(
                &fields["evidence"],
                low_tokens,
            )),
            Self::Biomarkers { low_tokens } => Ok(super::render_biomarker_markdown(
                &fields["evidence"],
                low_tokens,
            )),
            Self::Verify => Ok(super::render_verification_markdown(&Value::Object(
                fields.clone(),
            ))),
            Self::Json | Self::Diagnostic => Err(ToolError::internal()),
        }
    }
}

/// The serialization a tool chose for its primary text: a JSON array renders the
/// `result` field, a JSON object renders every field, and other text is Markdown.
#[derive(Clone, Copy)]
struct TextShape {
    json: bool,
    array: bool,
    compact: bool,
}

impl TextShape {
    fn of(text: &str) -> Self {
        let array = text.starts_with('[');
        let json = text.starts_with('{') || array;
        let compact = json && !text.starts_with("{\n") && !text.starts_with("[\n");
        Self {
            json,
            array,
            compact,
        }
    }
}

/// Re-render scoped evidence in the primary block's original format. An array
/// needs the result envelope so its scope summary also reaches text-only clients.
pub(super) fn scoped_text(
    output: Option<Output>,
    original: &str,
    fields: &Map<String, Value>,
) -> Result<String, ToolError> {
    let shape = TextShape::of(original);
    if shape.json {
        return render_json(fields, shape.compact);
    }
    match output {
        Some(output) => output.render(shape, fields),
        // A static trace's Markdown summary contains only typed locations and step kinds.
        None => Ok(original.to_owned()),
    }
}

fn render_json(value: &impl serde::Serialize, compact: bool) -> Result<String, ToolError> {
    if compact {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    }
    .map_err(|_| ToolError::internal())
}

fn project_fields(
    map: Option<&ProjectPathMap>,
    fields: &mut Map<String, Value>,
) -> Result<bool, ToolError> {
    let scip_report = fields.contains_key("overlay")
        || (fields.contains_key("generationId") && fields.contains_key("stats"));
    let mut changed = false;
    for (key, value) in fields {
        if matches!(key.as_str(), "metadata" | "arguments" | "args") {
            continue;
        }
        let path = match key.as_str() {
            "path" | "root" | "projectPath" | "file" | "files" | "directory" | "dirPath"
            | "dir" | "reportPath" | "pathFilter" | "logPath" | "configPath" | "oldPath"
            | "newPath" | "indexedPath" | "changedFile" | "old_path" | "new_path"
            | "indexed_path" | "changed_file" | "inputFiles" | "changedFiles"
            | "unmatchedFiles" | "unmatchedInputs" | "overlay" => true,
            "output" | "input" | "out" | "in" => scip_report,
            // Local model presets use the on-disk GGUF filename as the model.
            "model" | "modelName" | "model_name" => value
                .as_str()
                .and_then(|s| Path::new(s).extension())
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf")),
            _ => false,
        };
        changed |= project_value(map, value, path)?;
    }
    Ok(changed)
}

fn project_value(
    map: Option<&ProjectPathMap>,
    value: &mut Value,
    path: bool,
) -> Result<bool, ToolError> {
    match value {
        Value::String(raw) if path && (raw.starts_with('/') || Path::new(raw).is_absolute()) => {
            let Some(map) = map else {
                return Ok(true);
            };
            if let Cow::Owned(client) = map.to_client(raw).map_err(|_| invalid_arguments())? {
                *raw = client;
                return Ok(true);
            }
            Ok(false)
        }
        Value::Object(fields) => project_fields(map, fields),
        Value::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= project_value(map, item, path)?;
            }
            Ok(changed)
        }
        _ => Ok(false),
    }
}

/// Project selection and file-surface directories translate at their typed consumers:
/// the former chooses the root, and a directory equal to that root means no filter.
#[derive(Clone, Copy)]
enum PathArgument {
    Server,
    File,
    Relative,
    AtConsumer,
}

impl PathArgument {
    fn needs_confinement(self, raw: &str) -> bool {
        matches!(self, Self::Server) || ProjectPathMap::is_absolute_input(raw)
    }
}

fn visit_arguments(
    call: &mut ToolCall,
    mut visit: impl FnMut(PathArgument, &mut Value) -> Result<(), ToolError>,
) -> Result<(), ToolError> {
    let path_query =
        call.name == FIND_TOOL && call.arguments.get("by").and_then(Value::as_str) == Some("path");
    let scip_action = call.name == ADMIN_TOOL
        && matches!(
            call.arguments.get("action").and_then(Value::as_str),
            Some("scip-import" | "scip-export")
        );
    for (key, value) in &mut call.arguments {
        match key.as_str() {
            "projectPath" | super::worktree_overlay::ARGUMENT => {
                visit(PathArgument::AtConsumer, value)?;
            }
            "dir" | "dirPath" if call.name == FILES_TOOL => visit(PathArgument::AtConsumer, value)?,
            "reportPath" => visit(PathArgument::Server, value)?,
            "dir" if call.name == ADMIN_TOOL => visit(PathArgument::Server, value)?,
            "path" if matches!(call.name.as_str(), HOST_TOOL | ADMIN_TOOL) => {
                visit(PathArgument::Server, value)?;
            }
            "file" if call.name == FILES_TOOL => visit(PathArgument::File, value)?,
            "file" | "path" | "exactPath" | "filePrefix" | "pathFilter" | "excludeFile" => {
                visit(PathArgument::Relative, value)?;
            }
            "query" if path_query => visit(PathArgument::Relative, value)?,
            "in" | "out" if scip_action => visit(PathArgument::Relative, value)?,
            "ranges" if call.name == AT_RANGE_TOOL => {
                visit_relative_items(value, RANGE_MAXIMUM_INPUTS, Some("file"), &mut visit)?;
            }
            "files" => visit_relative_items(
                value,
                usize::from(super::REVIEW_MAXIMUM_FILES),
                None,
                &mut visit,
            )?,
            _ => {}
        }
    }
    Ok(())
}

/// Visit each relative path in a bounded array argument: the item itself, or its
/// `field` member when present. A non-array value carries no path.
fn visit_relative_items(
    value: &mut Value,
    maximum: usize,
    field: Option<&str>,
    visit: &mut impl FnMut(PathArgument, &mut Value) -> Result<(), ToolError>,
) -> Result<(), ToolError> {
    let Some(items) = value.as_array_mut() else {
        return Ok(());
    };
    if items.len() > maximum {
        return Err(invalid_arguments());
    }
    for item in items {
        let path = match field {
            Some(field) => item.get_mut(field),
            None => Some(item),
        };
        if let Some(path) = path {
            visit(PathArgument::Relative, path)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct InputPaths {
    pub absolute: bool,
    check_socket: bool,
}

pub(super) fn input_paths(call: &mut ToolCall) -> Result<InputPaths, ToolError> {
    let mut paths = InputPaths {
        absolute: false,
        check_socket: false,
    };
    visit_arguments(call, |kind, value| {
        if let Some(raw) = value.as_str() {
            paths.absolute |= ProjectPathMap::is_absolute_input(raw);
            paths.check_socket |= kind.needs_confinement(raw);
        }
        Ok(())
    })?;
    Ok(paths)
}

pub(super) async fn admit_arguments(
    paths: InputPaths,
    map: &ProjectPathMap,
    root: &Path,
    routing: ProjectRouting,
    mut call: ToolCall,
    context: &ToolCallContext,
) -> Result<ToolCall, ToolError> {
    if routing == ProjectRouting::ProjectSocket && paths.check_socket {
        let root = root.to_owned();
        let map = map.clone();
        let context = context.clone();
        return tokio::task::spawn_blocking(move || {
            confine_arguments(&map, &root, &mut call, &context)?;
            Ok(call)
        })
        .await
        .map_err(|_| ToolError::internal())?;
    }
    map_arguments(map, root, &mut call)?;
    Ok(call)
}

fn confine_arguments(
    map: &ProjectPathMap,
    root: &Path,
    call: &mut ToolCall,
    context: &ToolCallContext,
) -> Result<(), ToolError> {
    let action = call.arguments.get("action").and_then(Value::as_str);
    let init = call.name == ADMIN_TOOL && action == Some("init");
    let install_models = call.name == ADMIN_TOOL && action == Some("install-models");
    visit_arguments(call, |kind, value| {
        super::ensure_request_active(context)?;
        if let Some(raw) = value.as_str().filter(|raw| kind.needs_confinement(raw)) {
            let server = map.to_server(raw).map_err(|_| invalid_arguments())?;
            let confined = socket_path(root, &server, install_models, context)?;
            // Preserve init's exact-directory and symlink checks at its consumer.
            if matches!(kind, PathArgument::Server) && !init {
                *value = Value::String(confined.to_str().ok_or_else(invalid_arguments)?.to_owned());
                return Ok(());
            }
        }
        map_argument(map, root, kind, value)
    })
}

/// Resolve the existing prefix, including symlinks, before admitting a target
/// that may be created later. Missing components must descend from that prefix.
fn socket_path(
    root: &Path,
    raw: &str,
    reject_final_link: bool,
    context: &ToolCallContext,
) -> Result<PathBuf, ToolError> {
    let path = root.join(socket_input(raw)?);
    for prefix in path.ancestors() {
        super::ensure_request_active(context)?;
        match prefix.symlink_metadata() {
            Ok(metadata) => {
                if reject_final_link && prefix == path && metadata.file_type().is_symlink() {
                    return Err(invalid_arguments());
                }
                return confined_below_existing(root, &path, prefix);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(project_socket_scope_error()),
        }
    }
    Err(project_socket_scope_error())
}

/// Bound a socket path argument and refuse parent traversal or a client-absolute
/// form that is not absolute on this server.
fn socket_input(raw: &str) -> Result<&Path, ToolError> {
    if raw.trim().is_empty() || raw.len() > super::MAX_PROJECT_PATH_BYTES || raw.contains('\0') {
        return Err(invalid_arguments());
    }
    let path = Path::new(raw);
    if path
        .components()
        .any(|component| component == Component::ParentDir)
        || (ProjectPathMap::is_absolute_input(raw) && !path.is_absolute())
    {
        return Err(project_socket_scope_error());
    }
    Ok(path)
}

/// Canonicalize the existing `prefix` of `path`, require it inside `root`, and
/// append the components that do not exist yet.
fn confined_below_existing(root: &Path, path: &Path, prefix: &Path) -> Result<PathBuf, ToolError> {
    let existing = prefix
        .canonicalize()
        .map_err(|_| project_socket_scope_error())?;
    if !existing.starts_with(root) {
        return Err(project_socket_scope_error());
    }
    let suffix = path
        .strip_prefix(prefix)
        .map_err(|_| project_socket_scope_error())?;
    Ok(if suffix.as_os_str().is_empty() {
        existing
    } else {
        existing.join(suffix)
    })
}

pub(super) fn map_arguments(
    map: &ProjectPathMap,
    root: &Path,
    call: &mut ToolCall,
) -> Result<(), ToolError> {
    if map.is_empty() {
        return Ok(());
    }
    visit_arguments(call, |kind, value| map_argument(map, root, kind, value))
}

fn map_argument(
    map: &ProjectPathMap,
    root: &Path,
    kind: PathArgument,
    value: &mut Value,
) -> Result<(), ToolError> {
    match kind {
        PathArgument::Server | PathArgument::File => translate(map, None, value),
        PathArgument::Relative => translate(map, Some(root), value),
        PathArgument::AtConsumer => Ok(()),
    }
}

fn translate(
    map: &ProjectPathMap,
    root: Option<&Path>,
    value: &mut Value,
) -> Result<(), ToolError> {
    let Value::String(raw) = value else {
        return Ok(());
    };
    if let Cow::Owned(path) = mapped_path(map, root, raw)? {
        *raw = path;
    }
    Ok(())
}

pub(super) fn mapped_path<'a>(
    map: &ProjectPathMap,
    root: Option<&Path>,
    raw: &'a str,
) -> Result<Cow<'a, str>, ToolError> {
    let Cow::Owned(server) = map.to_server(raw).map_err(|_| invalid_arguments())? else {
        return Ok(Cow::Borrowed(raw));
    };
    let path = match root {
        Some(root) => Path::new(&server)
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(invalid_arguments)?
            .to_owned(),
        None => server,
    };
    Ok(Cow::Owned(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[test]
    fn socket_model_destination_rejects_an_in_project_final_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let project = tempfile::tempdir()?;
        let root = project.path().canonicalize()?;
        std::fs::create_dir(root.join("actual"))?;
        std::os::unix::fs::symlink(root.join("actual"), root.join("models"))?;
        let mut call = ToolCall {
            name: ADMIN_TOOL.to_owned(),
            arguments: serde_json::from_value(json!({"action":"install-models","dir":"models"}))?,
        };
        let context = codevetra_mcp::ToolCallContext::local(std::time::Duration::from_secs(5));
        assert!(confine_arguments(&ProjectPathMap::default(), &root, &mut call, &context).is_err());
        call.arguments.insert("dir".to_owned(), json!("actual"));
        confine_arguments(&ProjectPathMap::default(), &root, &mut call, &context)?;
        assert_eq!(call.arguments["dir"], json!(root.join("actual")));
        Ok(())
    }

    #[test]
    fn map_output_translates_checkout_locations_without_rewriting_evidence()
    -> Result<(), Box<dyn std::error::Error>> {
        let map: ProjectPathMap = serde_json::from_value(json!({"/srv/app":"D:/work"}))?;
        let mut report = json!({
            "reportPath":"/srv/app/lcov.info", "dir":"/srv/app/models",
            "report":{"output":"/srv/app/index.scip", "generationId":"fixture", "stats":{}},
            "changes":[{"oldPath":"/srv/app/old", "newPath":"/srv/app/new"}],
            "files":[{"path":"src/lib.rs","text":"/srv/app/literal"}],
            "location":{"file":"/srv/app/lib.rs"},
            "metadata":{"path":"/srv/app/operator-value"}
        });
        project_fields(Some(&map), report.as_object_mut().ok_or("fixture")?)?;
        assert_eq!(report["reportPath"], "D:/work/lcov.info");
        assert_eq!(report["dir"], "D:/work/models");
        assert_eq!(report["report"]["output"], "D:/work/index.scip");
        assert_eq!(report["changes"][0]["oldPath"], "D:/work/old");
        assert_eq!(report["changes"][0]["newPath"], "D:/work/new");
        assert_eq!(report["location"]["file"], "D:/work/lib.rs");
        assert_eq!(
            report["files"][0],
            json!({"path":"src/lib.rs","text":"/srv/app/literal"})
        );
        assert_eq!(report["metadata"]["path"], "/srv/app/operator-value");
        Ok(())
    }

    #[test]
    fn advertised_checkout_arguments_have_input_mapping_rules()
    -> Result<(), Box<dyn std::error::Error>> {
        let map: ProjectPathMap = serde_json::from_value(json!({"/srv/app":"/client"}))?;
        for tool in super::super::tool_definitions()? {
            let properties = tool.input_schema()["properties"]
                .as_object()
                .ok_or("missing properties")?;
            for (key, schema) in properties {
                if carries_no_checkout(tool.name(), key, schema) {
                    continue;
                }
                let mut call = absolute_sample_call(tool.name(), key)?;
                assert!(
                    input_paths(&mut call)?.absolute,
                    "{}.{key} lacks a mapping rule",
                    tool.name()
                );
                if translated_at_admission(tool.name(), key) {
                    map_arguments(&map, Path::new("/srv/app"), &mut call)?;
                    assert!(
                        !call.arguments[key].to_string().contains("/client/"),
                        "{}.{key} was not translated",
                        tool.name()
                    );
                }
            }
        }
        Ok(())
    }

    /// Every free-form string or array in the published schema needs an explicit
    /// disposition. In particular, a new path key fails even if its name is
    /// "destination" or "location". Enums cannot carry an arbitrary checkout.
    fn carries_no_checkout(tool: &str, key: &str, schema: &Value) -> bool {
        const OPAQUE: &str = "
            after apiKeyCommand apiKeyEnv args artifactId author baseRef clearParseCacheLanguage
            command contentHash coverageSource diff edgeKind edgeKinds endpoint exactName exactReference
            exclude fields filter focusSymbolId hazard head id input items key kind kinds knownSources
            label language languageFilter languages maxFileSize model modelHint modelId name newName
            nodeId objective operation pattern precision preset prompt promptTemplate question ref
            responsePath since source sourceHandle start steps summary symbol symbolId symbols system
            task text tier to toSymbolId tool trace verdict
        ";
        !matches!(schema["type"].as_str(), Some("string" | "array"))
            || schema.get("enum").is_some()
            || OPAQUE.split_ascii_whitespace().any(|field| key == field)
            || (key == "query" && tool != FIND_TOOL)
    }

    /// A call whose only checkout argument is `key`, set to a client-absolute sample.
    fn absolute_sample_call(tool: &str, key: &str) -> Result<ToolCall, serde_json::Error> {
        let action = if key == "in" {
            "scip-import"
        } else {
            "scip-export"
        };
        let mut call = ToolCall {
            name: tool.to_owned(),
            arguments: serde_json::from_value(json!({"by":"path","action":action}))?,
        };
        let sample = match key {
            "ranges" => json!([{"file":"/client/src/lib.rs"}]),
            "files" => json!(["/client/src/lib.rs"]),
            _ => json!("/client/src/lib.rs"),
        };
        call.arguments.insert(key.to_owned(), sample);
        Ok(call)
    }

    /// The deferred consumers have separate routed-root, worktree and directory-root tests.
    fn translated_at_admission(tool: &str, key: &str) -> bool {
        match key {
            "projectPath" | super::super::worktree_overlay::ARGUMENT => false,
            "dir" | "dirPath" => tool != FILES_TOOL,
            _ => true,
        }
    }
}

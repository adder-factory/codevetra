//! Translate checkout locations at MCP admission and presentation. Graph identities,
//! source text, queries, macro recipes and arbitrary operator data keep their original bytes.
use std::{borrow::Cow, path::Path};

use codevetra_config::ProjectPathMap;
use codevetra_mcp::{ToolCall, ToolError, ToolResult};
use serde_json::{Map, Value, json};

use super::{
    ADMIN_TOOL, AT_RANGE_TOOL, BIOMARKERS_TOOL, FILES_TOOL, FIND_TOOL, HOST_TOOL, NAVIGATE_TOOL,
    NOTE_TOOL, PLAYBOOK_TOOL, ProjectRuntimeCache, RANGE_MAXIMUM_INPUTS, SESSION_TOOL, STATUS_TOOL,
    VERIFY_TOOL, invalid_arguments,
};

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
        let text = result.primary_text().unwrap_or_default();
        let array_text = text.starts_with('[');
        let json_text = text.starts_with('{') || array_text;
        let compact = json_text && !text.starts_with("{\n") && !text.starts_with("[\n");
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
            Err(error) if matches!(self, Self::Diagnostic) => {
                fields.insert(
                    "pathMapping".to_owned(),
                    json!({"state":"unavailable","reason":error.wire_message()}),
                );
            }
            _ => return Ok(result),
        }
        let fields = std::mem::take(fields);
        let text = if json_text {
            if array_text {
                render_json(&fields["result"], compact)?
            } else {
                render_json(&fields, compact)?
            }
        } else {
            match self {
                Self::Files { low_tokens } => {
                    super::render_files_markdown(&fields["evidence"], low_tokens)
                }
                Self::Biomarkers { low_tokens } => {
                    super::render_biomarker_markdown(&fields["evidence"], low_tokens)
                }
                Self::Verify => super::render_verification_markdown(&Value::Object(fields.clone())),
                Self::Json | Self::Diagnostic => return Err(ToolError::internal()),
            }
        };
        Ok(ToolResult::text(text).with_structured_content(fields))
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
        Value::String(raw) if path && raw.starts_with('/') => {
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
    Relative,
    AtConsumer,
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
            "projectPath" => visit(PathArgument::AtConsumer, value)?,
            "dir" | "dirPath" if call.name == FILES_TOOL => visit(PathArgument::AtConsumer, value)?,
            "reportPath" => visit(PathArgument::Server, value)?,
            "dir" if call.name == ADMIN_TOOL => visit(PathArgument::Server, value)?,
            "path" if matches!(call.name.as_str(), HOST_TOOL | ADMIN_TOOL) => {
                visit(PathArgument::Server, value)?
            }
            "file" if call.name == FILES_TOOL => visit(PathArgument::Server, value)?,
            "file" | "path" | "exactPath" | "filePrefix" | "pathFilter" | "excludeFile" => {
                visit(PathArgument::Relative, value)?;
            }
            "query" if path_query => visit(PathArgument::Relative, value)?,
            "in" | "out" if scip_action => visit(PathArgument::Relative, value)?,
            "ranges" if call.name == AT_RANGE_TOOL => {
                if let Some(ranges) = value.as_array_mut() {
                    if ranges.len() > RANGE_MAXIMUM_INPUTS {
                        return Err(invalid_arguments());
                    }
                    for range in ranges {
                        if let Some(file) = range.get_mut("file") {
                            visit(PathArgument::Relative, file)?;
                        }
                    }
                }
            }
            "files" => {
                if let Some(files) = value.as_array_mut() {
                    if files.len() > usize::from(super::REVIEW_MAXIMUM_FILES) {
                        return Err(invalid_arguments());
                    }
                    for file in files {
                        visit(PathArgument::Relative, file)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn requires_input_map(call: &mut ToolCall) -> Result<bool, ToolError> {
    let mut absolute = false;
    visit_arguments(call, |_, value| {
        absolute |= value
            .as_str()
            .is_some_and(ProjectPathMap::is_absolute_input);
        Ok(())
    })?;
    Ok(absolute)
}

pub(super) fn map_arguments(
    map: &ProjectPathMap,
    root: &Path,
    call: &mut ToolCall,
) -> Result<(), ToolError> {
    if map.is_empty() {
        return Ok(());
    }
    visit_arguments(call, |kind, value| match kind {
        PathArgument::Server => translate(map, None, value),
        PathArgument::Relative => translate(map, Some(root), value),
        PathArgument::AtConsumer => Ok(()),
    })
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
        // Every free-form string or array in the published schema needs an explicit
        // disposition. In particular, a new path key fails even if its name is
        // "destination" or "location". Enums cannot carry an arbitrary checkout.
        const OPAQUE: &str = "
            after apiKeyCommand apiKeyEnv args artifactId author baseRef clearParseCacheLanguage
            command contentHash coverageSource diff edgeKind edgeKinds endpoint exactName exactReference
            exclude fields filter focusSymbolId hazard head id input items key kind kinds knownSources
            label language languageFilter languages maxFileSize model modelHint modelId name newName
            nodeId objective operation pattern precision preset prompt promptTemplate question ref
            responsePath since source sourceHandle start steps summary symbol symbolId symbols system
            task text tier to toSymbolId tool trace verdict
        ";
        let map: ProjectPathMap = serde_json::from_value(json!({"/srv/app":"/client"}))?;
        for tool in super::super::tool_definitions()? {
            let properties = tool.input_schema()["properties"]
                .as_object()
                .ok_or("missing properties")?;
            for (key, schema) in properties {
                if !matches!(schema["type"].as_str(), Some("string" | "array"))
                    || schema.get("enum").is_some()
                    || OPAQUE.split_ascii_whitespace().any(|field| key == field)
                    || (key == "query" && tool.name() != FIND_TOOL)
                {
                    continue;
                }
                let action = if key == "in" {
                    "scip-import"
                } else {
                    "scip-export"
                };
                let mut call = ToolCall {
                    name: tool.name().to_owned(),
                    arguments: serde_json::from_value(json!({"by":"path","action":action}))?,
                };
                let sample = match key.as_str() {
                    "ranges" => json!([{"file":"/client/src/lib.rs"}]),
                    "files" => json!(["/client/src/lib.rs"]),
                    _ => json!("/client/src/lib.rs"),
                };
                call.arguments.insert(key.to_owned(), sample);
                assert!(
                    requires_input_map(&mut call)?,
                    "{}.{key} lacks a mapping rule",
                    tool.name()
                );
                // The two deferred consumers have separate routed-root and directory-root tests.
                if key != "projectPath"
                    && !(tool.name() == FILES_TOOL && matches!(key.as_str(), "dir" | "dirPath"))
                {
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
}

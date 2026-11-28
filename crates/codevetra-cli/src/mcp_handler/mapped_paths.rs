//! Map only filesystem arguments. Source text, queries, model IDs, macros and arbitrary
//! operator data retain their original bytes. Graph evidence already uses relative paths.
use std::{borrow::Cow, path::Path};

use codevetra_config::ProjectPathMap;
use codevetra_mcp::{ToolCall, ToolError};
use serde_json::Value;

use super::{
    ADMIN_TOOL, AT_RANGE_TOOL, FILES_TOOL, FIND_TOOL, HOST_TOOL, RANGE_MAXIMUM_INPUTS,
    invalid_arguments,
};

pub(super) fn map_arguments(
    map: &ProjectPathMap,
    root: &Path,
    call: &mut ToolCall,
) -> Result<(), ToolError> {
    if map.is_empty() {
        return Ok(());
    }
    let path_query =
        call.name == FIND_TOOL && call.arguments.get("by").and_then(Value::as_str) == Some("path");
    let scip_action = call.name == ADMIN_TOOL
        && matches!(
            call.arguments.get("action").and_then(Value::as_str),
            Some("scip-import" | "scip-export")
        );
    for (key, value) in &mut call.arguments {
        match key.as_str() {
            "reportPath" => translate(map, None, value)?,
            "dir" if call.name == ADMIN_TOOL => translate(map, None, value)?,
            "path" if matches!(call.name.as_str(), HOST_TOOL | ADMIN_TOOL) => {
                translate(map, None, value)?;
            }
            "file" if call.name == FILES_TOOL => translate(map, None, value)?,
            "file" | "path" | "exactPath" | "filePrefix" | "pathFilter" | "excludeFile" => {
                translate(map, Some(root), value)?;
            }
            "query" if path_query => translate(map, Some(root), value)?,
            "in" | "out" if scip_action => translate(map, Some(root), value)?,
            "ranges" if call.name == AT_RANGE_TOOL => {
                if let Some(ranges) = value.as_array_mut() {
                    if ranges.len() > RANGE_MAXIMUM_INPUTS {
                        return Err(invalid_arguments());
                    }
                    for range in ranges {
                        if let Some(file) = range.get_mut("file") {
                            translate(map, Some(root), file)?;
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
                        translate(map, Some(root), file)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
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

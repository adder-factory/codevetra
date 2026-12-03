//! The CLI only supplies declaration bytes. The owner validates the same scope as MCP.
use super::{Arg, CompatibilityContext, Value, ValueHint, compatibility_one};
use crate::mcp_handler::worktree_scope::{MAX_ENTRIES, MAX_SCOPE_BYTES, validate};
use std::{
    io::{Read, StdinLock},
    path::{Path, PathBuf},
};

const FILE: &str = "scope-changed-paths-file";
const LABEL: &str = "scope-label";

pub(super) fn flags(command: clap::Command) -> clap::Command {
    let file = Arg::new(FILE)
        .long(FILE)
        .value_name("PATH")
        .value_parser(clap::value_parser!(PathBuf))
        .value_hint(ValueHint::FilePath)
        .help("Read paths relative to the indexed project root, one per line, using Git's case and Unicode spelling. A trailing / covers descendants. Use - for stdin.");
    let label = Arg::new(LABEL)
        .long(LABEL)
        .value_name("TEXT")
        .help("Label the caller's worktree scope (up to 200 UTF-8 bytes).");
    command.arg(file).arg(label)
}

pub(super) fn append(context: &mut CompatibilityContext<'_>) -> Result<(), String> {
    let file = context.matches.try_get_one::<PathBuf>(FILE).ok().flatten();
    let label = compatibility_one(context.matches, LABEL);
    if file.is_none() && label.is_none() {
        return Ok(());
    }
    let paths = match file.map(PathBuf::as_path) {
        Some(path) if path == Path::new("-") => {
            read_paths(context.stdin.reader(StdinOwner::Scope)?)?
        }
        Some(path) => read_paths(
            std::fs::File::open(path)
                .map_err(|_| "scope_invalid: could not open changed paths file")?,
        )?,
        None => Vec::new(),
    };
    let mut value = serde_json::json!({"changedPaths":paths});
    if let Some(label) = label {
        value["label"] = Value::String(label.clone());
    }
    validate(&value).map_err(|e| e.wire_message().to_owned())?;
    context.arguments.insert("scope".into(), value);
    Ok(())
}

/// Every generated query reader uses the same reservation, including future inputs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StdinOwner {
    Query,
    Scope,
}

impl StdinOwner {
    pub(super) fn from_matches(matches: &clap::ArgMatches) -> Self {
        if matches
            .try_get_one::<PathBuf>(FILE)
            .ok()
            .flatten()
            .is_some_and(|file| file == Path::new("-"))
        {
            Self::Scope
        } else {
            Self::Query
        }
    }

    pub(super) fn reader(self, requested: Self) -> Result<StdinLock<'static>, String> {
        if self != requested {
            return Err(
                "scope_invalid: stdin already supplies this query. Use a named scope file".into(),
            );
        }
        Ok(std::io::stdin().lock())
    }
}

fn read_paths(input: impl Read) -> Result<Vec<String>, String> {
    let mut bytes = Vec::new();
    input
        .take(u64::try_from(MAX_SCOPE_BYTES + 1).map_err(|_| "invalid scope byte bound")?)
        .read_to_end(&mut bytes)
        .map_err(|_| "scope_invalid: could not read changed paths")?;
    if bytes.len() > MAX_SCOPE_BYTES {
        return Err("scope_invalid: changed paths exceed 32768 bytes".into());
    }
    let text =
        std::str::from_utf8(&bytes).map_err(|_| "scope_invalid: changed paths must be UTF-8")?;
    Ok(text
        .lines()
        .take(MAX_ENTRIES + 1)
        .map(str::to_owned)
        .collect())
}

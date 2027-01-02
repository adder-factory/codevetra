//! Direct test evidence for changed worktree files.
//!
//! The index cannot relate tests to a file that only the worktree has. A changed test
//! that calls a declaration of such a file is evidence; without one the reply abstains.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use codevetra_agent::{ExtractedReference, ExtractedSymbol, WorktreeFile, WorktreeFileState};
use codevetra_domain::ReferenceKind;
use codevetra_mcp::ToolError;
use regex::Regex;
use serde_json::{Value, json};

use super::{
    super::{glob_to_safe_regex, invalid_arguments, is_test_path, worktree_scope::display_path},
    Overlay,
    evidence::{Parsed, symbol_row},
    resolution::{simple_name, target_name},
};

const MAXIMUM_TESTS: usize = 50;
/// Files listed without test evidence in one reply.
const MAXIMUM_ABSTENTIONS: usize = 50;
const NOTE: &str = "Only tests in files the worktree changed were searched, and calls were matched by name. A file without direct evidence can still have tests.";
const NOT_LISTED_NOTE: &str =
    "Git did not list the worktree's changes in time, so no test of a changed file was searched.";

/// Declarations of the selected production files, by name.
type Subjects<'a> = BTreeMap<&'a str, Vec<&'a WorktreeFile>>;

/// Tests found for the selected files, each selected file marked once it has one.
#[derive(Default)]
struct Found<'a> {
    rows: Vec<Value>,
    covered: BTreeSet<&'a str>,
    truncated: bool,
}

impl<'a> Found<'a> {
    fn push(&mut self, covers: &'a WorktreeFile, row: Value) {
        self.covered.insert(covers.path.as_str());
        if self.rows.len() == MAXIMUM_TESTS {
            self.truncated = true;
        } else {
            self.rows.push(row);
        }
    }
}

pub(super) fn collect(overlay: &Overlay, filter: Option<&str>) -> Result<Value, ToolError> {
    if !overlay.changes.listed {
        return Ok(json!({
            "state": "abstained", "reason": "changes_not_listed",
            "tests": [], "withoutEvidence": [], "truncated": false, "note": NOT_LISTED_NOTE,
        }));
    }
    let filter = filter
        .map(|glob| Regex::new(&glob_to_safe_regex(glob)?).map_err(|_| invalid_arguments()))
        .transpose()?;
    let selected = overlay
        .changes
        .files
        .iter()
        .filter(|file| overlay.query.lists(file.path.as_str()))
        .filter(|file| {
            !matches!(
                file.state,
                WorktreeFileState::Deleted | WorktreeFileState::SameAsIndex
            )
        })
        .collect::<Vec<_>>();
    let subjects = subjects(&selected);
    let mut found = Found::default();
    for parsed in overlay.parsed_files() {
        let (file, _) = parsed;
        if filter
            .as_ref()
            .is_some_and(|filter| !filter.is_match(file.path.as_str()))
        {
            continue;
        }
        if overlay.query.lists(file.path.as_str()) {
            add_changed_tests(&mut found, parsed);
        }
        add_calling_tests(&mut found, parsed, &subjects);
    }
    let without = selected
        .iter()
        .filter(|file| !found.covered.contains(file.path.as_str()))
        .collect::<Vec<_>>();
    Ok(json!({
        "state": if found.rows.is_empty() { "abstained" } else { "direct" },
        "withoutEvidence": without.iter().take(MAXIMUM_ABSTENTIONS).map(|file| json!({
            "path": file.path,
            "reason": match file.state {
                WorktreeFileState::Fresh => json!("no_direct_test"),
                state => json!(state),
            },
        })).collect::<Vec<_>>(),
        "truncated": found.truncated || without.len() > MAXIMUM_ABSTENTIONS,
        "tests": found.rows,
        "note": NOTE,
    }))
}

fn is_test(file: &WorktreeFile, symbol: &ExtractedSymbol) -> bool {
    symbol.implementation.test_symbol || is_test_path(file.path.as_str())
}

fn subjects<'a>(selected: &[&'a WorktreeFile]) -> Subjects<'a> {
    let mut subjects = Subjects::new();
    for file in selected {
        for symbol in file
            .source
            .iter()
            .flat_map(|source| &source.extracted.symbols)
        {
            if !is_test(file, symbol) {
                subjects.entry(&symbol.name).or_default().push(file);
            }
        }
    }
    subjects
}

/// A selected test that changed is itself affected.
fn add_changed_tests<'a>(found: &mut Found<'a>, (file, source): Parsed<'a>) {
    let test_file = is_test_path(file.path.as_str());
    for symbol in &source.extracted.symbols {
        if symbol.contributes_test_name(test_file) {
            let mut row = symbol_row(file, symbol);
            row["reason"] = json!("changed_test");
            row["evidence"] = json!("overlay");
            found.push(file, row);
        }
    }
}

fn add_calling_tests<'a>(
    found: &mut Found<'a>,
    (file, source): Parsed<'a>,
    subjects: &Subjects<'a>,
) {
    let owners = source
        .extracted
        .symbols
        .iter()
        .map(|symbol| (&symbol.id, symbol))
        .collect::<HashMap<_, _>>();
    let helpers = source
        .extracted
        .symbols
        .iter()
        .filter(|symbol| is_test(file, symbol))
        .map(|symbol| symbol.name.as_str())
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::new();
    for reference in &source.extracted.references {
        let owner = reference.owner.as_ref().and_then(|id| owners.get(id));
        let called = simple_name(target_name(reference));
        // A helper of the test itself hides a production declaration of the same name.
        if !calls(reference)
            || helpers.contains(called)
            || !owner.map_or_else(
                || is_test_path(file.path.as_str()),
                |owner| is_test(file, owner),
            )
        {
            continue;
        }
        for subject in subjects.get(called).into_iter().flatten() {
            // A test in the changed file itself is already reported as changed.
            if subject.path == file.path
                || !seen.insert((reference.owner.as_ref(), called, subject.path.as_str()))
            {
                continue;
            }
            let mut row = owner.map_or_else(
                || json!({"path": file.path}),
                |owner| symbol_row(file, owner),
            );
            row["reason"] = json!("calls_changed_file");
            row["evidence"] = json!("overlay");
            row["calls"] = json!({
                "name": called, "path": subject.path, "line": reference.span.start_line(),
            });
            found.push(subject, row);
        }
    }
}

const fn calls(reference: &ExtractedReference) -> bool {
    matches!(
        reference.kind,
        ReferenceKind::Calls | ReferenceKind::Instantiates | ReferenceKind::Tests
    )
}

/// Compact lines for replies that are not rendered as JSON.
pub(super) fn text_lines(tests: &Value) -> Vec<String> {
    let rows = |key: &str| {
        tests
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    let text = |row: &Value, pointer: &str| {
        row.pointer(pointer)
            .and_then(Value::as_str)
            .map(|text| display_path(text).into_owned())
    };
    let mut lines = rows("tests")
        .map(|row| {
            let path = text(row, "/path").unwrap_or_default();
            let name =
                text(row, "/qualifiedName").map_or_else(String::new, |name| format!(" {name}"));
            let why = match (text(row, "/calls/name"), text(row, "/calls/path")) {
                (Some(called), Some(subject)) => format!("calls {called} in {subject}"),
                _ => "changed test".to_owned(),
            };
            format!("[overlay test] {path}{name}: {why}")
        })
        .collect::<Vec<_>>();
    lines.extend(rows("withoutEvidence").map(|row| {
        format!(
            "[no direct test] {}: {}",
            text(row, "/path").unwrap_or_default(),
            text(row, "/reason").unwrap_or_default()
        )
    }));
    lines
}

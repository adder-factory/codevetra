//! What a host needs to choose, group and load each tool: its title, profiles,
//! startup hint and result shape. Descriptions, arguments and effects stay with
//! the tool's own definition.

use super::{
    ADMIN_TOOL, AFFECTED_TOOL, ASK_TOOL, AT_RANGE_TOOL, BIOMARKERS_TOOL, BLAME_TOOL,
    CHANGED_SINCE_TOOL, COMPARE_TO_REF_TOOL, CONTEXT_TOOL, COVERAGE_TOOL, DEAD_CODE_TOOL,
    DEPS_TOOL, DIGEST_TOOL, ENTRY_POINTS_TOOL, EXPLORE_TOOL, FILES_TOOL, FIND_TOOL, GRAPH_TOOL,
    HISTORY_TOOL, HOST_TOOL, HOTSPOTS_TOOL, IMPORTS_TOOL, NAVIGATE_TOOL, NODE_TOOL, NOTE_TOOL,
    NUMERICAL_TOOL, PLAYBOOK_TOOL, PROPOSE_RENAME_TOOL, REVIEW_TOOL, ROLE_TOOL, SESSION_TOOL,
    STATUS_TOOL, SUMMARIES_TOOL, TESTS_FOR_TOOL, TRACE_TO_CULPRITS_TOOL, VERIFY_TOOL,
    worktree_scope,
};
use codevetra_mcp::{ToolContractError, ToolDefinition, ToolProfiles};
use serde_json::{Map, Value, json};

/// The navigation tools. Hosts that defer tools are asked to load these at
/// startup, so an agent can query the graph as soon as it can search text.
pub(super) const LOADED_AT_STARTUP: [&str; 6] = [
    STATUS_TOOL,
    CONTEXT_TOOL,
    FIND_TOOL,
    NODE_TOOL,
    GRAPH_TOOL,
    FILES_TOOL,
];

/// The minimal coding loop: context, discovery, source, graph, tests, review.
const CODING: [&str; 15] = [
    STATUS_TOOL,
    PLAYBOOK_TOOL,
    CONTEXT_TOOL,
    EXPLORE_TOOL,
    FIND_TOOL,
    ENTRY_POINTS_TOOL,
    FILES_TOOL,
    NODE_TOOL,
    AT_RANGE_TOOL,
    NAVIGATE_TOOL,
    GRAPH_TOOL,
    AFFECTED_TOOL,
    TESTS_FOR_TOOL,
    VERIFY_TOOL,
    REVIEW_TOOL,
];

/// Comparing and verifying a change, plus the navigation that explains it.
const REVIEW: [&str; 18] = [
    STATUS_TOOL,
    PLAYBOOK_TOOL,
    CONTEXT_TOOL,
    FIND_TOOL,
    FILES_TOOL,
    NODE_TOOL,
    AT_RANGE_TOOL,
    NAVIGATE_TOOL,
    GRAPH_TOOL,
    REVIEW_TOOL,
    COMPARE_TO_REF_TOOL,
    CHANGED_SINCE_TOOL,
    AFFECTED_TOOL,
    TESTS_FOR_TOOL,
    VERIFY_TOOL,
    BIOMARKERS_TOOL,
    NUMERICAL_TOOL,
    BLAME_TOOL,
];

/// A structured result field and its JSON type.
type ResultField = (&'static str, &'static str);

const FRESHNESS: ResultField = ("freshness", "string");
/// Rows are an array in the modes that return only rows.
const EVIDENCE_BODY: ResultField = ("evidence", "object|array");
const CURSOR: ResultField = ("cursor", "object");
const SOURCE_REUSE: ResultField = ("sourceReuse", "object");

/// Indexed evidence with its freshness, the form most tools return.
const EVIDENCE: &[ResultField] = &[FRESHNESS, EVIDENCE_BODY];
/// Evidence that can carry source handles.
const SOURCE_EVIDENCE: &[ResultField] = &[FRESHNESS, EVIDENCE_BODY, SOURCE_REUSE];
/// A background job, or what an action that finishes at once reports.
const ADMIN_RESULT: &[ResultField] = &[
    ("jobId", "integer"),
    ("action", "string"),
    ("status", "string"),
    ("project", "object|null"),
    ("configured", "array"),
    ("artifact", "string"),
    FRESHNESS,
    EVIDENCE_BODY,
];
/// `code` returns evidence and `local_chat` only the completion.
const ASK_RESULT: &[ResultField] = &[FRESHNESS, EVIDENCE_BODY, ("completion", "object")];

/// Every advertised tool, its title, and the fields its callers start from.
/// Results may hold more fields; these keep the tool list short. A tool whose
/// result is only text has none, because hosts reject a result that lacks the
/// structured content its schema promises.
const TITLES_AND_RESULTS: [(&str, &str, &[ResultField]); 36] = [
    (ADMIN_TOOL, "Index and maintain", ADMIN_RESULT),
    (AFFECTED_TOOL, "Affected tests", EVIDENCE),
    (ASK_TOOL, "Ask about the code", ASK_RESULT),
    (AT_RANGE_TOOL, "Symbols in a range", EVIDENCE),
    (BIOMARKERS_TOOL, "Code health", EVIDENCE),
    (
        BLAME_TOOL,
        "Symbol and line history",
        &[FRESHNESS, EVIDENCE_BODY, ("result", "array")],
    ),
    (
        CHANGED_SINCE_TOOL,
        "Changed files",
        &[
            ("basis", "string"),
            ("added", "array"),
            ("modified", "array"),
            ("deleted", "array"),
        ],
    ),
    (
        COMPARE_TO_REF_TOOL,
        "Compare with a Git ref",
        &[
            ("baseCommit", "string"),
            ("filesAnalyzed", "integer"),
            ("files", "array"),
        ],
    ),
    (CONTEXT_TOOL, "Coding task context", SOURCE_EVIDENCE),
    (COVERAGE_TOOL, "Test coverage", EVIDENCE),
    (DEAD_CODE_TOOL, "Dead code candidates", EVIDENCE),
    (DEPS_TOOL, "Package dependencies", EVIDENCE),
    (DIGEST_TOOL, "Repository digest", EVIDENCE),
    (ENTRY_POINTS_TOOL, "Entry points", EVIDENCE),
    (
        EXPLORE_TOOL,
        "Explore architecture",
        &[FRESHNESS, EVIDENCE_BODY, CURSOR, SOURCE_REUSE],
    ),
    (FILES_TOOL, "Files and source", SOURCE_EVIDENCE),
    (FIND_TOOL, "Find code", &[FRESHNESS, EVIDENCE_BODY, CURSOR]),
    (
        GRAPH_TOOL,
        "Callers and impact",
        &[FRESHNESS, EVIDENCE_BODY, CURSOR],
    ),
    (
        HISTORY_TOOL,
        "Change history",
        &[FRESHNESS, EVIDENCE_BODY, ("commits", "array")],
    ),
    (
        HOST_TOOL,
        "Host diagnostics",
        &[
            ("version", "string"),
            ("availableTools", "array"),
            ("discovery", "object"),
        ],
    ),
    (HOTSPOTS_TOOL, "Hotspots", EVIDENCE),
    (IMPORTS_TOOL, "Imports", EVIDENCE),
    (
        NAVIGATE_TOOL,
        "Go to definition",
        &[
            ("state", "string"),
            ("definitions", "array"),
            ("references", "array"),
            ("implementations", "array"),
            ("functions", "array"),
        ],
    ),
    (NODE_TOOL, "Inspect symbols", SOURCE_EVIDENCE),
    (
        NOTE_TOOL,
        "Notes",
        &[
            ("artifact", "object"),
            ("result", "array"),
            ("deleted", "boolean"),
        ],
    ),
    (NUMERICAL_TOOL, "Numerical hazards", EVIDENCE),
    (PLAYBOOK_TOOL, "Agent playbook", &[]),
    (PROPOSE_RENAME_TOOL, "Plan a rename", EVIDENCE),
    (
        REVIEW_TOOL,
        "Review changes",
        &[
            FRESHNESS,
            EVIDENCE_BODY,
            SOURCE_REUSE,
            ("mode", "string"),
            ("comparison", "object"),
            ("packet", "object"),
        ],
    ),
    (ROLE_TOOL, "Symbol roles", EVIDENCE),
    (
        SESSION_TOOL,
        "Sessions and macros",
        &[
            ("session", "object"),
            ("result", "array"),
            ("calls", "array"),
            ("findings", "array"),
            ("steps", "array"),
            ("tools", "array"),
            ("deleted", "boolean"),
        ],
    ),
    (
        STATUS_TOOL,
        "Index status",
        &[
            ("version", "string"),
            ("featureReadiness", "object"),
            ("rollups", "object"),
        ],
    ),
    (SUMMARIES_TOOL, "Symbol summaries", EVIDENCE),
    (TESTS_FOR_TOOL, "Find tests", EVIDENCE),
    (
        TRACE_TO_CULPRITS_TOOL,
        "Blame a stack trace",
        &[("frames", "array"), ("uniqueCommits", "array")],
    ),
    (
        VERIFY_TOOL,
        "Plan verification",
        &[
            ("commands", "array"),
            ("review", "object"),
            ("affectedTests", "object"),
        ],
    ),
];

/// Add the catalog facts to one tool definition.
pub(super) fn describe(definition: ToolDefinition) -> Result<ToolDefinition, ToolContractError> {
    let name = definition.name().to_owned();
    let profiles = profiles(&definition);
    let Some((_, title, results)) = TITLES_AND_RESULTS.iter().find(|(tool, ..)| *tool == name)
    else {
        return Ok(definition);
    };
    let schema = output_schema(&name, definition.output_schema(), results);
    let mut definition = definition.with_profiles(profiles)?.with_title(*title)?;
    if !results.is_empty() {
        definition = definition.with_output_schema(schema)?;
    }
    Ok(if LOADED_AT_STARTUP.contains(&name.as_str()) {
        definition.with_always_load()
    } else {
        definition
    })
}

/// `full` and `core` hold every tool. `read-only` follows the tool's own
/// read-only promise, so the two cannot disagree.
fn profiles(definition: &ToolDefinition) -> ToolProfiles {
    let name = definition.name();
    let read_only = definition
        .annotations()
        .is_some_and(|annotations| annotations.read_only_hint == Some(true));
    [
        (read_only, ToolProfiles::READ_ONLY),
        (CODING.contains(&name), ToolProfiles::CODING),
        (REVIEW.contains(&name), ToolProfiles::REVIEW),
    ]
    .into_iter()
    .filter(|(member, _)| *member)
    .fold(
        ToolProfiles::FULL.union(ToolProfiles::CORE),
        |profiles, (_, profile)| profiles.union(profile),
    )
}

/// One JSON Schema type name, or a list of them written `a|b`.
fn json_types(kinds: &str) -> Value {
    if kinds.contains('|') {
        kinds.split('|').collect()
    } else {
        kinds.into()
    }
}

/// The diagnostic a failed call can return in place of its result.
pub(super) fn error_schema() -> Value {
    json!({
        "type": "object",
        "required": ["code", "stage", "cause", "retryable", "nextAction"],
        "properties": {
            "code": {"type": "string"},
            "stage": {"type": "string"},
            "cause": {"type": "string"},
            "retryable": {"type": "boolean"},
            "nextAction": {"type": "string"}
        }
    })
}

/// The tool's own result schema with the catalog's top-level fields added. A
/// field that every success has can only be required next to the `error` of a
/// failed call, because clients check failed results against the schema too.
fn output_schema(name: &str, declared: Option<&Value>, results: &[ResultField]) -> Value {
    let mut properties = results
        .iter()
        .map(|(field, kinds)| ((*field).to_owned(), json!({"type": json_types(kinds)})))
        .collect::<Map<_, _>>();
    properties.insert(
        "autoSyncSuspension".to_owned(),
        json!({"type": ["object", "null"]}),
    );
    if worktree_scope::supported(name) {
        properties.insert("scope".to_owned(), json!({"type": "object"}));
    }
    let mut schema = declared
        .cloned()
        .unwrap_or_else(|| json!({"type": "object"}));
    if let Some(own) = schema["properties"].as_object() {
        properties.extend(own.clone());
    }
    schema["properties"] = Value::Object(properties);
    schema
}

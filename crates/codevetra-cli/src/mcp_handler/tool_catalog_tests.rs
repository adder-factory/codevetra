//! What hosts rely on in the real tool list: hints, profiles and loading.

use codevetra_mcp::{ToolDefinition, ToolProfile};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn definitions() -> Vec<ToolDefinition> {
    super::tool_definitions().unwrap_or_else(|error| panic!("tool list: {error}"))
}

fn wire(definition: &ToolDefinition) -> Value {
    serde_json::to_value(definition).unwrap_or_else(|error| panic!("tool: {error}"))
}

fn short_name(definition: &ToolDefinition) -> String {
    definition
        .name()
        .strip_prefix("codevetra_")
        .unwrap_or_else(|| panic!("unprefixed tool {}", definition.name()))
        .to_owned()
}

fn names(included: impl Fn(&ToolDefinition) -> bool) -> BTreeSet<String> {
    definitions()
        .iter()
        .filter(|definition| included(definition))
        .map(short_name)
        .collect()
}

fn profile(profile: ToolProfile) -> BTreeSet<String> {
    names(|definition| definition.included_in(profile))
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// The tools that change stored state, and what each can delete or replace.
const WRITERS: [(&str, &str); 7] = [
    (
        "admin",
        "indexing replaces the published generation, pruning deletes old ones, and llm-apply replaces model settings",
    ),
    (
        "coverage",
        "load and refresh replace a report's figures, and drop deletes them",
    ),
    ("history", "refresh replaces the mined Git history"),
    ("note", "delete removes a note"),
    (
        "role",
        "classifying a symbol again replaces its stored role",
    ),
    ("session", "delete removes a session or a macro"),
    ("summaries", "save replaces a symbol's stored summary"),
];

fn writers() -> BTreeSet<String> {
    set(&WRITERS.map(|(name, _)| name))
}

#[test]
fn only_the_navigation_tools_ask_hosts_to_load_them_at_startup() {
    let navigation = ["status", "context", "find", "node", "graph", "files"];
    for definition in definitions() {
        let expected = if navigation.contains(&short_name(&definition).as_str()) {
            json!({"anthropic/alwaysLoad": true})
        } else {
            Value::Null
        };
        assert_eq!(
            wire(&definition)["_meta"],
            expected,
            "{}",
            definition.name()
        );
    }
}

#[test]
fn every_tool_has_a_title_and_declares_a_structured_result_that_admits_errors() {
    let mut titles = BTreeSet::new();
    for definition in definitions() {
        let tool = wire(&definition);
        let title = tool["title"].as_str().unwrap_or_default().to_owned();
        assert!(!title.is_empty(), "{} has no title", definition.name());
        assert!(
            titles.insert(title),
            "{} repeats a title",
            definition.name()
        );
        let schema = &tool["outputSchema"];
        if definition.name() == "codevetra_playbook" {
            assert!(schema.is_null(), "the playbook returns only text");
            continue;
        }
        assert_eq!(schema["type"], "object", "{}", definition.name());
        assert!(schema["properties"].is_object(), "{}", definition.name());
        assert!(
            schema["required"].is_null(),
            "{} would reject its own error results",
            definition.name()
        );
        let alternatives = &schema["anyOf"];
        if definition.name() == "codevetra_status" {
            assert_eq!(
                alternatives,
                &json!([{"required": ["project"]}, {"required": ["error"]}])
            );
        } else {
            assert!(alternatives.is_null(), "{}", definition.name());
        }
    }
}

/// `destructiveHint` marks the tools that can delete or replace stored state;
/// `openWorldHint` marks tools that can contact a configured model.
#[test]
fn hints_state_exactly_what_each_tool_can_do() {
    let not_repeatable = ["admin", "note", "role", "session"];
    let contacts_models = [
        "admin",
        "ask",
        "context",
        "dead_code",
        "explore",
        "find",
        "propose_rename",
        "review",
        "role",
        "session",
    ];
    for definition in definitions() {
        let name = short_name(&definition);
        let name = name.as_str();
        let replaces = WRITERS
            .iter()
            .find(|(writer, _)| *writer == name)
            .map(|(_, reason)| *reason);
        assert_eq!(
            wire(&definition)["annotations"],
            json!({
                "readOnlyHint": replaces.is_none(),
                "destructiveHint": replaces.is_some(),
                "idempotentHint": !not_repeatable.contains(&name),
                "openWorldHint": contacts_models.contains(&name),
            }),
            "{name}: {}",
            replaces.unwrap_or("it stores nothing it can replace")
        );
    }
}

#[test]
fn profiles_hold_the_tools_their_documentation_promises() {
    let every = names(|_| true);
    assert_eq!(profile(ToolProfile::Full), every);
    assert_eq!(profile(ToolProfile::Core), every);
    assert_eq!(
        profile(ToolProfile::ReadOnly),
        every.difference(&writers()).cloned().collect()
    );
    assert_eq!(
        profile(ToolProfile::Coding),
        set(&[
            "affected",
            "at_range",
            "context",
            "entry_points",
            "explore",
            "files",
            "find",
            "graph",
            "navigate",
            "node",
            "playbook",
            "review",
            "status",
            "tests_for",
            "verify",
        ])
    );
    assert_eq!(
        profile(ToolProfile::Review),
        set(&[
            "affected",
            "at_range",
            "biomarkers",
            "blame",
            "changed_since",
            "compare_to_ref",
            "context",
            "files",
            "find",
            "graph",
            "navigate",
            "node",
            "numerical",
            "playbook",
            "review",
            "status",
            "tests_for",
            "verify",
        ])
    );
}

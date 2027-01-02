//! Every tool declares its structured result, and every real result matches it.
//! A strict client rejects a result that does not.
use super::read_only::McpProcess;
use super::scope_sweep::{ENGINE, indexed_fixture, query_cases, serve_fixture_answers};
use codevetra_llm::{ProjectLlmTier, ProjectLlmTierInput, write_project_llm_tiers};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};
use tokio::net::TcpListener;

type TestResult = Result<(), Box<dyn Error>>;

/// The declared schemas, which of their fields appeared, and what results broke.
struct Contract {
    schemas: BTreeMap<String, Value>,
    called: BTreeSet<String>,
    seen: BTreeSet<(String, String)>,
    issues: BTreeSet<String>,
}

impl Contract {
    async fn read(owner: &mut McpProcess) -> Result<Self, Box<dyn Error>> {
        let listed = owner.request("tools/list", json!({})).await?;
        let schemas = listed["result"]["tools"]
            .as_array()
            .ok_or("no tools")?
            .iter()
            .filter_map(|tool| {
                Some((
                    tool["name"].as_str()?.to_owned(),
                    tool["outputSchema"].clone(),
                ))
            })
            .collect();
        Ok(Self {
            schemas,
            called: BTreeSet::new(),
            seen: BTreeSet::new(),
            issues: BTreeSet::new(),
        })
    }

    /// Call one tool and return its structured result after checking it.
    async fn call(
        &mut self,
        owner: &mut McpProcess,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn Error>> {
        let name = format!("codevetra_{tool}");
        let label = format!("{tool} {arguments}");
        let reply = owner.call(&name, arguments).await?;
        let result = &reply["result"];
        if result["isError"] == true {
            self.issues.insert(format!("{label} failed: {reply}"));
        }
        self.check(&name, &label, &result["structuredContent"]);
        self.called.insert(name);
        Ok(result["structuredContent"].clone())
    }

    fn check(&mut self, name: &str, label: &str, content: &Value) {
        let schema = self.schemas.get(name).cloned().unwrap_or(Value::Null);
        if schema.is_null() != content.is_null() {
            self.issues.insert(format!(
                "{label}: a schema and a structured result come together"
            ));
        }
        let declared = content
            .as_object()
            .into_iter()
            .flat_map(Map::keys)
            .filter(|field| schema["properties"].get(field).is_some())
            .map(|field| (name.to_owned(), field.clone()))
            .collect::<Vec<_>>();
        if declared.is_empty() && !content.is_null() {
            self.issues
                .insert(format!("{label}: none of its fields is declared"));
        }
        self.seen.extend(declared);
        mismatches(&schema, content, name, &mut self.issues);
    }

    /// Call a tool so that it fails, and check the structured error it returns,
    /// if any. Clients check failed results against the schema as well.
    async fn refused(
        &mut self,
        owner: &mut McpProcess,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, Box<dyn Error>> {
        let name = format!("codevetra_{tool}");
        let label = format!("{tool} {arguments}");
        let reply = owner.call(&name, arguments).await?;
        let result = &reply["result"];
        if result["isError"] != true {
            self.issues.insert(format!("{label} did not fail: {reply}"));
        }
        let content = result["structuredContent"].clone();
        if !content.is_null() {
            self.check_error(&name, &content);
        }
        Ok(content)
    }

    fn check_error(&mut self, name: &str, content: &Value) {
        let schema = &self.schemas[name];
        mismatches(schema, content, &format!("{name} error"), &mut self.issues);
        if schema["properties"].get("error").is_some() {
            self.seen.insert((name.to_owned(), "error".to_owned()));
        }
    }

    /// Every tool was called, and every field it declares is a real one.
    fn finish(mut self) {
        for (name, schema) in &self.schemas {
            if !self.called.contains(name) {
                self.issues.insert(format!("{name} was never called"));
            }
            for field in schema["properties"]
                .as_object()
                .into_iter()
                .flat_map(Map::keys)
            {
                if !self.seen.contains(&(name.clone(), field.clone())) {
                    self.issues
                        .insert(format!("{name} declares {field}, which no result had"));
                }
            }
        }
        let issues = self.issues.into_iter().collect::<Vec<_>>();
        assert!(issues.is_empty(), "{}", issues.join("\n"));
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_f64() => "number",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn has_type(expected: &Value, actual: &str) -> bool {
    match expected {
        Value::String(expected) => {
            expected == actual || (expected == "number" && actual == "integer")
        }
        Value::Array(any) => any.iter().any(|expected| has_type(expected, actual)),
        _ => true,
    }
}

/// The JSON Schema keywords the output contracts use.
fn mismatches(schema: &Value, value: &Value, at: &str, issues: &mut BTreeSet<String>) {
    if !has_type(&schema["type"], kind(value)) {
        issues.insert(format!("{at} is {}, not {}", kind(value), schema["type"]));
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|allowed| !allowed.contains(value))
    {
        issues.insert(format!("{at} has the undeclared value {value}"));
    }
    if let Some(alternatives) = schema["anyOf"].as_array() {
        let fits = |alternative: &Value| {
            let mut issues = BTreeSet::new();
            mismatches(alternative, value, at, &mut issues);
            issues.is_empty()
        };
        if !alternatives.iter().any(fits) {
            issues.insert(format!("{at} fits none of {}", schema["anyOf"]));
        }
    }
    if let Some(items) = value.as_array() {
        for item in items {
            mismatches(&schema["items"], item, &format!("{at}[]"), issues);
        }
    }
    if let Some(fields) = value.as_object() {
        object_mismatches(schema, fields, at, issues);
    }
}

fn object_mismatches(
    schema: &Value,
    fields: &Map<String, Value>,
    at: &str,
    issues: &mut BTreeSet<String>,
) {
    for required in schema["required"].as_array().into_iter().flatten() {
        if !required
            .as_str()
            .is_some_and(|key| fields.contains_key(key))
        {
            issues.insert(format!("{at} lacks the required {required}"));
        }
    }
    for (key, value) in fields {
        match schema["properties"].get(key) {
            Some(property) => mismatches(property, value, &format!("{at}/{key}"), issues),
            None if schema["additionalProperties"] == false => {
                issues.insert(format!("{at} does not allow {key}"));
            }
            None => mismatches(
                &schema["additionalProperties"],
                value,
                &format!("{at}/{key}"),
                issues,
            ),
        }
    }
}

async fn note_and_role_calls(contract: &mut Contract, owner: &mut McpProcess) -> TestResult {
    let added = contract
        .call(
            owner,
            "note",
            json!({"action":"add","text":"Check the frame limit","symbol":"frameUsage"}),
        )
        .await?;
    contract
        .call(owner, "note", json!({"action":"list"}))
        .await?;
    let id = &added["artifact"]["id"];
    contract
        .call(owner, "note", json!({"action":"delete","id":id}))
        .await?;
    for arguments in [
        json!({"symbol":"frameUsage","via":"rule"}),
        json!({"symbols":["frameUsage","testFrame"],"via":"rule"}),
        json!({}),
    ] {
        contract.call(owner, "role", arguments).await?;
    }
    Ok(())
}

async fn session_calls(contract: &mut Contract, owner: &mut McpProcess) -> TestResult {
    contract
        .call(owner, "session", json!({"action":"macro_save","name":"notes","steps":[{"tool":"codevetra_note","args":{"action":"list"}}]}))
        .await?;
    for arguments in [
        json!({"action":"create","label":"frames","objective":"Find the frame limit"}),
        json!({"action":"macro_list"}),
        json!({"action":"macro_run","name":"notes"}),
        json!({"action":"macro_delete","name":"notes"}),
        json!({"action":"list"}),
        json!({"action":"resume","label":"frames"}),
        json!({"action":"audit","label":"frames"}),
        json!({"action":"usage"}),
        json!({"action":"delete","label":"frames"}),
    ] {
        contract.call(owner, "session", arguments).await?;
    }
    Ok(())
}

async fn admin_calls(contract: &mut Contract, owner: &mut McpProcess) -> TestResult {
    for arguments in [
        json!({"action":"doctor"}),
        json!({"action":"llm-plan"}),
        json!({"action":"prune-generations","confirm":true}),
        json!({"action":"biomarkers-refresh"}),
        json!({"action":"graph-export"}),
        json!({"action":"embedding-status"}),
    ] {
        contract.call(owner, "admin", arguments).await?;
    }
    let started = contract
        .call(owner, "admin", json!({"action":"index","force":true}))
        .await?;
    let job = &started["jobId"];
    for action in ["status", "cancel", "status"] {
        contract
            .call(owner, "admin", json!({"action":action,"jobId":job}))
            .await?;
    }
    Ok(())
}

/// Every tool refuses an argument it does not have, and a real limit error,
/// which any tool can return, matches every schema.
async fn refused_calls(contract: &mut Contract, owner: &mut McpProcess) -> TestResult {
    let names = contract.schemas.keys().cloned().collect::<Vec<_>>();
    for name in &names {
        let tool = name.strip_prefix("codevetra_").ok_or("unprefixed tool")?;
        contract
            .refused(owner, tool, json!({"notAnArgument": true}))
            .await?;
    }
    let long = (0..40)
        .map(|index| format!("word{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    let limit = contract
        .refused(owner, "find", json!({"by": "bm25", "query": long}))
        .await?;
    assert_eq!(limit["error"]["cause"], "lexical_query_terms", "{limit}");
    for name in &names {
        contract.check_error(name, &limit);
    }
    Ok(())
}

async fn every_call(owner: &mut McpProcess) -> TestResult {
    let mut contract = Contract::read(owner).await?;
    let lookup = contract
        .call(
            owner,
            "find",
            json!({"by":"name","query":"renderFrame","compact":true,"fields":["id"]}),
        )
        .await?;
    let id = lookup
        .pointer("/evidence/rows/0/id")
        .ok_or("missing symbol")?;
    for (tool, mut arguments) in query_cases(id) {
        contract.call(owner, tool, arguments.clone()).await?;
        arguments["scope"] = json!({"changedPaths":["src/"]});
        contract.call(owner, tool, arguments).await?;
    }
    for (tool, arguments) in [
        ("status", json!({})),
        ("status", json!({"topHotspots":3,"topBiomarkers":3})),
        ("host", json!({})),
        ("host", json!({"mode":"discover"})),
        ("playbook", json!({})),
        (
            "summaries",
            json!({"action":"save","items":[{"nodeId":id,"contentHash":"0".repeat(64),"summary":"Measures one frame."}]}),
        ),
        (
            "ask",
            json!({"mode":"local_chat","prompt":"Say how a frame is measured."}),
        ),
        (
            "files",
            json!({"format":"read","file":ENGINE,"sourceReuse":"offer"}),
        ),
        (
            "context",
            json!({"task":"Explain renderFrame","sourceReuse":"offer"}),
        ),
        (
            "explore",
            json!({"query":"renderFrame","sourceReuse":"offer"}),
        ),
        (
            "node",
            json!({"symbol":"renderFrame","detail":"full","sourceReuse":"offer"}),
        ),
        (
            "review",
            json!({"mode":"context","baseRef":"HEAD~1","sourceReuse":"offer"}),
        ),
        ("verify", json!({"ref":"HEAD~1"})),
    ] {
        contract.call(owner, tool, arguments).await?;
    }
    note_and_role_calls(&mut contract, owner).await?;
    session_calls(&mut contract, owner).await?;
    admin_calls(&mut contract, owner).await?;
    refused_calls(&mut contract, owner).await?;
    contract.finish();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_real_result_matches_the_output_schema_its_tool_declares() -> TestResult {
    let project = tempfile::tempdir()?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    write_project_llm_tiers(
        project.path(),
        &[
            ProjectLlmTierInput::new(ProjectLlmTier::Ask, &endpoint, "fixture")?
                .without_credentials(),
            ProjectLlmTierInput::new(ProjectLlmTier::Local, &endpoint, "fixture")?
                .without_credentials(),
        ],
    )?;
    indexed_fixture(project.path()).await?;
    // Exercise watcher fields on every structured result while keeping the
    // seeded generation stable during the schema sweep.
    let mut owner = McpProcess::open(
        project.path(),
        &["serve", "--mcp", "--profile", "full", "--no-startup-sync"],
    )
    .await?;
    tokio::select! {
        result = every_call(&mut owner) => result?,
        result = serve_fixture_answers(listener) => return result,
    };
    owner.close().await
}

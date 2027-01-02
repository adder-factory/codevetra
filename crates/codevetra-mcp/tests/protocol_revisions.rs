//! Behaviour of every supported MCP revision, newest first.

use std::{error::Error, time::Duration};

use codevetra_mcp::{
    BoxToolFuture, ProtocolServer, ServerConfig, ServerLimits, ServerMetadata, ToolAnnotations,
    ToolCall, ToolCallContext, ToolDefinition, ToolDefinitionInput, ToolHandler, ToolProfile,
    ToolProfiles, ToolResult,
};
use serde as _;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, duplex, split},
    time::timeout,
};

type TestResult<T = ()> = Result<T, Box<dyn Error + Send + Sync>>;

const SUPPORTED: [&str; 5] = [
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
/// Revisions that start a session with `initialize`, newest first.
const INITIALIZED: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Longest a scripted exchange may take.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// One tool that uses every optional tool field, one that only ends when it is
/// cancelled, and one that keeps part of its answer out of its text.
struct Fixture;

impl ToolHandler for Fixture {
    fn tools(&self) -> Vec<ToolDefinition> {
        let described = ToolDefinition::new(ToolDefinitionInput::new(
            "described",
            "Uses every optional tool field",
            json!({"type": "object", "properties": {}}),
        ))
        .and_then(|tool| tool.with_title("Described tool"))
        .and_then(|tool| {
            tool.with_output_schema(json!({
                "type": "object",
                "properties": {"answer": {"type": "integer"}},
            }))
        })
        .map(|tool| {
            tool.with_annotations(ToolAnnotations {
                read_only_hint: Some(true),
                ..ToolAnnotations::default()
            })
        });
        let waiting = ToolDefinition::new(ToolDefinitionInput::new(
            "waiting",
            "Ends only when it is cancelled",
            json!({"type": "object", "properties": {}}),
        ));
        let prose = ToolDefinition::new(ToolDefinitionInput::new(
            "prose",
            "Shows a page as text and its position as data",
            json!({"type": "object", "properties": {}}),
        ));
        [described, waiting, prose]
            .into_iter()
            .map(|tool| tool.unwrap_or_else(|error| panic!("fixture tool: {error}")))
            .collect()
    }

    fn call(&self, call: ToolCall, _context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            if call.name == "waiting" {
                return std::future::pending().await;
            }
            if call.name == "prose" {
                let Value::Object(position) = json!({
                    "freshness": "current",
                    "excerpt": {"endByte": 4_096, "text": "x".repeat(4_096)},
                }) else {
                    return Ok(ToolResult::text("no position"));
                };
                return Ok(ToolResult::text("# Page").with_structured_content(position));
            }
            Ok(ToolResult::text("42")
                .with_structured_content(Map::from_iter([("answer".to_owned(), json!(42))])))
        })
    }
}

/// Send every message, wait for `expected` response lines, close the input, and
/// return every line, including unexpected later ones.
async fn exchange(messages: &[Value], expected: usize) -> TestResult<Vec<Value>> {
    let server = ProtocolServer::new(ServerConfig::default(), Fixture)?;
    exchange_with(server, messages, expected).await
}

async fn exchange_with(
    server: ProtocolServer,
    messages: &[Value],
    expected: usize,
) -> TestResult<Vec<Value>> {
    let (client_end, server_end) = duplex(256 * 1_024);
    let (client_reader, mut client_writer) = split(client_end);
    let mut client_reader = BufReader::new(client_reader);
    let (server_reader, server_writer) = split(server_end);
    let server = tokio::spawn(async move { server.serve(server_reader, server_writer).await });
    for message in messages {
        client_writer
            .write_all(format!("{message}\n").as_bytes())
            .await?;
    }
    let mut output = String::new();
    for _ in 0..expected {
        timeout(EXCHANGE_TIMEOUT, client_reader.read_line(&mut output)).await??;
    }
    client_writer.shutdown().await?;
    timeout(EXCHANGE_TIMEOUT, client_reader.read_to_string(&mut output)).await??;
    timeout(EXCHANGE_TIMEOUT, server).await???;
    output
        .lines()
        .map(|line| serde_json::from_str(line).map_err(Into::into))
        .collect()
}

fn initialize(revision: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": "initialize", "method": "initialize", "params": {
        "protocolVersion": revision,
        "capabilities": {},
        "clientInfo": {"name": "fixture", "version": "1.0"},
    }})
}

/// A request on `revision`: metadata for the stateless one, none for the others.
fn request(revision: &str, id: &str, method: &str, params: &Value) -> Value {
    let mut params = params.clone();
    if revision == SUPPORTED[0] {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": revision,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// Open a session on `revision`, send `requests`, wait for `expected` response
/// lines, and return the responses that follow the handshake.
async fn session(
    revision: &str,
    requests: &[Value],
    mut expected: usize,
) -> TestResult<Vec<Value>> {
    let mut messages = Vec::new();
    if revision != SUPPORTED[0] {
        expected += 1;
        messages.push(initialize(revision));
        messages.push(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    }
    messages.extend_from_slice(requests);
    let mut responses = exchange(&messages, expected).await?;
    responses.retain(|response| response["id"] != "initialize");
    Ok(responses)
}

/// A request the reader answers itself, so its answer proves that every message
/// before it was read.
fn barrier(revision: &str) -> &'static str {
    if revision == SUPPORTED[0] {
        "server/discover"
    } else {
        "ping"
    }
}

fn response<'responses>(responses: &'responses [Value], id: &str) -> &'responses Value {
    responses
        .iter()
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("no response to {id} in {responses:?}"))
}

#[tokio::test]
async fn initialize_answers_with_the_requested_revision() -> TestResult {
    for revision in INITIALIZED {
        let responses = exchange(&[initialize(revision)], 1).await?;
        assert_eq!(
            responses[0]["result"]["protocolVersion"], revision,
            "{revision}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn initialize_offers_its_newest_revision_for_an_unsupported_one() -> TestResult {
    for requested in ["2099-01-01", "2023-01-01", "2025-07-01", SUPPORTED[0]] {
        let responses = exchange(&[initialize(requested)], 1).await?;
        assert_eq!(
            responses[0]["result"]["protocolVersion"], INITIALIZED[0],
            "{requested}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn discovery_and_unsupported_version_errors_list_revisions_newest_first() -> TestResult {
    let newest = SUPPORTED[0];
    let mut unsupported = request(newest, "unsupported", "tools/list", &json!({}));
    unsupported["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"] = json!("2099-01-01");
    let responses = exchange(
        &[
            request(newest, "discover", "server/discover", &json!({})),
            unsupported,
        ],
        2,
    )
    .await?;
    assert_eq!(
        response(&responses, "discover")["result"]["supportedVersions"],
        json!(SUPPORTED)
    );
    let error = &response(&responses, "unsupported")["error"];
    assert_eq!(error["code"], -32_022);
    assert_eq!(error["data"]["supported"], json!(SUPPORTED));
    assert_eq!(error["data"]["requested"], "2099-01-01");
    Ok(())
}

#[tokio::test]
async fn tools_carry_only_fields_their_revision_defines() -> TestResult {
    for revision in SUPPORTED {
        let responses = session(
            revision,
            &[
                request(revision, "list", "tools/list", &json!({})),
                request(
                    revision,
                    "call",
                    "tools/call",
                    &json!({"name": "described", "arguments": {}}),
                ),
            ],
            2,
        )
        .await?;
        let tool = &response(&responses, "list")["result"]["tools"][0];
        let result = &response(&responses, "call")["result"];
        assert_eq!(tool["name"], "described", "{revision}");
        assert_eq!(result["content"][0]["text"], "42", "{revision}");
        let structured = revision >= "2025-06-18";
        for (present, expected, field) in [
            (
                tool.get("annotations"),
                revision >= "2025-03-26",
                "annotations",
            ),
            (tool.get("title"), structured, "title"),
            (tool.get("outputSchema"), structured, "outputSchema"),
            (
                result.get("structuredContent"),
                structured,
                "structuredContent",
            ),
            (
                result.get("resultType"),
                revision == SUPPORTED[0],
                "resultType",
            ),
        ] {
            assert_eq!(present.is_some(), expected, "{field} on {revision}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_client_without_structured_results_still_learns_where_to_continue() -> TestResult {
    for revision in SUPPORTED {
        let call = json!({"name": "prose", "arguments": {}});
        let responses = session(
            revision,
            &[request(revision, "call", "tools/call", &call)],
            1,
        )
        .await?;
        let result = &response(&responses, "call")["result"];
        assert_eq!(result["content"][0]["text"], "# Page", "{revision}");
        if revision >= "2025-06-18" {
            assert_eq!(result["structuredContent"]["excerpt"]["endByte"], 4_096);
            assert!(result["content"][1].is_null(), "{revision}: {result}");
        } else {
            let facts = result["content"][1]["text"]
                .as_str()
                .ok_or_else(|| format!("{revision}: {result}"))?;
            assert_eq!(
                serde_json::from_str::<Value>(facts)?,
                json!({"freshness": "current", "excerpt": {"endByte": 4_096}}),
                "{revision}"
            );
        }
    }
    Ok(())
}

/// A product with a tool its coding profile lacks, whose handler offers none.
struct Hidden;

impl Hidden {
    fn definitions() -> Vec<ToolDefinition> {
        [
            ("maintain", ToolProfiles::FULL.union(ToolProfiles::CORE)),
            ("write", ToolProfiles::ALL),
        ]
        .into_iter()
        .map(|(name, profiles)| {
            ToolDefinition::new(
                ToolDefinitionInput::new(name, "Hidden here", json!({"type": "object"}))
                    .with_profiles(profiles),
            )
            .unwrap_or_else(|error| panic!("fixture tool: {error}"))
        })
        .collect()
    }
}

impl ToolHandler for Hidden {
    fn tools(&self) -> Vec<ToolDefinition> {
        Vec::new()
    }

    fn call(&self, _call: ToolCall, _context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(std::future::ready(Ok(ToolResult::text("called"))))
    }
}

#[tokio::test]
async fn a_known_tool_that_is_not_offered_says_where_it_is() -> TestResult {
    let config = ServerConfig::new(
        ServerMetadata::codevetra(),
        ToolProfile::Coding,
        ServerLimits::default(),
    )
    .with_known_tools(&Hidden::definitions());
    let revision = SUPPORTED[0];
    for (name, message) in [
        (
            "maintain",
            "maintain is not in this server's coding profile; profiles with it: full, core",
        ),
        ("write", "write is turned off by this server's options"),
        // A name the product does not have is the client's text: not repeated.
        ("private-name", "Unknown tool"),
    ] {
        let call = json!({"name": name, "arguments": {}});
        let responses = exchange_with(
            ProtocolServer::new(config.clone(), Hidden)?,
            &[request(revision, "call", "tools/call", &call)],
            1,
        )
        .await?;
        let error = &response(&responses, "call")["error"];
        assert_eq!(error["code"], -32_602, "{name}");
        assert_eq!(error["data"], json!({"code": "unknown_tool"}), "{name}");
        assert_eq!(error["message"], message);
    }
    Ok(())
}

#[tokio::test]
async fn ping_exists_only_on_revisions_with_a_handshake() -> TestResult {
    for revision in SUPPORTED {
        let responses = session(
            revision,
            &[request(revision, "ping", "ping", &json!({}))],
            1,
        )
        .await?;
        let answer = response(&responses, "ping");
        if revision == SUPPORTED[0] {
            assert_eq!(answer["error"]["code"], -32_601, "{answer}");
        } else {
            assert_eq!(answer["result"], json!({}), "{revision}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn only_the_batching_revision_accepts_a_batch_and_answers_it_as_one() -> TestResult {
    let batch = json!([
        {"jsonrpc": "2.0", "id": "ping", "method": "ping"},
        {"jsonrpc": "2.0", "method": "notifications/unknown"},
        {"jsonrpc": "2.0", "id": "call", "method": "tools/call",
            "params": {"name": "described", "arguments": {}}},
        {"jsonrpc": "2.0", "id": "initialize-again", "method": "initialize", "params": {}},
        "not a message",
    ]);
    for revision in INITIALIZED {
        let responses = session(revision, std::slice::from_ref(&batch), 1).await?;
        assert_eq!(responses.len(), 1, "{revision}: {responses:?}");
        if revision == "2025-03-26" {
            let members = responses[0]
                .as_array()
                .unwrap_or_else(|| panic!("the batch was not answered as one: {responses:?}"));
            assert_eq!(members.len(), 4);
            assert_eq!(response(members, "ping")["result"], json!({}));
            assert_eq!(
                response(members, "call")["result"]["content"][0]["text"],
                "42"
            );
            assert_eq!(
                response(members, "initialize-again")["error"]["code"],
                -32_600
            );
            assert!(members.iter().any(|member| member["id"].is_null()));
        } else {
            assert_eq!(responses[0]["error"]["code"], -32_600, "{revision}");
        }
    }
    for (batch, answers) in [
        (json!([]), 1),
        (
            json!([{"jsonrpc": "2.0", "method": "notifications/unknown"}]),
            0,
        ),
    ] {
        let responses = session("2025-03-26", &[batch], answers).await?;
        assert_eq!(responses.len(), answers, "{responses:?}");
    }
    Ok(())
}

#[tokio::test]
async fn a_cancelled_call_is_not_answered_except_on_the_frozen_oldest_revision() -> TestResult {
    for revision in SUPPORTED {
        let responses = session(
            revision,
            &[
                request(
                    revision,
                    "waiting",
                    "tools/call",
                    &json!({"name": "waiting", "arguments": {}}),
                ),
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": "waiting"}}),
                request(revision, "barrier", barrier(revision), &json!({})),
            ],
            1,
        )
        .await?;
        assert!(response(&responses, "barrier")["result"].is_object());
        let answered = responses.iter().any(|response| response["id"] == "waiting");
        assert_eq!(answered, revision == "2024-11-05", "{revision}");
    }
    Ok(())
}

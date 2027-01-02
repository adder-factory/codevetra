//! A client that stops reading its batches also stops the server's work.

use std::{
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use codevetra_mcp::{
    BoxToolFuture, ProtocolServer, ServerConfig, ServerLimits, ServerLimitsInput, ServerMetadata,
    ToolCall, ToolCallContext, ToolDefinition, ToolDefinitionInput, ToolHandler, ToolProfile,
    ToolResult,
};
use serde as _;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, duplex, split},
    time::{sleep, timeout},
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

/// Calls one connection may run at once, and so the batches it may have open.
const MAXIMUM_INFLIGHT: usize = 2;
const BATCHES: usize = 50;
const OUTPUT_BYTES: usize = 64 * 1_024;
const ANSWER_BYTES: usize = 32 * 1_024;
/// The clock is paused, so this passes only once nothing can make progress.
const IDLE: Duration = Duration::from_secs(5);

/// Counts its calls; every answer is half of an output line.
struct Counting(Arc<AtomicUsize>);

impl ToolHandler for Counting {
    fn tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition::new(ToolDefinitionInput::new(
                "large",
                "Returns a large answer",
                json!({"type": "object", "properties": {}}),
            ))
            .unwrap_or_else(|error| panic!("fixture tool: {error}")),
        ]
    }

    fn call(&self, _call: ToolCall, _context: ToolCallContext) -> BoxToolFuture<'_> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ToolResult::text(
            "x".repeat(ANSWER_BYTES),
        ))))
    }
}

fn batches() -> String {
    let call = |id: usize| {
        json!([{"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "large", "arguments": {}}}])
    };
    (0..BATCHES)
        .map(|id| format!("{}\n", call(id)))
        .collect::<Vec<_>>()
        .concat()
}

#[tokio::test(start_paused = true)]
async fn unread_batches_stop_the_connection_until_the_client_reads_again() -> TestResult {
    let calls = Arc::new(AtomicUsize::new(0));
    let limits = ServerLimits::new(ServerLimitsInput::new(
        OUTPUT_BYTES,
        OUTPUT_BYTES,
        MAXIMUM_INFLIGHT,
    ))?;
    let config = ServerConfig::new(ServerMetadata::codevetra(), ToolProfile::Full, limits);
    let server = ProtocolServer::new(config, Counting(calls.clone()))?;
    let (client_end, server_end) = duplex(1_024);
    let (reader, mut writer) = split(client_end);
    let mut reader = BufReader::new(reader);
    let (server_reader, server_writer) = split(server_end);
    let server = tokio::spawn(async move { server.serve(server_reader, server_writer).await });

    let initialize = json!({"jsonrpc": "2.0", "id": "initialize", "method": "initialize",
        "params": {"protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "fixture", "version": "1.0"}}});
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    writer
        .write_all(format!("{initialize}\n{initialized}\n").as_bytes())
        .await?;
    let mut line = String::new();
    timeout(IDLE, reader.read_line(&mut line)).await??;

    let sending = tokio::spawn(async move {
        writer.write_all(batches().as_bytes()).await?;
        // Closing the input would cancel the calls still running.
        Ok::<_, std::io::Error>(writer)
    });
    sleep(IDLE).await;
    assert!(
        !sending.is_finished(),
        "the server kept reading batches whose answers nobody reads"
    );
    let ran = calls.load(Ordering::SeqCst);
    assert!(ran <= MAXIMUM_INFLIGHT, "{ran} unread batches ran");

    for _ in 0..BATCHES {
        line.clear();
        timeout(IDLE, reader.read_line(&mut line)).await??;
        let batch: Value = serde_json::from_str(&line)?;
        let answer = &batch[0];
        assert!(
            answer["result"].is_object() || answer["error"]["data"]["code"] == "server_busy",
            "{answer}"
        );
    }
    let mut writer = sending.await??;
    writer.shutdown().await?;
    line.clear();
    assert_eq!(timeout(IDLE, reader.read_line(&mut line)).await??, 0);
    server.await??;
    Ok(())
}

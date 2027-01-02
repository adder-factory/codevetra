//! Same-user project-owner routing. A client never opens a second native primary.

#[cfg(not(unix))]
mod unavailable;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::CachedOwner;

use futures_util::FutureExt as _;

use super::OwnerStartupError;
use codevetra_db::rocks::StorageRequest;
use codevetra_mcp::{
    BackgroundJobs, BoxToolFuture, ProtocolServer, ToolCall, ToolCallContext, ToolDefinition,
    ToolError, ToolErrorCode, ToolHandler, ToolResult,
};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

// Reserved on the authenticated owner socket. Older listeners reject this
// unregistered name before dispatching any tool.
const VERSION_PROBE: &str = "__codevetra_owner_version";

/// Maximum time reserved for the owner to return its deadline result.
pub(super) const REPLY_HEADROOM_MILLIS: u32 = 25;

/// Identity of the authenticated socket peer that answered this request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct OwnerPeer {
    pid: Option<NonZeroU32>,
}

/// Build identity served without opening the project or renewing its idle timer.
pub(crate) struct OwnerBinary {
    pub(crate) version: String,
    pub(crate) contract: u16,
}

impl OwnerPeer {
    pub(crate) const fn pid(self) -> Option<NonZeroU32> {
        self.pid
    }

    pub(crate) fn description(self, version: Option<&str>) -> String {
        let version = version.unwrap_or("unknown");
        match self.pid() {
            Some(pid) => format!("CodeVetra project owner (PID {pid}, version {version})"),
            None => format!("CodeVetra project owner (version {version})"),
        }
    }
}

pub(crate) fn status_fields(
    mut result: ToolResult,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    if let Some(fields) = result.structured_content_mut() {
        return Ok(std::mem::take(fields));
    }
    let text = result
        .primary_text()
        .ok_or("status returned no structured payload")?;
    serde_json::from_str(text)
        .map_err(|_| "status returned malformed structured payload".to_owned())
}

pub(crate) struct OwnerClient {
    #[cfg(unix)]
    inner: unix::OwnerClient,
    #[cfg(not(unix))]
    inner: unavailable::OwnerClient,
}

impl OwnerClient {
    async fn probe(self) -> Option<ToolResult> {
        let budget = Duration::from_secs(1);
        let call = ToolCall {
            name: VERSION_PROBE.to_owned(),
            arguments: serde_json::Map::new(),
        };
        let (_, reply) = tokio::time::timeout(
            budget,
            self.call_owned(call, ToolCallContext::local(budget), None),
        )
        .await
        .ok()?
        .ok()?;
        (!reply.is_error()).then_some(reply)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) async fn watcher(self) -> Option<crate::auto_sync::WatcherActivity> {
        let reply = self.probe().await?;
        serde_json::from_value(reply.structured_content()?.get("watcher")?.clone()).ok()
    }

    pub(crate) async fn binary(self) -> Option<OwnerBinary> {
        let reply = self.probe().await?;
        let version = crate::upgrade::reported_version(reply.primary_text()?)?.to_owned();
        let contract = reply
            .structured_content()?
            .get("generationDigestVersion")?
            .as_u64()?;
        let binary = OwnerBinary {
            version,
            contract: u16::try_from(contract).ok()?,
        };
        (binary.contract > 0).then_some(binary)
    }

    pub(crate) const fn peer(&self) -> OwnerPeer {
        #[cfg(unix)]
        {
            self.inner.peer
        }
        #[cfg(not(unix))]
        {
            let _ = self;
            OwnerPeer { pid: None }
        }
    }

    pub(crate) fn connect(root: &Path) -> impl Future<Output = Result<Option<Self>, String>> {
        #[cfg(unix)]
        let connection = unix::OwnerClient::connect(root);
        #[cfg(not(unix))]
        let connection = unavailable::OwnerClient::connect(root);
        connection.map(|result| result.map(|client| client.map(|inner| Self { inner })))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn connect_for_watcher(root: &Path) -> Result<Option<Self>, String> {
        let client =
            unix::OwnerClient::connect_for(root, unix::ConnectPurpose::WatcherIdentity).await?;
        Ok(client.map(|inner| Self { inner }))
    }

    pub(super) async fn connect_for_startup(
        root: &Path,
        request: &StorageRequest,
    ) -> Result<Option<Self>, OwnerStartupError> {
        tokio::select! {
            biased;
            error = request.stopped() => Err(OwnerStartupError::ProbeStopped(error)),
            result = Self::connect(root) => result.map_err(OwnerStartupError::Probe),
        }
    }

    pub(crate) fn call_owned(
        self,
        call: ToolCall,
        context: ToolCallContext,
        expected_owner: Option<String>,
    ) -> impl Future<Output = Result<(String, ToolResult), ToolError>> {
        self.inner.call_owned(call, context, expected_owner)
    }

    #[cfg(unix)]
    pub(crate) async fn plain_cli_status(
        self,
        root: &Path,
        context: ToolCallContext,
    ) -> Result<ToolResult, ToolError> {
        self.inner.plain_cli_status(root, context).await
    }
}

pub(super) fn existing_session(
    root: &Path,
    request: &StorageRequest,
) -> impl Future<Output = Result<Option<std::fs::File>, OwnerStartupError>> {
    #[cfg(unix)]
    {
        unix::existing_session(root, request)
    }
    #[cfg(not(unix))]
    {
        let _ = (root, request);
        std::future::ready(Ok(None))
    }
}

pub(crate) struct OwnerProxy {
    root: PathBuf,
    definitions: Vec<ToolDefinition>,
    read_only: bool,
    session: Mutex<crate::mcp_handler::continuation::Session>,
    initializing: tokio::sync::Mutex<()>,
}

impl OwnerProxy {
    pub(crate) fn new(root: &Path, definitions: Vec<ToolDefinition>, read_only: bool) -> Self {
        Self {
            root: root.to_path_buf(),
            definitions,
            read_only,
            session: Mutex::default(),
            initializing: tokio::sync::Mutex::new(()),
        }
    }
}

impl ToolHandler for OwnerProxy {
    fn drain_cancelled_calls(&self) -> bool {
        true
    }

    fn tools(&self) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }

    fn background_jobs(&self) -> Option<&dyn BackgroundJobs> {
        Some(&crate::mcp_handler::ADMIN_JOB_TASKS)
    }

    fn call(&self, mut call: ToolCall, context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            if !self.definitions.iter().any(|tool| tool.name() == call.name) {
                return Err(transport_error(
                    "tool is outside this host's authorization ceiling",
                ));
            }
            if self.read_only
                && !crate::mcp_handler::read_only_call_allowed(&self.definitions, &call)
            {
                return Err(transport_error(
                    "This mutating tool branch is disabled by the MCP server read-only write gate",
                ));
            }
            let context = context
                .with_tool_ceiling(self.definitions.iter().map(ToolDefinition::name))
                .map_err(|_| ToolError::internal())?;
            // The owner records its clients' calls, so it has to know that this
            // one may store nothing.
            let context = if self.read_only {
                context.with_read_only()
            } else {
                context
            };
            // Serialize only the first reply. Once pinned, independent calls
            // remain concurrent and cannot address a replacement owner's jobs.
            let session = || self.session.lock().map_err(|_| ToolError::internal());
            let _initialization = if session()?.instance.is_none() {
                Some(tokio::select! {
                    biased;
                    () = context.cancellation().cancelled() => return Err(transport_error("native owner request was cancelled")),
                    () = tokio::time::sleep_until(context.deadline()) => return Err(transport_error("native owner request deadline expired")),
                    guard = self.initializing.lock() => guard,
                })
            } else {
                None
            };
            let snapshot = session()?.clone();
            let forwarding = snapshot.forwarding(&mut call)?;
            let prior = snapshot.instance;
            let client = OwnerClient::connect(&self.root)
                .await
                .map_err(transport_error)?
                .ok_or_else(|| transport_error("native project owner is unavailable"))?;
            let (instance, result) = client
                .inner
                .call_forwarded(call, context, forwarding)
                .await?;
            let changed = prior.as_ref().is_some_and(|owner| *owner != instance);
            let base = session()?.observe(prior.as_deref(), instance)?;
            crate::mcp_handler::continuation::present(result, base, changed)
        })
    }
}

pub(crate) async fn serve(
    root: &Path,
    handler: &Arc<crate::mcp_handler::RocksHandler>,
    protocol: ProtocolServer,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        let mut listener = unix::OwnerListener::bind(root).await?;
        listener.watcher = handler.watcher_probe().await;
        handler.enable_secondary_owners();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let stdio = async {
            let result = protocol
                .serve_stdio()
                .await
                .map_err(|error| error.to_string());
            let _ = stop.send(true);
            result
        };
        let (stdio, owner) = tokio::join!(stdio, listener.run(handler.project_socket(), stopped));
        stdio?;
        owner
    }
    #[cfg(not(unix))]
    {
        let _ = (root, handler);
        protocol
            .serve_stdio()
            .await
            .map_err(|error| error.to_string())
    }
}

pub(super) fn transport_error(message: impl Into<String>) -> ToolError {
    ToolError::safe(ToolErrorCode::Unavailable, message).unwrap_or_else(|_| ToolError::internal())
}

pub(super) struct Shutdown {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Shutdown {
    pub(super) fn new() -> Result<Self, String> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let interrupt = signal(SignalKind::interrupt())
                .map_err(|_| "interrupt observer unavailable".to_owned())?;
            let terminate = signal(SignalKind::terminate())
                .map_err(|_| "termination observer unavailable".to_owned())?;
            Ok(Self {
                interrupt,
                terminate,
            })
        }
        #[cfg(not(unix))]
        {
            Err(
                "headless owner transport requires Unix; use serve --mcp on this platform"
                    .to_owned(),
            )
        }
    }

    pub(super) async fn requested(&mut self) -> crate::supervised_index::InterruptSignal {
        #[cfg(unix)]
        tokio::select! {
            _ = self.interrupt.recv() => crate::supervised_index::InterruptSignal::Interrupt,
            _ = self.terminate.recv() => crate::supervised_index::InterruptSignal::Terminate,
        }
        #[cfg(not(unix))]
        {
            let _ = self;
            std::future::pending().await
        }
    }
}

pub(super) fn watch(
    root: &Path,
    handler: Arc<crate::mcp_handler::RocksHandler>,
    shutdown: Shutdown,
    policy: &crate::watch_policy::WatchPolicy,
) -> impl Future<Output = Result<Vec<std::fs::File>, String>> {
    #[cfg(unix)]
    {
        unix::watch(root, handler, shutdown, policy)
    }
    #[cfg(not(unix))]
    {
        let _ = policy;
        unavailable::watch(root, handler, shutdown).map(|result| result.map(|()| Vec::new()))
    }
}

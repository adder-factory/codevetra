//! Native ownership adapter around the complete typed CLI/MCP service.
use super::{
    Arc, BackgroundJobs, BoxShutdownFuture, BoxToolFuture, CodeVetraMcpHandler, HandlerDefaults,
    HandlerExecutionDefaults, ProjectRuntime, ToolCall, ToolCallContext, ToolContractError,
    ToolDefinition, ToolHandler,
};
use codevetra_agent::{ProjectError, RocksProjectRuntime};

pub(crate) struct RocksHandler {
    handler: CodeVetraMcpHandler,
}
impl RocksHandler {
    pub(crate) fn with_watch_policy(mut self, policy: crate::watch_policy::WatchPolicy) -> Self {
        self.handler.admin_jobs.watch_policy = Some(policy.clone());
        self.handler
            .project_cache
            .watch_policy
            .get_or_init(|| policy);
        self
    }
    #[cfg(unix)]
    pub(crate) async fn watcher_probe(&self) -> crate::auto_sync::WatcherProbe {
        super::CoreTools(&self.handler).watcher_probe().await
    }

    #[cfg(unix)]
    pub(crate) fn enable_secondary_owners(self: &Arc<Self>) {
        self.handler
            .project_cache
            .host
            .get_or_init(|| Arc::downgrade(self));
    }
    #[cfg(unix)]
    pub(crate) fn project_socket(self: &Arc<Self>) -> Arc<dyn ToolHandler> {
        Arc::new(Self {
            handler: self.socket_scope(self.handler.runtime.clone()),
        })
    }

    #[cfg(unix)]
    fn socket_scope(&self, runtime: Arc<ProjectRuntime>) -> CodeVetraMcpHandler {
        let mut scoped = super::CoreTools(&self.handler).scoped_to(runtime);
        scoped.routing = super::ProjectRouting::ProjectSocket;
        scoped
    }
    #[cfg(unix)]
    pub(crate) async fn owned_projects(&self) -> Vec<std::path::PathBuf> {
        self.handler
            .project_cache
            .state
            .lock()
            .await
            .runtimes
            .keys()
            .cloned()
            .collect()
    }

    pub(crate) fn new(
        runtime: Arc<RocksProjectRuntime>,
        read_only: bool,
    ) -> Result<Self, ToolContractError> {
        let handler = CodeVetraMcpHandler::new(Arc::new(ProjectRuntime::from_native(runtime)))?
            .configured(HandlerDefaults {
                execution: HandlerExecutionDefaults::for_access(read_only),
                ..HandlerDefaults::default()
            });
        Ok(Self { handler })
    }
    pub(crate) fn definitions(_read_only: bool) -> Result<Vec<ToolDefinition>, ToolContractError> {
        super::tool_definitions()
    }
    pub(crate) fn restrict(
        mut self,
        profile: codevetra_mcp::ToolProfile,
        disabled: &[String],
    ) -> Self {
        let disabled = crate::canonical_disabled_tools(disabled);
        self.handler.definitions.retain(|tool| {
            tool.included_in(profile) && !disabled.iter().any(|name| name == tool.name())
        });
        self
    }
    pub(crate) fn with_defaults(mut self, allow_stale: bool, low_tokens: bool) -> Self {
        self.handler.defaults.evidence = super::HandlerEvidenceDefaults {
            allow_stale,
            low_tokens,
        };
        self
    }
    pub(crate) async fn with_synchronization(self, startup: bool) -> Result<Self, String> {
        if let Err(error) = super::enable_handler_auto_sync(&self.handler, startup).await {
            self.close().await.map_err(|_| {
                "watcher setup failed and the native owner could not drain".to_owned()
            })?;
            return Err(error.to_string());
        }
        Ok(self)
    }
    pub(crate) async fn close(&self) -> Result<(), ProjectError> {
        self.handler.close_native().await
    }
}

// Weak references keep an idle IPC endpoint from pinning its own cache entry.
#[cfg(unix)]
struct ProjectSocketHandler {
    host: std::sync::Weak<RocksHandler>,
    runtime: std::sync::Weak<ProjectRuntime>,
    root: std::path::PathBuf,
}

#[cfg(unix)]
impl ProjectSocketHandler {
    fn new(host: std::sync::Weak<RocksHandler>, runtime: &Arc<ProjectRuntime>) -> Self {
        Self {
            host,
            runtime: Arc::downgrade(runtime),
            root: runtime.project_root_for_host_operations().to_owned(),
        }
    }
}

#[cfg(unix)]
pub(super) async fn start_secondary_owner(
    host: &std::sync::Weak<RocksHandler>,
    runtime: &Arc<ProjectRuntime>,
    watcher: Option<&crate::auto_sync::ProjectAutoSync>,
    context: &ToolCallContext,
) -> Result<crate::rocks_cli::owner::CachedOwner, String> {
    crate::rocks_cli::owner::CachedOwner::start(
        runtime.project_root_for_host_operations(),
        Arc::new(ProjectSocketHandler::new(host.clone(), runtime)),
        watcher.map_or_default(crate::auto_sync::ProjectAutoSync::probe),
        context,
    )
    .await
}

#[cfg(unix)]
impl ToolHandler for ProjectSocketHandler {
    fn tools(&self) -> Vec<ToolDefinition> {
        self.host
            .upgrade()
            .map_or_else(Vec::new, |host| host.tools())
    }

    fn call(&self, call: ToolCall, context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            let unavailable = || {
                super::safe_error(
                    super::ToolErrorCode::Unavailable,
                    "project owner is closing",
                )
            };
            let host = self.host.upgrade().ok_or_else(unavailable)?;
            let _work = host
                .handler
                .project_cache
                .watch_policy
                .get()
                .map(crate::watch_policy::WatchPolicy::working);
            let runtime = host
                .handler
                .project_cache
                .admit_secondary(&self.root, &self.runtime)
                .await
                .ok_or_else(unavailable)?;
            let scoped = host.socket_scope(runtime);
            scoped.call(call, context).await
        })
    }
}
impl ToolHandler for RocksHandler {
    fn drain_cancelled_calls(&self) -> bool {
        self.handler.drain_cancelled_calls()
    }

    fn tools(&self) -> Vec<ToolDefinition> {
        self.handler.tools()
    }

    fn background_jobs(&self) -> Option<&dyn BackgroundJobs> {
        self.handler.background_jobs()
    }

    fn call(&self, call: ToolCall, context: ToolCallContext) -> BoxToolFuture<'_> {
        Box::pin(async move {
            if !self
                .handler
                .definitions
                .iter()
                .any(|tool| tool.name() == call.name)
            {
                return Err(super::safe_error(
                    super::ToolErrorCode::Unavailable,
                    "tool is outside this host's authorization ceiling",
                ));
            }
            let _work = self
                .handler
                .project_cache
                .watch_policy
                .get()
                .map(crate::watch_policy::WatchPolicy::working);
            self.handler.call(call, context).await
        })
    }
    fn shutdown(&self) -> BoxShutdownFuture<'_> {
        // Transport drains jobs and watchers; the hosting owner checks storage shutdown.
        Box::pin(async move {
            self.handler.admin_jobs.shutdown().await;
            self.handler.project_cache.stop_watchers().await;
        })
    }
}

#[cfg(test)]
#[path = "rocks_tests.rs"]
mod tests;

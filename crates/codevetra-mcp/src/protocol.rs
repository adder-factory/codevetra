use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::{Mutex, mpsc},
    task::JoinSet,
    time::{Instant, sleep_until},
};

use crate::{
    CancellationToken, ConfigError, ErrorCode, ProtocolRevision, ServeError, StableErrorCode,
    ToolCall, ToolCallContext, ToolDefinition, ToolHandler, ToolProfile, ToolProfiles, ToolResult,
    batch::{self, BatchAnswers, BatchLine, BatchSlots},
    error::valid_deadline,
    tasks::{JobProgress, TASKS_EXTENSION, Task, TaskMethod, TaskReading, TaskTable},
    transport::{BoundedLine, read_bounded_line, write_responses},
};

const DEFAULT_MAX_INPUT_BYTES: usize = 1_048_576;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 4_194_304;
const DEFAULT_MAX_INFLIGHT_REQUESTS: usize = 32;
const DEFAULT_REQUEST_DEADLINE: Duration = Duration::from_mins(1);
const MIN_INPUT_BYTES: usize = 128;
const MAX_INPUT_BYTES: usize = 16 * 1_048_576;
const MIN_OUTPUT_BYTES: usize = 512;
const MAX_OUTPUT_BYTES: usize = 32 * 1_048_576;
const MAX_INFLIGHT_REQUESTS: usize = 1_024;
const MAX_REQUEST_ID_BYTES: usize = 128;
const MAX_METHOD_BYTES: usize = 128;
const MAX_METADATA_BYTES: usize = 128;
const MAX_INSTRUCTIONS_BYTES: usize = 16 * 1_024;
const MAX_PROTOCOL_VERSION_BYTES: usize = 32;
/// Messages accepted in one JSON-RPC batch.
const MAX_BATCH_MESSAGES: usize = 100;
/// Answers between a batch's members and its collector, which always accepts
/// the next one.
const BATCH_ANSWER_QUEUE: usize = 1;
const LIST_CACHE_TTL_MILLISECONDS: u64 = 3_600_000;
const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_INFO_KEY: &str = "io.modelcontextprotocol/clientInfo";
const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

/// JSON-RPC request identifier accepted by MCP.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// A bounded string identifier.
    String(String),
    /// A signed integer identifier exactly representable by JSON.
    Integer(i64),
}

/// Compact MCP implementation metadata injected into `initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ServerMetadata {
    name: String,
    version: String,
}

impl ServerMetadata {
    /// Validate explicit implementation metadata.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidServerMetadata`] when either component is
    /// empty, oversized, or contains control characters.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Result<Self, ConfigError> {
        let metadata = Self {
            name: name.into(),
            version: version.into(),
        };
        if valid_metadata_component(&metadata.name) && valid_metadata_component(&metadata.version) {
            Ok(metadata)
        } else {
            Err(ConfigError::InvalidServerMetadata)
        }
    }

    /// CodeVetra metadata with the crate package version injected at compile time.
    #[must_use]
    pub fn codevetra() -> Self {
        Self {
            name: "codevetra".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }
}

impl Default for ServerMetadata {
    fn default() -> Self {
        Self::codevetra()
    }
}

/// Hard resource policy for one stdio connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimits {
    max_input_bytes: usize,
    max_output_bytes: usize,
    max_inflight_requests: usize,
    request_deadline: Duration,
}

/// Raw resource limits collected before boundary validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerLimitsInput {
    max_input_bytes: usize,
    max_output_bytes: usize,
    max_inflight_requests: usize,
    request_deadline: Duration,
}

impl ServerLimitsInput {
    /// Collect byte and concurrency limits with the standard request deadline.
    #[must_use]
    pub const fn new(
        max_input_bytes: usize,
        max_output_bytes: usize,
        max_inflight_requests: usize,
    ) -> Self {
        Self {
            max_input_bytes,
            max_output_bytes,
            max_inflight_requests,
            request_deadline: DEFAULT_REQUEST_DEADLINE,
        }
    }

    /// Override the wall-clock request deadline before validation.
    #[must_use]
    pub const fn with_request_deadline(mut self, request_deadline: Duration) -> Self {
        self.request_deadline = request_deadline;
        self
    }
}

impl ServerLimits {
    /// Validate explicit input/output/concurrency/deadline bounds.
    ///
    /// # Errors
    ///
    /// Returns the matching [`ConfigError`] when any supplied limit falls
    /// outside the server's hard resource policy.
    pub const fn new(input: ServerLimitsInput) -> Result<Self, ConfigError> {
        let ServerLimitsInput {
            max_input_bytes,
            max_output_bytes,
            max_inflight_requests,
            request_deadline,
        } = input;
        if max_input_bytes < MIN_INPUT_BYTES || max_input_bytes > MAX_INPUT_BYTES {
            return Err(ConfigError::InvalidInputLimit);
        }
        if max_output_bytes < MIN_OUTPUT_BYTES || max_output_bytes > MAX_OUTPUT_BYTES {
            return Err(ConfigError::InvalidOutputLimit);
        }
        if max_inflight_requests == 0 || max_inflight_requests > MAX_INFLIGHT_REQUESTS {
            return Err(ConfigError::InvalidInflightLimit);
        }
        if !valid_deadline(request_deadline) {
            return Err(ConfigError::InvalidRequestDeadline);
        }
        Ok(Self {
            max_input_bytes,
            max_output_bytes,
            max_inflight_requests,
            request_deadline,
        })
    }

    /// Maximum JSON payload bytes accepted before a newline.
    #[must_use]
    pub const fn max_input_bytes(self) -> usize {
        self.max_input_bytes
    }

    /// Maximum serialized JSON response bytes, excluding its newline.
    #[must_use]
    pub const fn max_output_bytes(self) -> usize {
        self.max_output_bytes
    }

    /// Maximum concurrently executing tool calls.
    #[must_use]
    pub const fn max_inflight_requests(self) -> usize {
        self.max_inflight_requests
    }

    /// Hard wall-clock deadline for each tool call.
    #[must_use]
    pub const fn request_deadline(self) -> Duration {
        self.request_deadline
    }
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_inflight_requests: DEFAULT_MAX_INFLIGHT_REQUESTS,
            request_deadline: DEFAULT_REQUEST_DEADLINE,
        }
    }
}

/// Immutable MCP connection configuration.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    metadata: ServerMetadata,
    instructions: Option<String>,
    profile: ToolProfile,
    disabled_tools: BTreeSet<String>,
    read_only_tools_only: bool,
    known_tools: BTreeMap<String, ToolProfiles>,
    limits: ServerLimits,
}

impl ServerConfig {
    /// Construct a server configuration around validated components.
    #[must_use]
    pub fn new(metadata: ServerMetadata, profile: ToolProfile, limits: ServerLimits) -> Self {
        Self {
            metadata,
            instructions: None,
            profile,
            disabled_tools: BTreeSet::new(),
            read_only_tools_only: false,
            known_tools: BTreeMap::new(),
            limits,
        }
    }

    /// Advertise bounded, project-independent guidance in the initialize response.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidInstructions`] when the guidance is empty,
    /// oversized, or contains a NUL byte.
    pub fn with_instructions(
        mut self,
        instructions: impl Into<String>,
    ) -> Result<Self, ConfigError> {
        let instructions = instructions.into();
        if instructions.trim().is_empty()
            || instructions.len() > MAX_INSTRUCTIONS_BYTES
            || instructions.contains('\0')
        {
            return Err(ConfigError::InvalidInstructions);
        }
        self.instructions = Some(instructions);
        Ok(self)
    }

    /// Immutable advertised/callable tool authorization ceiling.
    #[must_use]
    pub const fn profile(&self) -> ToolProfile {
        self.profile
    }

    /// Active hard resource policy.
    #[must_use]
    pub const fn limits(&self) -> ServerLimits {
        self.limits
    }

    /// Remove exact validated tool names from the advertised/callable surface.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidServerMetadata`] when a name is empty,
    /// oversized, or contains characters outside the tool-name alphabet.
    pub fn with_disabled_tools<I, S>(mut self, names: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for name in names {
            let name = name.into();
            if name.is_empty()
                || name.len() > MAX_METHOD_BYTES
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            {
                return Err(ConfigError::InvalidServerMetadata);
            }
            self.disabled_tools.insert(name);
        }
        Ok(self)
    }

    /// Name every tool the product has, including those its handler leaves out,
    /// so that a call to one this connection does not offer can say where it is.
    #[must_use]
    pub fn with_known_tools(mut self, definitions: &[ToolDefinition]) -> Self {
        self.known_tools = definitions
            .iter()
            .map(|definition| (definition.name().to_owned(), definition.profiles()))
            .collect();
        self
    }

    /// Why `name` is not offered here. A name the product does not have is not
    /// repeated, because it is the client's own text.
    fn unknown_tool(&self, name: &str) -> Cow<'static, str> {
        let Some((name, profiles)) = self.known_tools.get_key_value(name) else {
            return Cow::Borrowed("Unknown tool");
        };
        if profiles.includes(self.profile) {
            return Cow::Owned(format!("{name} is turned off by this server's options"));
        }
        let offering = ToolProfile::EVERY
            .into_iter()
            .filter(|profile| profiles.includes(*profile))
            .map(ToolProfile::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        Cow::Owned(format!(
            "{name} is not in this server's {} profile; profiles with it: {offering}",
            self.profile
        ))
    }

    /// Advertise only contracts explicitly marked read-only.
    #[must_use]
    pub const fn with_read_only_tools_only(mut self, enabled: bool) -> Self {
        self.read_only_tools_only = enabled;
        self
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self::new(
            ServerMetadata::default(),
            ToolProfile::default(),
            ServerLimits::default(),
        )
    }
}

/// Standalone bounded MCP protocol server.
#[derive(Clone)]
pub struct ProtocolServer {
    config: ServerConfig,
    handler: Arc<dyn ToolHandler>,
    tools: Arc<Vec<ToolDefinition>>,
    tool_names: Arc<BTreeSet<String>>,
}

impl ProtocolServer {
    /// Validate a product adapter's immutable registry and bind it to MCP.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when any tool contract is invalid or a tool name
    /// is duplicated.
    pub fn new<H>(config: ServerConfig, handler: H) -> Result<Self, ConfigError>
    where
        H: ToolHandler,
    {
        Self::from_shared(config, Arc::new(handler))
    }

    /// Bind an already shared product adapter.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when any tool contract is invalid or a tool name
    /// is duplicated.
    pub fn from_shared(
        config: ServerConfig,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<Self, ConfigError> {
        let definitions = handler.tools();
        let mut all_names = BTreeSet::new();
        let mut tools = Vec::new();
        let mut tool_names = BTreeSet::new();
        for definition in definitions {
            if !all_names.insert(definition.name().to_owned()) {
                return Err(ConfigError::DuplicateToolName);
            }
            if definition.offered_in(config.profile, config.read_only_tools_only)
                && !config.disabled_tools.contains(definition.name())
            {
                tool_names.insert(definition.name().to_owned());
                tools.push(definition);
            }
        }
        tools.sort_by(|left, right| left.name().cmp(right.name()));
        Ok(Self {
            config,
            handler,
            tools: Arc::new(tools),
            tool_names: Arc::new(tool_names),
        })
    }

    /// Serve one newline-delimited JSON-RPC connection with bounded backpressure.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError`] when bounded input, output, or response-channel
    /// processing fails.
    pub async fn serve<R, W>(&self, input: R, output: W) -> Result<(), ServeError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let channel_capacity = self.config.limits.max_inflight_requests.max(1);
        let (output_sender, output_receiver) = mpsc::channel(channel_capacity);
        let maximum_output = self.config.limits.max_output_bytes;
        let mut writer = tokio::spawn(write_responses(output, output_receiver, maximum_output));
        let mut session = ConnectionState::new(output_sender, channel_capacity);
        let mut reader = BufReader::new(input);
        let outcome = {
            let messages = self.read_messages(&mut reader, &mut session);
            tokio::pin!(messages);
            tokio::select! {
                terminal_error = &mut messages => ConnectionOutcome::Reader(terminal_error),
                writer_result = &mut writer => ConnectionOutcome::Writer(join_writer(writer_result)),
            }
        };
        session.shutdown().await;
        self.handler.shutdown().await;
        match outcome {
            ConnectionOutcome::Reader(terminal_error) => {
                let writer_result = join_writer(writer.await);
                terminal_error.map_or(writer_result, Err)
            }
            ConnectionOutcome::Writer(writer_result) => writer_result,
        }
    }

    async fn read_messages<R>(
        &self,
        reader: &mut BufReader<R>,
        session: &mut ConnectionState,
    ) -> Option<ServeError>
    where
        R: AsyncRead + Send + Unpin + 'static,
    {
        loop {
            reap_finished(&mut session.calls);
            let line = match read_bounded_line(reader, self.config.limits.max_input_bytes).await {
                Ok(line) => line,
                Err(error) => return Some(error),
            };
            match self.handle_line(line, session).await {
                Ok(ReadDirective::Continue) => {}
                Ok(ReadDirective::Stop) => return None,
                Err(error) => return Some(error),
            }
        }
    }

    async fn handle_line(
        &self,
        line: BoundedLine,
        session: &mut ConnectionState,
    ) -> Result<ReadDirective, ServeError> {
        match line {
            BoundedLine::Eof => Ok(ReadDirective::Stop),
            BoundedLine::TooLarge => {
                let response = JsonRpcResponse::error(
                    None,
                    ErrorSpec::new(
                        ErrorCode::INPUT_TOO_LARGE,
                        "Input message is too large",
                        StableErrorCode::InputTooLarge,
                    ),
                );
                send_response(&session.output, response).await?;
                Ok(ReadDirective::Continue)
            }
            BoundedLine::Line(bytes) => {
                match parse_line(&bytes) {
                    None => {}
                    Some(Ok(Value::Array(members))) => {
                        self.dispatch_batch(members, session).await?;
                    }
                    Some(Ok(message)) => self.dispatch_value(&message, session).await?,
                    Some(Err(fault)) => {
                        send_response(&session.output, fault.into_response()).await?;
                    }
                }
                Ok(ReadDirective::Continue)
            }
        }
    }

    /// Answer a batch with one array once its last member is done. Members are
    /// dispatched like single messages, but into a channel of their own.
    async fn dispatch_batch(
        &self,
        members: Vec<Value>,
        session: &mut ConnectionState,
    ) -> Result<(), ServeError> {
        let accepted = session.phase == SessionPhase::Ready
            && session.revision.has_batches()
            && (1..=MAX_BATCH_MESSAGES).contains(&members.len());
        if !accepted {
            return send_response(&session.output, invalid_request(None).into_response()).await;
        }
        let answers = BatchAnswers::new(self.config.limits.max_output_bytes);
        let Some(slot) = session.batches.admit() else {
            return refuse_batch(&members, answers, session).await;
        };
        let (member_output, answered) = mpsc::channel(BATCH_ANSWER_QUEUE);
        let output = std::mem::replace(&mut session.output, member_output);
        session
            .calls
            .spawn(batch::collect(answered, output.clone(), answers, slot));
        let mut dispatched = Ok(());
        for member in &members {
            dispatched = self.dispatch_value(member, session).await;
            if dispatched.is_err() {
                break;
            }
        }
        session.output = output;
        dispatched
    }

    async fn dispatch_value(
        &self,
        message: &Value,
        session: &mut ConnectionState,
    ) -> Result<(), ServeError> {
        match parse_message(message) {
            Ok(message) => self.dispatch(message, session).await,
            Err(fault) => send_response(&session.output, fault.into_response()).await,
        }
    }

    /// Serve stdin/stdout without writing any non-protocol bytes to stdout.
    ///
    /// # Errors
    ///
    /// Returns [`ServeError`] when the stdio transport cannot be read, written,
    /// or reconciled.
    pub async fn serve_stdio(&self) -> Result<(), ServeError> {
        self.serve(tokio::io::stdin(), tokio::io::stdout()).await
    }

    async fn dispatch(
        &self,
        message: InboundMessage,
        session: &mut ConnectionState,
    ) -> Result<(), ServeError> {
        match message {
            InboundMessage::Notification(notification) => {
                dispatch_notification(notification, session).await;
                Ok(())
            }
            InboundMessage::Request(request) => self.dispatch_request(request, session).await,
        }
    }

    async fn dispatch_request(
        &self,
        request: InboundRequest,
        session: &mut ConnectionState,
    ) -> Result<(), ServeError> {
        let context = match request_context(request.params.as_ref(), session.revision) {
            Ok(context) => context,
            Err(error) => {
                return send_response(&session.output, error.into_response(request.id)).await;
            }
        };
        let stateless = context.revision.is_stateless();
        match request.method.as_str() {
            "server/discover" if stateless => self.discover(request, session).await,
            "server/discover" => {
                send_response(
                    &session.output,
                    invalid_params(Some(request.id), "Missing stateless request metadata"),
                )
                .await
            }
            "initialize" if !stateless => self.initialize(request, session).await,
            "ping" if !stateless => ping(request, session).await,
            "tools/list" => self.list_tools(request, session, context).await,
            "tools/call" => self.call_tool(request, session, context).await,
            method => match TaskMethod::parse(method) {
                Some(method) if stateless && self.handler.background_jobs().is_some() => {
                    self.task_request(TaskRequest { request, method }, session, context)
                        .await
                }
                _ => send_response(&session.output, method_not_found(request.id)).await,
            },
        }
    }

    async fn discover(
        &self,
        request: InboundRequest,
        session: &ConnectionState,
    ) -> Result<(), ServeError> {
        if !only_metadata(request.params.as_ref()) {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Invalid server/discover parameters"),
            )
            .await;
        }
        let mut capabilities = json!({ "tools": {} });
        if self.handler.background_jobs().is_some() {
            capabilities["extensions"] = tasks_extension();
        }
        let mut result = json!({
            "supportedVersions": ProtocolRevision::SUPPORTED,
            "capabilities": capabilities,
            "ttlMs": LIST_CACHE_TTL_MILLISECONDS,
            "cacheScope": "private",
        });
        if let Some(instructions) = &self.config.instructions
            && let Some(object) = result.as_object_mut()
        {
            object.insert(
                "instructions".to_owned(),
                Value::String(instructions.clone()),
            );
        }
        add_stateless_fields(&mut result, &self.config.metadata);
        send_response(
            &session.output,
            JsonRpcResponse::success(request.id, result),
        )
        .await
    }

    async fn initialize(
        &self,
        request: InboundRequest,
        session: &mut ConnectionState,
    ) -> Result<(), ServeError> {
        if session.phase != SessionPhase::New {
            return send_response(
                &session.output,
                JsonRpcResponse::error(
                    Some(request.id),
                    ErrorSpec::new(
                        ErrorCode::INVALID_REQUEST,
                        "Server is already initialized",
                        StableErrorCode::AlreadyInitialized,
                    ),
                ),
            )
            .await;
        }
        let Some(params) = request.params else {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Missing initialize parameters"),
            )
            .await;
        };
        let Ok(parsed) = serde_json::from_value::<InitializeParams>(params) else {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Invalid initialize parameters"),
            )
            .await;
        };
        if !valid_metadata_component(&parsed.client_info.name)
            || !valid_metadata_component(&parsed.client_info.version)
            || parsed.protocol_version.is_empty()
            || parsed.protocol_version.len() > MAX_PROTOCOL_VERSION_BYTES
        {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Invalid initialize parameters"),
            )
            .await;
        }

        let negotiated = ProtocolRevision::for_initialize(&parsed.protocol_version);
        let mut result = json!({
            "protocolVersion": negotiated,
            "capabilities": { "tools": {} },
            "serverInfo": self.config.metadata,
        });
        if let Some(instructions) = &self.config.instructions
            && let Some(object) = result.as_object_mut()
        {
            object.insert(
                "instructions".to_owned(),
                Value::String(instructions.clone()),
            );
        }
        send_response(
            &session.output,
            JsonRpcResponse::success(request.id, result),
        )
        .await?;
        session.phase = SessionPhase::InitializeResponded;
        session.revision = negotiated;
        Ok(())
    }

    async fn list_tools(
        &self,
        request: InboundRequest,
        session: &ConnectionState,
        context: RequestContext,
    ) -> Result<(), ServeError> {
        if !session.admits(context) {
            return send_response(&session.output, not_initialized(request.id)).await;
        }
        let Ok(cursor) = parse_cursor(request.params) else {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Invalid tools/list parameters"),
            )
            .await;
        };
        if cursor.is_some() {
            return send_response(
                &session.output,
                JsonRpcResponse::error(
                    Some(request.id),
                    ErrorSpec::new(
                        ErrorCode::INVALID_PARAMS,
                        "Pagination cursor is not supported",
                        StableErrorCode::UnsupportedCursor,
                    ),
                ),
            )
            .await;
        }
        let tools = self
            .tools
            .iter()
            .map(|tool| tool.for_revision(context.revision))
            .collect::<Vec<_>>();
        let mut result = json!({ "tools": tools });
        if context.revision.is_stateless()
            && let Some(object) = result.as_object_mut()
        {
            object.insert("ttlMs".to_owned(), Value::from(LIST_CACHE_TTL_MILLISECONDS));
            object.insert("cacheScope".to_owned(), Value::String("private".to_owned()));
            add_stateless_fields(&mut result, &self.config.metadata);
        }
        send_response(
            &session.output,
            JsonRpcResponse::success(request.id, result),
        )
        .await
    }

    async fn call_tool(
        &self,
        request: InboundRequest,
        session: &mut ConnectionState,
        context: RequestContext,
    ) -> Result<(), ServeError> {
        if !session.admits(context) {
            return send_response(&session.output, not_initialized(request.id)).await;
        }
        let Some(call) = parse_tool_call(request.params) else {
            return send_response(
                &session.output,
                invalid_params(Some(request.id), "Invalid tools/call parameters"),
            )
            .await;
        };
        if !self.tool_names.contains(&call.name) {
            let message = self.config.unknown_tool(&call.name);
            let response =
                JsonRpcResponse::unknown(request.id, message, StableErrorCode::UnknownTool);
            return send_response(&session.output, response).await;
        }

        self.start(
            PendingCall {
                id: request.id,
                call,
                purpose: Purpose::Answer,
            },
            session,
            context,
        )
        .await
    }

    /// Read, cancel or update a task by calling the job tool behind it.
    async fn task_request(
        &self,
        task_request: TaskRequest,
        session: &mut ConnectionState,
        context: RequestContext,
    ) -> Result<(), ServeError> {
        let TaskRequest { request, method } = task_request;
        if !context.tasks {
            return send_response(
                &session.output,
                JsonRpcResponse::missing_tasks_extension(request.id),
            )
            .await;
        }
        let task = match task_id(request.params.as_ref()) {
            Some(id) => session.tasks.lock().await.find(id),
            None => None,
        };
        let Some(task) = task else {
            return send_response(&session.output, unknown_task(request.id, None)).await;
        };
        let (call, purpose) = match method {
            TaskMethod::Get => (task.job().status.clone(), Purpose::ReadTask(task)),
            TaskMethod::Cancel => (task.job().cancel.clone(), Purpose::CancelTask(task)),
            TaskMethod::Update => {
                let mut result = json!({});
                add_stateless_fields(&mut result, &self.config.metadata);
                let response = JsonRpcResponse::success(request.id, result);
                return send_response(&session.output, response).await;
            }
        };
        self.start(
            PendingCall {
                id: request.id,
                call,
                purpose,
            },
            session,
            context,
        )
        .await
    }

    /// Admit one call and run it beside the reader.
    async fn start(
        &self,
        pending: PendingCall,
        session: &mut ConnectionState,
        context: RequestContext,
    ) -> Result<(), ServeError> {
        let cancellation = match session
            .admit(&pending.id, self.config.limits.max_inflight_requests)
            .await
        {
            Ok(cancellation) => cancellation,
            Err(error) => {
                return send_response(&session.output, error.into_response(pending.id)).await;
            }
        };
        let Some(deadline) = Instant::now().checked_add(self.config.limits.request_deadline) else {
            session.active.lock().await.remove(&pending.id);
            return send_response(&session.output, internal_error(pending.id)).await;
        };
        session.spawn(ToolExecution {
            handler: self.handler.clone(),
            tasks: session.tasks.clone(),
            pending,
            cancellation,
            deadline,
            context,
            metadata: self.config.metadata.clone(),
        });
        Ok(())
    }
}

/// Answer a handshake-era liveness check. The stateless revision removed it.
async fn ping(request: InboundRequest, session: &ConnectionState) -> Result<(), ServeError> {
    let response = if valid_optional_object(request.params.as_ref()) {
        JsonRpcResponse::success(request.id, json!({}))
    } else {
        invalid_params(Some(request.id), "Invalid ping parameters")
    };
    send_response(&session.output, response).await
}

/// Refuse a batch while earlier ones are unfinished or unread. Its
/// notifications still count, so a client can cancel its way out. Waiting for
/// the output queue here is what stops the reader when the client stops.
async fn refuse_batch(
    members: &[Value],
    mut answers: BatchAnswers,
    session: &mut ConnectionState,
) -> Result<(), ServeError> {
    for member in members {
        match parse_message(member) {
            Ok(InboundMessage::Notification(notification)) => {
                dispatch_notification(notification, session).await;
            }
            Ok(InboundMessage::Request(request)) => {
                answers.push(AdmissionError::ServerBusy.into_response(request.id));
            }
            Err(fault) => answers.push(fault.into_response()),
        }
    }
    match answers.finish(None) {
        Some(line) => session
            .output
            .send(line)
            .await
            .map_err(|_| ServeError::OutputChannelClosed),
        None => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SessionPhase {
    New,
    InitializeResponded,
    Ready,
}

/// What one request may use: its revision, and whether its client understands
/// task handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RequestContext {
    revision: ProtocolRevision,
    tasks: bool,
}

/// Per-request metadata that cannot be honoured.
enum MetadataError {
    Invalid,
    Unsupported(String),
}

impl MetadataError {
    fn into_response(self, id: RequestId) -> JsonRpcResponse {
        match self {
            Self::Invalid => invalid_params(Some(id), "Invalid stateless request metadata"),
            Self::Unsupported(requested) => JsonRpcResponse::unsupported_protocol(id, &requested),
        }
    }
}

struct TaskRequest {
    request: InboundRequest,
    method: TaskMethod,
}

enum ReadDirective {
    Continue,
    Stop,
}

enum ConnectionOutcome {
    Reader(Option<ServeError>),
    Writer(Result<(), ServeError>),
}

fn join_writer(
    result: Result<Result<(), ServeError>, tokio::task::JoinError>,
) -> Result<(), ServeError> {
    result.unwrap_or(Err(ServeError::OutputTaskFailed))
}

struct ConnectionState {
    phase: SessionPhase,
    /// Negotiated by `initialize`; the oldest one until then.
    revision: ProtocolRevision,
    tasks: Arc<Mutex<TaskTable>>,
    active: Arc<Mutex<BTreeMap<RequestId, CancellationToken>>>,
    calls: JoinSet<()>,
    batches: BatchSlots,
    output: mpsc::Sender<Outbound>,
}

#[derive(Clone, Copy)]
enum AdmissionError {
    DuplicateRequestId,
    ServerBusy,
}

impl AdmissionError {
    fn into_response(self, id: RequestId) -> JsonRpcResponse {
        let error = match self {
            Self::DuplicateRequestId => ErrorSpec::new(
                ErrorCode::DUPLICATE_REQUEST_ID,
                "Request ID is already active",
                StableErrorCode::DuplicateRequestId,
            ),
            Self::ServerBusy => ErrorSpec::new(
                ErrorCode::SERVER_BUSY,
                "Server request capacity is exhausted",
                StableErrorCode::ServerBusy,
            ),
        };
        JsonRpcResponse::error(Some(id), error)
    }
}

impl ConnectionState {
    fn new(output: mpsc::Sender<Outbound>, maximum_batches: usize) -> Self {
        Self {
            phase: SessionPhase::New,
            revision: ProtocolRevision::OLDEST,
            tasks: Arc::new(Mutex::new(TaskTable::default())),
            active: Arc::new(Mutex::new(BTreeMap::new())),
            calls: JoinSet::new(),
            batches: BatchSlots::new(maximum_batches),
            output,
        }
    }

    /// Stateless requests need no session; the others need an initialized one.
    fn admits(&self, context: RequestContext) -> bool {
        context.revision.is_stateless() || self.phase == SessionPhase::Ready
    }

    async fn admit(
        &self,
        id: &RequestId,
        maximum_inflight: usize,
    ) -> Result<CancellationToken, AdmissionError> {
        let mut requests = self.active.lock().await;
        if requests.contains_key(id) {
            return Err(AdmissionError::DuplicateRequestId);
        }
        if requests.len() >= maximum_inflight {
            return Err(AdmissionError::ServerBusy);
        }
        let cancellation = CancellationToken::new();
        requests.insert(id.clone(), cancellation.clone());
        Ok(cancellation)
    }

    fn spawn(&mut self, execution: ToolExecution) {
        let id = execution.pending.id.clone();
        let output = self.output.clone();
        let active = self.active.clone();
        self.calls.spawn(async move {
            if let Some(response) = execute(execution).await {
                let _send_result = output.send(Outbound::Response(response)).await;
            }
            active.lock().await.remove(&id);
        });
    }

    async fn shutdown(mut self) {
        cancel_active(&self.active).await;
        while self.calls.join_next().await.is_some() {}
    }
}

enum InboundMessage {
    Request(InboundRequest),
    Notification(InboundNotification),
}

struct InboundRequest {
    id: RequestId,
    method: String,
    params: Option<Value>,
}

struct InboundNotification {
    method: String,
    params: Option<Value>,
}

/// Why a call runs, which decides how its result is returned.
enum Purpose {
    /// The client called the tool.
    Answer,
    /// The client read a task; the call reads the job behind it.
    ReadTask(Task),
    /// The client cancelled a task; the call cancels the job behind it.
    CancelTask(Task),
}

/// One validated call waiting for admission.
struct PendingCall {
    id: RequestId,
    call: ToolCall,
    purpose: Purpose,
}

struct ToolExecution {
    handler: Arc<dyn ToolHandler>,
    tasks: Arc<Mutex<TaskTable>>,
    pending: PendingCall,
    cancellation: CancellationToken,
    deadline: Instant,
    context: RequestContext,
    metadata: ServerMetadata,
}

async fn dispatch_notification(notification: InboundNotification, session: &mut ConnectionState) {
    match notification.method.as_str() {
        "notifications/initialized"
            if session.phase == SessionPhase::InitializeResponded
                && valid_optional_object(notification.params.as_ref()) =>
        {
            session.phase = SessionPhase::Ready;
        }
        "notifications/cancelled" => {
            let Some(request_id) = cancellation_request_id(notification.params) else {
                return;
            };
            if let Some(token) = session.active.lock().await.get(&request_id).cloned() {
                token.cancel();
            }
        }
        _ => {}
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: String,
    #[serde(rename = "capabilities")]
    _capabilities: Map<String, Value>,
    client_info: ClientInfo,
}

#[derive(Deserialize)]
struct ClientInfo {
    name: String,
    version: String,
}

/// The stateless revision when the request names one in its metadata, otherwise
/// the session's.
fn request_context(
    params: Option<&Value>,
    session: ProtocolRevision,
) -> Result<RequestContext, MetadataError> {
    let in_session = RequestContext {
        revision: session,
        tasks: false,
    };
    let Some(metadata) = params.and_then(|params| params.get("_meta")) else {
        return Ok(in_session);
    };
    let metadata = metadata.as_object().ok_or(MetadataError::Invalid)?;
    let stateless = [
        PROTOCOL_VERSION_KEY,
        CLIENT_INFO_KEY,
        CLIENT_CAPABILITIES_KEY,
    ]
    .iter()
    .any(|key| metadata.contains_key(*key));
    if !stateless {
        return Ok(in_session);
    }
    let requested = metadata
        .get(PROTOCOL_VERSION_KEY)
        .and_then(Value::as_str)
        .filter(|value| valid_protocol_version(value))
        .ok_or(MetadataError::Invalid)?;
    let capabilities = metadata
        .get(CLIENT_CAPABILITIES_KEY)
        .and_then(Value::as_object)
        .ok_or(MetadataError::Invalid)?;
    if metadata
        .get(CLIENT_INFO_KEY)
        .is_some_and(|client_info| !valid_client_info(client_info))
    {
        return Err(MetadataError::Invalid);
    }
    let revision = ProtocolRevision::SUPPORTED
        .into_iter()
        .find(|revision| revision.is_stateless() && revision.as_str() == requested)
        .ok_or_else(|| MetadataError::Unsupported(requested.to_owned()))?;
    let tasks = capabilities
        .get("extensions")
        .and_then(|extensions| extensions.get(TASKS_EXTENSION))
        .is_some_and(Value::is_object);
    Ok(RequestContext { revision, tasks })
}

fn only_metadata(params: Option<&Value>) -> bool {
    params
        .and_then(Value::as_object)
        .is_some_and(|params| params.len() == 1 && params.contains_key("_meta"))
}

fn task_id(params: Option<&Value>) -> Option<&str> {
    params?.get("taskId")?.as_str()
}

/// The tasks extension as a capability object announces or requires it.
fn tasks_extension() -> Value {
    json!({ TASKS_EXTENSION: {} })
}

fn valid_protocol_version(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PROTOCOL_VERSION_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
}

fn valid_client_info(value: &Value) -> bool {
    let Some(client_info) = value.as_object() else {
        return false;
    };
    client_info
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(valid_metadata_component)
        && client_info
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(valid_metadata_component)
}

/// Complete a stateless result: what kind it is, unless it already says so, and
/// which server produced it.
fn add_stateless_fields(result: &mut Value, metadata: &ServerMetadata) {
    let Some(result) = result.as_object_mut() else {
        return;
    };
    result
        .entry("resultType")
        .or_insert_with(|| Value::from("complete"));
    let result_metadata = result.entry("_meta").or_insert_with(|| json!({}));
    if let Some(result_metadata) = result_metadata.as_object_mut() {
        result_metadata.insert(SERVER_INFO_KEY.to_owned(), json!(metadata));
    }
}

#[derive(Clone, Copy)]
struct ErrorSpec {
    code: i64,
    message: &'static str,
    stable_code: StableErrorCode,
}

impl ErrorSpec {
    const fn new(code: i64, message: &'static str, stable_code: StableErrorCode) -> Self {
        Self {
            code,
            message,
            stable_code,
        }
    }
}

/// An error whose code and data the protocol defines.
struct DefinedError {
    code: i64,
    message: &'static str,
    data: Value,
}

struct ProtocolFault {
    id: Option<RequestId>,
    error: ErrorSpec,
}

impl ProtocolFault {
    fn into_response(self) -> JsonRpcResponse {
        JsonRpcResponse::error(self.id, self.error)
    }
}

/// One output line: a response, or the encoded answers to a batch.
pub(crate) enum Outbound {
    Response(JsonRpcResponse),
    Batch(BatchLine),
}

#[derive(Serialize)]
pub(crate) struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Option<RequestId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i64,
    message: Cow<'static, str>,
    data: JsonRpcErrorData,
}

#[derive(Serialize)]
struct ErrorData {
    code: &'static str,
}

#[derive(Serialize)]
#[serde(untagged)]
enum JsonRpcErrorData {
    Stable(ErrorData),
    /// Data whose shape the protocol itself defines.
    Defined(Value),
}

impl JsonRpcResponse {
    pub(crate) fn success(id: RequestId, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    fn error(id: Option<RequestId>, error: ErrorSpec) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: error.code,
                message: Cow::Borrowed(error.message),
                data: JsonRpcErrorData::Stable(ErrorData {
                    code: error.stable_code.as_str(),
                }),
            }),
        }
    }

    fn defined_error(id: RequestId, error: DefinedError) -> Self {
        Self {
            jsonrpc: "2.0",
            id: Some(id),
            result: None,
            error: Some(JsonRpcError {
                code: error.code,
                message: Cow::Borrowed(error.message),
                data: JsonRpcErrorData::Defined(error.data),
            }),
        }
    }

    /// A request for something this connection does not have, and why.
    fn unknown(id: RequestId, message: Cow<'static, str>, stable_code: StableErrorCode) -> Self {
        Self {
            jsonrpc: "2.0",
            id: Some(id),
            result: None,
            error: Some(JsonRpcError {
                code: ErrorCode::INVALID_PARAMS,
                message,
                data: JsonRpcErrorData::Stable(ErrorData {
                    code: stable_code.as_str(),
                }),
            }),
        }
    }

    fn unsupported_protocol(id: RequestId, requested: &str) -> Self {
        Self::defined_error(
            id,
            DefinedError {
                code: ErrorCode::UNSUPPORTED_PROTOCOL_VERSION,
                message: "Unsupported protocol version",
                data: json!({
                    "supported": ProtocolRevision::SUPPORTED,
                    "requested": requested,
                }),
            },
        )
    }

    fn missing_tasks_extension(id: RequestId) -> Self {
        Self::defined_error(
            id,
            DefinedError {
                code: ErrorCode::MISSING_CLIENT_CAPABILITY,
                message: "Missing required client capability",
                data: json!({ "requiredCapabilities": { "extensions": tasks_extension() } }),
            },
        )
    }

    pub(crate) fn into_id(self) -> Option<RequestId> {
        self.id
    }

    /// The answer in place of one that exceeds the output bound.
    pub(crate) fn too_large(id: Option<RequestId>) -> Self {
        Self::error(
            id,
            ErrorSpec::new(
                ErrorCode::OUTPUT_TOO_LARGE,
                "Output message is too large",
                StableErrorCode::OutputTooLarge,
            ),
        )
    }
}

type JoinedCall = Result<Result<ToolResult, crate::ToolError>, tokio::task::JoinError>;

/// How a call stopped. A call that was told to stop has a result only when its
/// handler reconciles cancelled work.
enum Ended {
    Finished(JoinedCall),
    Cancelled(Option<JoinedCall>),
    TimedOut(Option<JoinedCall>),
}

/// Run one call to its end. `None` means the client cancelled it and expects no
/// answer.
async fn execute(execution: ToolExecution) -> Option<JsonRpcResponse> {
    let ended = run(&execution).await;
    let answers_cancelled = execution.context.revision.answers_cancelled_requests();
    let id = execution.pending.id.clone();
    let result = match ended {
        Ended::Finished(joined) | Ended::TimedOut(Some(joined)) => tool_result(joined),
        // Work that completed anyway is reported; a cancelled outcome is not.
        Ended::Cancelled(Some(joined)) => {
            let result = tool_result(joined);
            if result.is_error() && !answers_cancelled {
                return None;
            }
            result
        }
        Ended::Cancelled(None) => {
            return answers_cancelled.then(|| {
                JsonRpcResponse::error(
                    Some(id),
                    ErrorSpec::new(
                        ErrorCode::REQUEST_CANCELLED,
                        "Request cancelled",
                        StableErrorCode::RequestCancelled,
                    ),
                )
            });
        }
        Ended::TimedOut(None) => {
            return Some(JsonRpcResponse::error(
                Some(id),
                ErrorSpec::new(
                    ErrorCode::REQUEST_TIMEOUT,
                    "Request deadline exceeded",
                    StableErrorCode::RequestTimeout,
                ),
            ));
        }
    };
    Some(execution.respond(result).await)
}

async fn run(execution: &ToolExecution) -> Ended {
    let cooperative = execution.handler.drain_cancelled_calls();
    let context = ToolCallContext::new(execution.cancellation.clone(), execution.deadline);
    let handler = execution.handler.clone();
    let call = execution.pending.call.clone();
    let mut worker = tokio::spawn(async move { handler.call(call, context).await });
    tokio::select! {
        biased;
        () = execution.cancellation.cancelled() => {
            Ended::Cancelled(settle(worker, cooperative).await)
        }
        () = sleep_until(execution.deadline) => {
            execution.cancellation.cancel();
            Ended::TimedOut(settle(worker, cooperative).await)
        }
        joined = &mut worker => Ended::Finished(joined),
    }
}

/// Wait for a stopped call: to its real end when the handler reconciles
/// cancelled work, otherwise only until it is aborted.
async fn settle(
    worker: tokio::task::JoinHandle<Result<ToolResult, crate::ToolError>>,
    cooperative: bool,
) -> Option<JoinedCall> {
    if cooperative {
        return Some(worker.await);
    }
    worker.abort();
    let _join_result = worker.await;
    None
}

fn tool_result(joined: JoinedCall) -> ToolResult {
    match joined {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => ToolResult::from_error(&error),
        Err(_) => ToolResult::from_error(&crate::ToolError::internal()),
    }
}

impl ToolExecution {
    /// Return `result` the way the request's purpose and revision ask for.
    async fn respond(self, result: ToolResult) -> JsonRpcResponse {
        let rendered = match &self.pending.purpose {
            Purpose::Answer => match self.created_task(&result).await {
                Some(task) => Ok(Value::Object(task)),
                None => self.render(result),
            },
            Purpose::ReadTask(task) => self.read_task(task, result).await,
            Purpose::CancelTask(task) => match self.reading(task, &result).await {
                Ok(_) => Ok(json!({})),
                Err(fault) => Err(fault),
            },
        };
        let id = self.pending.id;
        match rendered {
            Ok(mut value) => {
                if self.context.revision.is_stateless() {
                    add_stateless_fields(&mut value, &self.metadata);
                }
                JsonRpcResponse::success(id, value)
            }
            Err(TaskFault::Unknown(reason)) => unknown_task(id, reason.as_deref()),
            Err(TaskFault::Internal) => internal_error(id),
        }
    }

    fn render(&self, result: ToolResult) -> Result<Value, TaskFault> {
        serde_json::to_value(result.for_revision(self.context.revision))
            .map_err(|_| TaskFault::Internal)
    }

    /// A task for the job `result` left running, when the client takes tasks.
    async fn created_task(&self, result: &ToolResult) -> Option<Map<String, Value>> {
        if !self.context.tasks {
            return None;
        }
        let jobs = self.handler.background_jobs()?;
        let job = jobs.started(&self.pending.call, result)?;
        let readable_for = jobs.readable_for(result);
        let task = self.tasks.lock().await.create(job, readable_for)?;
        let mut handle = task.created(readable_for);
        // The handle replaces the result, so it has to pass on what the result
        // says about the session, such as a change of owner.
        if let Some(metadata) = result.metadata() {
            handle.insert("_meta".to_owned(), json!(metadata));
        }
        Some(handle)
    }

    async fn read_task(&self, task: &Task, result: ToolResult) -> Result<Value, TaskFault> {
        let reading = self.reading(task, &result).await?;
        let result = self.render(result)?;
        task.detailed(&reading, result)
            .map(Value::Object)
            .ok_or(TaskFault::Internal)
    }

    /// Where the task's job stands; a job the handler forgot ends the task.
    async fn reading(&self, task: &Task, result: &ToolResult) -> Result<TaskReading, TaskFault> {
        let jobs = self.handler.background_jobs().ok_or(TaskFault::Internal)?;
        match jobs.progress(result) {
            JobProgress::Forgotten => {
                self.tasks.lock().await.forget(task.id());
                let reason = result.primary_text().filter(|_| result.is_error());
                Err(TaskFault::Unknown(reason.map(str::to_owned)))
            }
            JobProgress::Unavailable => Err(TaskFault::Internal),
            progress => {
                let readable_for = jobs.readable_for(result);
                self.tasks.lock().await.renew(task.id(), readable_for);
                Ok(TaskReading {
                    progress,
                    readable_for,
                })
            }
        }
    }
}

/// Why a result or a task could not be returned.
enum TaskFault {
    /// The job is gone, with what its tool said about it.
    Unknown(Option<String>),
    Internal,
}

/// The JSON value of one line, or `None` for a blank one.
fn parse_line(bytes: &[u8]) -> Option<Result<Value, ProtocolFault>> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    Some(serde_json::from_slice(bytes).map_err(|_| ProtocolFault {
        id: None,
        error: ErrorSpec::new(
            ErrorCode::PARSE_ERROR,
            "Parse error",
            StableErrorCode::ParseError,
        ),
    }))
}

fn parse_message(value: &Value) -> Result<InboundMessage, ProtocolFault> {
    let object = value.as_object().ok_or_else(|| invalid_request(None))?;
    let id = object.get("id").and_then(parse_request_id);
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(invalid_request(id));
    }
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty() && method.len() <= MAX_METHOD_BYTES)
    else {
        return Err(invalid_request(id));
    };
    let method = method.to_owned();
    let params = object.get("params").cloned();
    if object.contains_key("id") {
        let id = id.ok_or_else(|| invalid_request(None))?;
        Ok(InboundMessage::Request(InboundRequest {
            id,
            method,
            params,
        }))
    } else {
        Ok(InboundMessage::Notification(InboundNotification {
            method,
            params,
        }))
    }
}

fn parse_request_id(value: &Value) -> Option<RequestId> {
    match value {
        Value::String(id)
            if id.len() <= MAX_REQUEST_ID_BYTES && !id.chars().any(char::is_control) =>
        {
            Some(RequestId::String(id.clone()))
        }
        Value::Number(number) => number.as_i64().map(RequestId::Integer),
        _ => None,
    }
}

fn invalid_request(id: Option<RequestId>) -> ProtocolFault {
    ProtocolFault {
        id,
        error: ErrorSpec::new(
            ErrorCode::INVALID_REQUEST,
            "Invalid Request",
            StableErrorCode::InvalidRequest,
        ),
    }
}

fn invalid_params(id: Option<RequestId>, message: &'static str) -> JsonRpcResponse {
    JsonRpcResponse::error(
        id,
        ErrorSpec::new(
            ErrorCode::INVALID_PARAMS,
            message,
            StableErrorCode::InvalidParams,
        ),
    )
}

fn internal_error(id: RequestId) -> JsonRpcResponse {
    JsonRpcResponse::error(
        Some(id),
        ErrorSpec::new(
            ErrorCode::INTERNAL_ERROR,
            "Internal error",
            StableErrorCode::InternalError,
        ),
    )
}

fn unknown_task(id: RequestId, reason: Option<&str>) -> JsonRpcResponse {
    let message = reason.map_or(Cow::Borrowed("Task not found"), |reason| {
        Cow::Owned(format!("Task not found: {reason}"))
    });
    JsonRpcResponse::unknown(id, message, StableErrorCode::UnknownTask)
}

fn not_initialized(id: RequestId) -> JsonRpcResponse {
    JsonRpcResponse::error(
        Some(id),
        ErrorSpec::new(
            ErrorCode::SERVER_NOT_INITIALIZED,
            "Server is not initialized",
            StableErrorCode::ServerNotInitialized,
        ),
    )
}

fn method_not_found(id: RequestId) -> JsonRpcResponse {
    JsonRpcResponse::error(
        Some(id),
        ErrorSpec::new(
            ErrorCode::METHOD_NOT_FOUND,
            "Method not found",
            StableErrorCode::MethodNotFound,
        ),
    )
}

fn valid_optional_object(params: Option<&Value>) -> bool {
    matches!(params, None | Some(Value::Null | Value::Object(_)))
}

fn parse_cursor(params: Option<Value>) -> Result<Option<String>, ()> {
    let Some(params) = params else {
        return Ok(None);
    };
    if params.is_null() {
        return Ok(None);
    }
    let object = params.as_object().ok_or(())?;
    match object.get("cursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) if !cursor.is_empty() && cursor.len() <= 1_024 => {
            Ok(Some(cursor.clone()))
        }
        Some(_) => Err(()),
    }
}

fn parse_tool_call(params: Option<Value>) -> Option<ToolCall> {
    let object = params?.as_object()?.clone();
    let name = object.get("name")?.as_str()?;
    if name.is_empty() || name.len() > 128 {
        return None;
    }
    let arguments = match object.get("arguments") {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return None,
    };
    Some(ToolCall {
        name: name.to_owned(),
        arguments,
    })
}

fn cancellation_request_id(params: Option<Value>) -> Option<RequestId> {
    let object = params?.as_object()?.clone();
    object.get("requestId").and_then(parse_request_id)
}

fn valid_metadata_component(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_METADATA_BYTES && !value.chars().any(char::is_control)
}

async fn send_response(
    output: &mpsc::Sender<Outbound>,
    response: JsonRpcResponse,
) -> Result<(), ServeError> {
    output
        .send(Outbound::Response(response))
        .await
        .map_err(|_| ServeError::OutputChannelClosed)
}

fn reap_finished(calls: &mut JoinSet<()>) {
    while calls.try_join_next().is_some() {}
}

async fn cancel_active(active: &Arc<Mutex<BTreeMap<RequestId, CancellationToken>>>) {
    let tokens: Vec<_> = active.lock().await.values().cloned().collect();
    for token in tokens {
        token.cancel();
    }
}

use std::{borrow::Cow, error::Error, fmt, time::Duration};

/// Standard and server-defined JSON-RPC numeric error codes.
pub struct ErrorCode;

impl ErrorCode {
    /// Invalid JSON.
    pub const PARSE_ERROR: i64 = -32_700;
    /// Invalid JSON-RPC envelope.
    pub const INVALID_REQUEST: i64 = -32_600;
    /// Unknown JSON-RPC method.
    pub const METHOD_NOT_FOUND: i64 = -32_601;
    /// Invalid method parameters.
    pub const INVALID_PARAMS: i64 = -32_602;
    /// Unexpected server failure.
    pub const INTERNAL_ERROR: i64 = -32_603;
    /// Request arrived before MCP initialization completed.
    pub const SERVER_NOT_INITIALIZED: i64 = -32_002;
    /// Request exceeded the server deadline.
    pub const REQUEST_TIMEOUT: i64 = -32_001;
    /// Bounded input line was exceeded before parsing.
    pub const INPUT_TOO_LARGE: i64 = -32_010;
    /// Serialized response exceeded the configured output bound.
    pub const OUTPUT_TOO_LARGE: i64 = -32_011;
    /// Request ID is already active on this connection.
    pub const DUPLICATE_REQUEST_ID: i64 = -32_012;
    /// Bounded in-flight request capacity is exhausted.
    pub const SERVER_BUSY: i64 = -32_013;
    /// Request was cancelled by its peer.
    pub const REQUEST_CANCELLED: i64 = -32_800;
    /// The request needs a client capability its metadata does not declare.
    pub const MISSING_CLIENT_CAPABILITY: i64 = -32_021;
    /// Per-request metadata names a protocol revision this server does not implement.
    pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32_022;
}

/// Stable machine-readable error values carried in JSON-RPC `error.data.code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum StableErrorCode {
    /// Input was not valid JSON.
    ParseError,
    /// The JSON-RPC request envelope was invalid.
    InvalidRequest,
    /// The requested JSON-RPC method is unknown.
    MethodNotFound,
    /// The method parameters failed validation.
    InvalidParams,
    /// The server encountered an internal failure.
    InternalError,
    /// A request arrived before initialization completed.
    ServerNotInitialized,
    /// A request exceeded its deadline.
    RequestTimeout,
    /// An input line exceeded the configured byte bound.
    InputTooLarge,
    /// A serialized response exceeded the configured byte bound.
    OutputTooLarge,
    /// A request identifier is already active.
    DuplicateRequestId,
    /// The bounded in-flight request capacity is exhausted.
    ServerBusy,
    /// The peer cancelled the request.
    RequestCancelled,
    /// The requested tool is not advertised.
    UnknownTool,
    /// The supplied pagination cursor is unsupported.
    UnsupportedCursor,
    /// The connection was initialized more than once.
    AlreadyInitialized,
    /// The named task does not exist, or its job is no longer known.
    UnknownTask,
}

const STABLE_ERROR_CODE_NAMES: [&str; 16] = [
    "parse_error",
    "invalid_request",
    "method_not_found",
    "invalid_params",
    "internal_error",
    "server_not_initialized",
    "request_timeout",
    "input_too_large",
    "output_too_large",
    "duplicate_request_id",
    "server_busy",
    "request_cancelled",
    "unknown_tool",
    "unsupported_cursor",
    "already_initialized",
    "unknown_task",
];

impl StableErrorCode {
    /// Stable snake-case wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        STABLE_ERROR_CODE_NAMES[self as usize]
    }
}

/// Stable tool-level failure categories exposed to coding agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolErrorCode {
    /// Tool arguments failed validation.
    InvalidArguments,
    /// A client-declared worktree scope was invalid or unsupported by this operation.
    ScopeInvalid,
    /// The requested entity does not exist.
    NotFound,
    /// Current state conflicts with the requested operation.
    Conflict,
    /// A required resource is not ready.
    NotReady,
    /// A required service is unavailable.
    Unavailable,
    /// A bounded operation exceeded its published deadline.
    Timeout,
    /// An internal failure whose details must remain redacted.
    #[serde(rename = "tool_failed")]
    Internal,
}

impl ToolErrorCode {
    /// Stable snake-case wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::ScopeInvalid => "scope_invalid",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::NotReady => "not_ready",
            Self::Unavailable => "unavailable",
            Self::Timeout => "timeout",
            Self::Internal => "tool_failed",
        }
    }
}

/// Tool execution failure with an explicitly safe or fully redacted message.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "WireToolError")]
pub struct ToolError {
    code: ToolErrorCode,
    message: Cow<'static, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<Box<ToolErrorDiagnostic<String>>>,
}

/// Source-free failure evidence shared by text-only and structured MCP clients.
/// Adapters supply static labels. A received diagnostic owns its decoded text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolErrorDiagnostic<Text = &'static str> {
    /// Stable operation-specific failure identifier.
    pub code: Text,
    /// Stage which could not complete.
    pub stage: Text,
    /// Redacted failure category, never provider or driver text.
    pub cause: Text,
    /// Whether the same read can reasonably be retried.
    pub retryable: bool,
    /// Bounded corrective action independent of user input.
    pub next_action: Text,
}

impl<Text: AsRef<str>> ToolErrorDiagnostic<Text> {
    fn validate(&self) -> Result<(), ToolContractError> {
        for field in [&self.code, &self.stage, &self.cause, &self.next_action] {
            ToolError::validate_safe_text(field.as_ref())?;
        }
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireToolError {
    code: ToolErrorCode,
    message: String,
    diagnostic: Option<Box<ToolErrorDiagnostic<String>>>,
}

impl TryFrom<WireToolError> for ToolError {
    type Error = ToolContractError;

    fn try_from(wire: WireToolError) -> Result<Self, Self::Error> {
        if let Some(diagnostic) = wire.diagnostic.as_deref() {
            diagnostic.validate()?;
        }
        let mut error = if wire.code == ToolErrorCode::Internal {
            let internal = Self::internal();
            if wire.message != internal.wire_message() {
                return Err(ToolContractError::InvalidSafeError);
            }
            internal
        } else {
            Self::safe(wire.code, wire.message)?
        };
        error.diagnostic = wire.diagnostic;
        Ok(error)
    }
}

impl ToolError {
    /// Maximum UTF-8 bytes in a public error message.
    pub const MAXIMUM_SAFE_MESSAGE_BYTES: usize = 1_024;

    /// Construct an agent-visible failure. The caller must pass only text that
    /// is safe to cross the MCP boundary.
    ///
    /// # Errors
    ///
    /// Returns [`ToolContractError::InvalidSafeError`] for internal categories,
    /// empty messages, or messages exceeding the public byte bound.
    pub fn safe(
        code: ToolErrorCode,
        safe_message: impl Into<String>,
    ) -> Result<Self, ToolContractError> {
        let safe_message = safe_message.into();
        if code == ToolErrorCode::Internal {
            return Err(ToolContractError::InvalidSafeError);
        }
        Self::validate_safe_text(&safe_message)?;
        Ok(Self {
            code,
            message: safe_message.into(),
            diagnostic: None,
        })
    }

    fn validate_safe_text(text: &str) -> Result<(), ToolContractError> {
        if text.is_empty() || text.len() > Self::MAXIMUM_SAFE_MESSAGE_BYTES {
            return Err(ToolContractError::InvalidSafeError);
        }
        Ok(())
    }

    /// Construct a failure whose details must not cross the MCP boundary.
    #[must_use]
    pub const fn internal() -> Self {
        Self {
            code: ToolErrorCode::Internal,
            message: Cow::Borrowed("Tool execution failed"),
            diagnostic: None,
        }
    }

    /// Attach an explicitly safe, source-free operation diagnostic.
    ///
    /// # Panics
    ///
    /// Debug builds assert that each text field contains 1 through
    /// [`Self::MAXIMUM_SAFE_MESSAGE_BYTES`] UTF-8 bytes.
    #[must_use]
    pub fn with_diagnostic(mut self, diagnostic: ToolErrorDiagnostic) -> Self {
        debug_assert!(
            diagnostic.validate().is_ok(),
            "invalid tool error diagnostic"
        );
        self.diagnostic = Some(Box::new(ToolErrorDiagnostic {
            code: diagnostic.code.to_owned(),
            stage: diagnostic.stage.to_owned(),
            cause: diagnostic.cause.to_owned(),
            retryable: diagnostic.retryable,
            next_action: diagnostic.next_action.to_owned(),
        }));
        self
    }

    /// Source-free operation diagnostic when the adapter supplied one.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&ToolErrorDiagnostic<String>> {
        self.diagnostic.as_deref()
    }

    /// Stable safe category for adapters composing or auditing tool calls.
    #[must_use]
    pub const fn code(&self) -> ToolErrorCode {
        self.code
    }

    /// Append an adapter-supplied, public notice if it fits. Keep the original
    /// category and diagnostic, and never amend the fixed internal error.
    #[must_use]
    pub fn with_safe_notice(mut self, notice: &str) -> Self {
        let separator = if self.message.ends_with(['.', '!', '?']) {
            " "
        } else {
            ". "
        };
        if self.code != ToolErrorCode::Internal
            && !notice.is_empty()
            && self
                .message
                .len()
                .saturating_add(separator.len())
                .saturating_add(notice.len())
                <= Self::MAXIMUM_SAFE_MESSAGE_BYTES
        {
            let message = self.message.to_mut();
            message.push_str(separator);
            message.push_str(notice);
        }
        self
    }

    /// Agent-safe message, with internal failures fully redacted.
    #[must_use]
    pub fn wire_message(&self) -> &str {
        &self.message
    }
}

impl fmt::Debug for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolError")
            .field("code", &self.code)
            .field("message", &"<redacted>")
            .field(
                "diagnostic",
                &self.diagnostic.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CodeVetra tool execution failed")
    }
}

impl Error for ToolError {}

/// Invalid public MCP/tool configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// Server name or version metadata is invalid.
    InvalidServerMetadata,
    /// Advertised server instructions are invalid.
    InvalidInstructions,
    /// The configured input limit is invalid.
    InvalidInputLimit,
    /// The configured output limit is invalid.
    InvalidOutputLimit,
    /// The configured in-flight request limit is invalid.
    InvalidInflightLimit,
    /// The configured request deadline is invalid.
    InvalidRequestDeadline,
    /// A tool definition violates the public contract.
    InvalidToolDefinition,
    /// Two registered tools use the same canonical name.
    DuplicateToolName,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidServerMetadata => "MCP server metadata is invalid",
            Self::InvalidInstructions => "MCP server instructions are invalid",
            Self::InvalidInputLimit => "MCP input byte limit is invalid",
            Self::InvalidOutputLimit => "MCP output byte limit is invalid",
            Self::InvalidInflightLimit => "MCP in-flight request limit is invalid",
            Self::InvalidRequestDeadline => "MCP request deadline is invalid",
            Self::InvalidToolDefinition => "MCP tool definition is invalid",
            Self::DuplicateToolName => "MCP tool names must be unique",
        };
        formatter.write_str(message)
    }
}

impl Error for ConfigError {}

/// Invalid tool/profile contract supplied by an adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolContractError {
    /// The canonical tool name is invalid.
    InvalidName,
    /// A forwarded authorization ceiling exceeds its bounded name count.
    InvalidToolCeiling,
    /// The tool description or title is invalid.
    InvalidDescription,
    /// The tool input schema is not a JSON object schema.
    InvalidInputSchema,
    /// The tool output schema is not a JSON object schema.
    InvalidOutputSchema,
    /// The tool is not assigned to any profile.
    EmptyProfiles,
    /// The requested profile name is invalid.
    InvalidProfile,
    /// An agent-visible error would violate the safe-error contract.
    InvalidSafeError,
}

impl fmt::Display for ToolContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MCP tool contract is invalid")
    }
}

impl Error for ToolContractError {}

/// Redacted transport lifecycle failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeError {
    /// Reading a bounded input line failed.
    InputReadFailed,
    /// Writing a response failed.
    OutputWriteFailed,
    /// The bounded response channel closed unexpectedly.
    OutputChannelClosed,
    /// The response writer task failed.
    OutputTaskFailed,
}

impl fmt::Display for ServeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InputReadFailed => "MCP input stream failed",
            Self::OutputWriteFailed => "MCP output stream failed",
            Self::OutputChannelClosed => "MCP output channel closed",
            Self::OutputTaskFailed => "MCP output task failed",
        };
        formatter.write_str(message)
    }
}

impl Error for ServeError {}

pub(crate) const fn valid_deadline(deadline: Duration) -> bool {
    !deadline.is_zero()
        && (deadline.as_secs() < 600 || (deadline.as_secs() == 600 && deadline.subsec_nanos() == 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn notices_preserve_redaction_diagnostics_and_the_message_limit()
    -> Result<(), ToolContractError> {
        let original = ToolError::safe(ToolErrorCode::NotReady, "Stale")?.with_diagnostic(
            ToolErrorDiagnostic {
                code: "stale",
                stage: "lookup",
                cause: "changed",
                retryable: true,
                next_action: "Retry",
            },
        );
        let amended = original.clone().with_safe_notice("Retry later");
        assert_eq!(amended.wire_message(), "Stale. Retry later");
        let full = ToolError::safe(
            ToolErrorCode::NotReady,
            "a".repeat(ToolError::MAXIMUM_SAFE_MESSAGE_BYTES - 2),
        )?;
        assert_eq!(full.clone().with_safe_notice("x"), full);
        assert_eq!(
            ToolError::safe(ToolErrorCode::NotReady, "Stale.")?
                .with_safe_notice("Retry later")
                .wire_message(),
            "Stale. Retry later"
        );
        assert_eq!(amended.diagnostic(), original.diagnostic());
        assert_eq!(
            original
                .clone()
                .with_safe_notice(&"a".repeat(ToolError::MAXIMUM_SAFE_MESSAGE_BYTES)),
            original
        );
        assert_eq!(
            ToolError::internal().with_safe_notice("Retry later"),
            ToolError::internal()
        );
        Ok(())
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "invalid tool error diagnostic")]
    fn attaching_an_invalid_diagnostic_fails_at_the_producer() {
        let _error = ToolError::internal().with_diagnostic(ToolErrorDiagnostic {
            code: "failed",
            stage: "",
            cause: "busy",
            retryable: true,
            next_action: "Retry",
        });
    }

    #[test]
    fn received_diagnostics_require_each_string_to_fit_the_safe_byte_bound()
    -> serde_json::Result<()> {
        let limit = ToolError::MAXIMUM_SAFE_MESSAGE_BYTES;
        let boundary = "é".repeat(limit / 2);
        let mut wire = json!({
            "code": "unavailable", "message": "Request failed",
            "diagnostic": {"code": "failed", "stage": "lookup", "cause": "busy",
                           "retryable": true, "nextAction": "Retry"}
        });
        for field in ["code", "stage", "cause", "nextAction"] {
            wire["diagnostic"][field] = json!(boundary);
            let decoded: ToolError = serde_json::from_value(wire.clone())?;
            assert_eq!(serde_json::to_value(decoded)?, wire);
            for invalid in [format!("{boundary}x"), String::new()] {
                wire["diagnostic"][field] = json!(invalid);
                assert!(
                    serde_json::from_value::<ToolError>(wire.clone()).is_err(),
                    "accepted {field} with {} bytes",
                    invalid.len()
                );
            }
            wire["diagnostic"][field] = json!("valid");
        }
        Ok(())
    }
}

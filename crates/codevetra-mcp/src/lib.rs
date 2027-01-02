//! Bounded Model Context Protocol transport and protocol contracts.
//!
//! The crate deliberately stops at an async [`ToolHandler`] boundary. Product
//! services can be adapted later without allowing MCP transport code to reach
//! through crate boundaries into database or indexing internals.

mod batch;
mod byte_budget;
mod cancellation;
mod error;
mod legacy_text;
mod profile;
mod protocol;
mod revision;
mod tasks;
mod tool;
mod transport;

pub use cancellation::CancellationToken;
pub use error::{
    ConfigError, ErrorCode, ServeError, StableErrorCode, ToolContractError, ToolError,
    ToolErrorCode, ToolErrorDiagnostic,
};
pub use profile::{ToolProfile, ToolProfiles};
pub use protocol::{
    ProtocolServer, RequestId, ServerConfig, ServerLimits, ServerLimitsInput, ServerMetadata,
};
pub use revision::ProtocolRevision;
pub use tasks::{BackgroundJob, BackgroundJobs, JobProgress};
pub use tool::{
    BoxShutdownFuture, BoxToolFuture, TextContent, ToolAnnotations, ToolCall, ToolCallContext,
    ToolDefinition, ToolDefinitionInput, ToolHandler, ToolResult,
};
pub use transport::encode_bounded_json;

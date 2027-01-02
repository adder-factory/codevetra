use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::{
    BackgroundJobs, CancellationToken, ProtocolRevision, ToolContractError, ToolError, ToolProfile,
    ToolProfiles, legacy_text,
};

const MAX_TOOL_NAME_BYTES: usize = 128;
const MAX_TOOL_DESCRIPTION_BYTES: usize = 4_096;
const MAX_TOOL_CEILING_NAMES: usize = 256;

/// Boxed async tool call returned by [`ToolHandler`].
pub type BoxToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ToolResult, ToolError>> + Send + 'a>>;
/// Boxed connection-shutdown reconciliation returned by a tool adapter.
pub type BoxShutdownFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Generic product adapter boundary consumed by the MCP server.
pub trait ToolHandler: Send + Sync + 'static {
    /// Return the immutable tool contracts to validate and advertise.
    fn tools(&self) -> Vec<ToolDefinition>;

    /// Keep a cancelled call admitted until its owned native work is reconciled.
    /// Such handlers must propagate the context and retain bounded work; the
    /// transport preserves their actual completion instead of aborting them.
    fn drain_cancelled_calls(&self) -> bool {
        false
    }

    /// Execute one already envelope-validated call.
    fn call(&self, call: ToolCall, context: ToolCallContext) -> BoxToolFuture<'_>;

    /// The jobs this handler's calls can leave running, when it has any. They
    /// are offered as MCP tasks to clients that understand them.
    fn background_jobs(&self) -> Option<&dyn BackgroundJobs> {
        None
    }

    /// Cancel and reconcile adapter-owned background work before connection exit.
    fn shutdown(&self) -> BoxShutdownFuture<'_> {
        Box::pin(std::future::ready(()))
    }
}

/// One validated MCP tool contract plus internal authorization-profile membership.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_schema: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    annotations: Option<ToolAnnotations>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    metadata: Option<ToolMetadata>,
    #[serde(skip)]
    profiles: ToolProfiles,
    #[serde(skip)]
    read_only_carve_out: bool,
}

/// Client-specific loading hints.
#[derive(Clone, Copy, Debug, Serialize)]
struct ToolMetadata {
    /// Claude Code loads the tool at startup instead of on first search.
    #[serde(rename = "anthropic/alwaysLoad")]
    always_load: bool,
}

/// Raw tool contract collected before validation at the transport boundary.
pub struct ToolDefinitionInput {
    name: String,
    description: String,
    input_schema: Value,
    profiles: ToolProfiles,
}

impl ToolDefinitionInput {
    /// Collect the human/machine contract with the broad default profile.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            profiles: ToolProfiles::ALL,
        }
    }

    /// Restrict the tool to an explicit non-empty profile set before validation.
    #[must_use]
    pub const fn with_profiles(mut self, profiles: ToolProfiles) -> Self {
        self.profiles = profiles;
        self
    }
}

impl ToolDefinition {
    /// Validate and construct a tool contract.
    ///
    /// # Errors
    ///
    /// Returns [`ToolContractError`] when the name, description, input schema,
    /// or profile membership violates the public tool contract.
    pub fn new(input: ToolDefinitionInput) -> Result<Self, ToolContractError> {
        let ToolDefinitionInput {
            name,
            description,
            input_schema,
            profiles,
        } = input;
        validate_name(&name)?;
        if description.is_empty() || description.len() > MAX_TOOL_DESCRIPTION_BYTES {
            return Err(ToolContractError::InvalidDescription);
        }
        validate_object_schema(&input_schema, ToolContractError::InvalidInputSchema)?;
        if profiles.is_empty() {
            return Err(ToolContractError::EmptyProfiles);
        }
        Ok(Self {
            name,
            title: None,
            description,
            input_schema,
            output_schema: None,
            annotations: None,
            metadata: None,
            profiles,
            read_only_carve_out: false,
        })
    }

    /// Replace the profile membership of an already validated tool.
    ///
    /// # Errors
    ///
    /// Returns [`ToolContractError::EmptyProfiles`] for an empty membership.
    pub fn with_profiles(mut self, profiles: ToolProfiles) -> Result<Self, ToolContractError> {
        if profiles.is_empty() {
            return Err(ToolContractError::EmptyProfiles);
        }
        self.profiles = profiles;
        Ok(self)
    }

    /// Attach a compact human-facing title.
    ///
    /// # Errors
    ///
    /// Returns [`ToolContractError::InvalidDescription`] when the title is empty
    /// or exceeds 256 bytes.
    pub fn with_title(mut self, title: impl Into<String>) -> Result<Self, ToolContractError> {
        let title = title.into();
        if title.is_empty() || title.len() > 256 {
            return Err(ToolContractError::InvalidDescription);
        }
        self.title = Some(title);
        Ok(self)
    }

    /// Attach standard MCP behavior hints.
    #[must_use]
    pub fn with_annotations(mut self, annotations: ToolAnnotations) -> Self {
        self.annotations = Some(annotations);
        self
    }

    /// Describe the tool's successful structured result.
    ///
    /// # Errors
    /// Returns an error if the supplied contract is not an object schema.
    pub fn with_output_schema(mut self, schema: Value) -> Result<Self, ToolContractError> {
        validate_object_schema(&schema, ToolContractError::InvalidOutputSchema)?;
        self.output_schema = Some(schema);
        Ok(self)
    }

    /// Keep a mixed read/write family visible in read-only mode. The product
    /// adapter remains responsible for rejecting every mutating call branch.
    #[must_use]
    pub const fn with_read_only_carve_out(mut self) -> Self {
        self.read_only_carve_out = true;
        self
    }

    /// Ask hosts that defer tools to load this one at startup.
    #[must_use]
    pub const fn with_always_load(mut self) -> Self {
        self.metadata = Some(ToolMetadata { always_load: true });
        self
    }

    /// The contract as `revision` defines it: fields of later revisions are
    /// left out.
    #[must_use]
    pub fn for_revision(&self, revision: ProtocolRevision) -> Self {
        let mut tool = self.clone();
        if !revision.has_tool_annotations() {
            tool.annotations = None;
        }
        if !revision.has_structured_tools() {
            tool.title = None;
            tool.output_schema = None;
            tool.metadata = None;
        }
        tool
    }

    /// Whether hosts are asked to load this tool at startup.
    #[must_use]
    pub const fn always_load(&self) -> bool {
        self.metadata.is_some()
    }

    /// Human-facing title, when the tool has one.
    #[must_use]
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Schema of the structured result, when the tool declares one.
    #[must_use]
    pub const fn output_schema(&self) -> Option<&Value> {
        self.output_schema.as_ref()
    }

    /// Canonical programmatic tool name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Bounded human-facing description used by MCP and generated CLI help.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Exact JSON input schema shared by MCP and generated CLI commands.
    #[must_use]
    pub const fn input_schema(&self) -> &Value {
        &self.input_schema
    }

    /// Standard MCP behavior hints used by profile/budget adapters.
    #[must_use]
    pub const fn annotations(&self) -> Option<ToolAnnotations> {
        self.annotations
    }

    /// The profiles that hold this tool.
    #[must_use]
    pub const fn profiles(&self) -> ToolProfiles {
        self.profiles
    }

    /// Whether this definition belongs to one advertised tool profile.
    #[must_use]
    pub const fn included_in(&self, profile: ToolProfile) -> bool {
        self.profiles.includes(profile)
    }

    /// Whether a server with this profile lists the tool. One that `only_reads`
    /// keeps the tools that change nothing and those with a read-only part.
    #[must_use]
    pub fn offered_in(&self, profile: ToolProfile, only_reads: bool) -> bool {
        self.included_in(profile)
            && (!only_reads
                || self
                    .annotations()
                    .is_some_and(|annotations| annotations.read_only_hint == Some(true))
                || self.has_read_only_carve_out())
    }

    /// Whether this mixed family has a product-enforced read-only branch.
    #[must_use]
    pub const fn has_read_only_carve_out(&self) -> bool {
        self.read_only_carve_out
    }
}

/// Standard MCP tool behavior hints.
#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// Whether the tool promises not to mutate its environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// Whether the tool may perform a destructive operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// Whether repeated calls with the same arguments have the same effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// Whether the tool can interact with entities outside the local system.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// Envelope-validated call delivered to the product adapter.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    /// Advertised canonical tool name.
    pub name: String,
    /// JSON object supplied as MCP `arguments`.
    pub arguments: Map<String, Value>,
}

/// Deadline, cooperative cancellation, and inherited authorization ceiling.
#[derive(Clone, Debug)]
pub struct ToolCallContext {
    cancellation: CancellationToken,
    deadline: Instant,
    tool_ceiling: Option<Arc<[String]>>,
    read_only: bool,
}

impl ToolCallContext {
    pub(crate) const fn new(cancellation: CancellationToken, deadline: Instant) -> Self {
        Self {
            cancellation,
            deadline,
            tool_ceiling: None,
            read_only: false,
        }
    }

    /// Build a bounded context for an in-process CLI adapter that reuses the
    /// exact MCP implementation without opening a transport connection.
    #[must_use]
    pub fn local(timeout: std::time::Duration) -> Self {
        let now = Instant::now();
        Self::new(
            CancellationToken::new(),
            now.checked_add(timeout).unwrap_or(now),
        )
    }

    /// Cooperative cancellation probe.
    #[must_use]
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Absolute hard request deadline.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Narrow this request and every nested call to a bounded set of tools.
    /// Repeated narrowing intersects with the inherited ceiling; it cannot
    /// re-enable a tool excluded by a forwarding host.
    ///
    /// # Errors
    ///
    /// Returns [`ToolContractError`] for invalid names or more than 256 names.
    pub fn with_tool_ceiling<'a>(
        mut self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, ToolContractError> {
        let mut allowed = BTreeSet::new();
        for (index, name) in names.into_iter().enumerate() {
            if index >= MAX_TOOL_CEILING_NAMES {
                return Err(ToolContractError::InvalidToolCeiling);
            }
            validate_name(name)?;
            if self.allows_tool(name) {
                allowed.insert(name.to_owned());
            }
        }
        self.tool_ceiling = Some(allowed.into_iter().collect::<Vec<_>>().into());
        Ok(self)
    }

    /// Forbid this request and every nested call to write stored state. Like
    /// the tool ceiling it only narrows: nothing turns it off again.
    #[must_use]
    pub const fn with_read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Whether the caller may not change stored state, not even the records an
    /// adapter keeps about its own calls.
    #[must_use]
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The immutable sorted ceiling to preserve across an owner transport.
    #[must_use]
    pub fn tool_ceiling(&self) -> Option<&[String]> {
        self.tool_ceiling.as_deref()
    }

    /// Whether a tool is within the inherited request ceiling. An adapter must
    /// additionally enforce its own process-lifetime authorization ceiling.
    #[must_use]
    pub fn allows_tool(&self, name: &str) -> bool {
        self.tool_ceiling.as_ref().is_none_or(|allowed| {
            allowed
                .binary_search_by(|candidate| candidate.as_str().cmp(name))
                .is_ok()
        })
    }

    /// Return whether cancellation or the hard deadline has elapsed.
    #[must_use]
    pub fn should_stop(&self) -> bool {
        self.cancellation.is_cancelled() || Instant::now() >= self.deadline
    }
}

/// MCP text content block used by CodeVetra v2's initial tool surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct TextContent {
    #[serde(rename = "type")]
    kind: TextContentKind,
    text: String,
}

impl TextContent {
    /// Construct one text block.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            kind: TextContentKind::Text,
            text: text.into(),
        }
    }
}

/// MCP call result with optional structured output and stable error metadata.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    content: Vec<TextContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<Map<String, Value>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    metadata: Option<BTreeMap<String, String>>,
}

impl ToolResult {
    /// Construct a successful text result.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![TextContent::new(text)],
            structured_content: None,
            is_error: false,
            metadata: None,
        }
    }

    /// Attach structured JSON output matching a tool's future output schema.
    #[must_use]
    pub fn with_structured_content(mut self, content: Map<String, Value>) -> Self {
        self.structured_content = Some(content);
        self
    }

    /// Append a text block while preserving the primary result's wire format.
    #[must_use]
    pub fn with_additional_text(mut self, text: String) -> Self {
        self.content.push(TextContent::new(text));
        self
    }

    /// Mark a successful handoff to a replacement native owner, including on text-only replies.
    #[must_use]
    pub fn with_owner_change(mut self) -> Self {
        self.metadata
            .get_or_insert_default()
            .insert("ownerChanged".to_owned(), "true".to_owned());
        self
    }

    /// Carry secondary text blocks forward when projecting a new primary result.
    #[must_use]
    pub fn with_additional_text_from(mut self, previous: &Self) -> Self {
        self.content
            .extend(previous.content.iter().skip(1).cloned());
        self
    }

    /// First text block for bounded macro composition and privacy-aware trace summaries.
    #[must_use]
    pub fn primary_text(&self) -> Option<&str> {
        self.content.first().map(|content| content.text.as_str())
    }

    /// Secondary messages that accompany the primary Markdown or JSON payload.
    pub fn additional_text(&self) -> impl Iterator<Item = &str> {
        self.content
            .iter()
            .skip(1)
            .map(|content| content.text.as_str())
    }

    /// Structured result payload for native CLI rendering and bounded macro
    /// composition without reparsing a Markdown text projection.
    #[must_use]
    pub fn structured_content(&self) -> Option<&Map<String, Value>> {
        self.structured_content.as_ref()
    }

    /// Borrow the structured payload for a presentation adapter to project
    /// before rendering its matching text block.
    pub fn structured_content_mut(&mut self) -> Option<&mut Map<String, Value>> {
        self.structured_content.as_mut()
    }

    /// Stable code of a tool error, such as `not_found`.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .filter(|_| self.is_error)?
            .get("code")
            .map(String::as_str)
    }

    pub(crate) const fn metadata(&self) -> Option<&BTreeMap<String, String>> {
        self.metadata.as_ref()
    }

    /// Whether this result is an MCP tool-error envelope.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        self.is_error
    }

    /// The result as `revision` defines it. Where the revision has no structured
    /// content, the facts a client needs to continue or to judge freshness move
    /// into a second text block, unless the first one is the same JSON already.
    pub(crate) fn for_revision(mut self, revision: ProtocolRevision) -> Self {
        if revision.has_structured_tools() {
            return self;
        }
        let Some(structured) = self.structured_content.take() else {
            return self;
        };
        let complete = self
            .primary_text()
            .is_some_and(|text| serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok());
        let facts = legacy_text::facts(&structured);
        if complete || facts.is_empty() {
            self
        } else {
            self.with_additional_text(Value::Object(facts).to_string())
        }
    }

    pub(crate) fn from_error(error: &ToolError) -> Self {
        let mut metadata = BTreeMap::new();
        metadata.insert("code".to_owned(), error.code().as_str().to_owned());
        Self {
            content: vec![TextContent::new(error.wire_message())],
            structured_content: error.diagnostic().map(|diagnostic| {
                let mut fields = Map::new();
                fields.insert("error".to_owned(), serde_json::json!(diagnostic));
                fields
            }),
            is_error: true,
            metadata: Some(metadata),
        }
    }
}

fn validate_name(name: &str) -> Result<(), ToolContractError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    valid.ok_or(ToolContractError::InvalidName)
}

fn validate_object_schema(
    schema: &Value,
    invalid: ToolContractError,
) -> Result<(), ToolContractError> {
    let Some(object) = schema.as_object() else {
        return Err(invalid);
    };
    let valid_type = object.get("type").and_then(Value::as_str) == Some("object");
    let valid_properties = object.get("properties").is_none_or(Value::is_object);
    let valid_required = object.get("required").is_none_or(|required| {
        required
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    });
    let valid = valid_type && valid_properties && valid_required;
    valid.ok_or(invalid)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum TextContentKind {
    Text,
}

#[cfg(test)]
mod ceiling_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tool_failure_keeps_diagnostics_in_the_public_payload() -> Result<(), ToolContractError> {
        let error = crate::ToolError::safe(
            crate::ToolErrorCode::Unavailable,
            "context_retrieval_failed: storage timed out",
        )?
        .with_diagnostic(crate::ToolErrorDiagnostic {
            code: "context_retrieval_failed",
            stage: "retrieval",
            cause: "storage_timeout",
            retryable: true,
            next_action: "Retry once",
        });
        let wire = serde_json::to_value(ToolResult::from_error(&error))
            .unwrap_or_else(|error| panic!("serialize tool failure: {error}"));
        assert_eq!(wire["isError"], true);
        assert_eq!(
            wire["structuredContent"]["error"]["code"],
            "context_retrieval_failed"
        );
        assert_eq!(wire["structuredContent"]["error"]["stage"], "retrieval");
        assert_eq!(
            wire["structuredContent"]["error"]["cause"],
            "storage_timeout"
        );
        assert_eq!(wire["structuredContent"]["error"]["retryable"], true);
        assert_eq!(
            wire["structuredContent"]["error"]["nextAction"],
            "Retry once"
        );
        Ok(())
    }

    #[test]
    fn nested_ceilings_intersect_without_changing_deadline_or_cancellation()
    -> Result<(), ToolContractError> {
        let original = ToolCallContext::local(Duration::from_secs(10));
        let narrowed = original.clone().with_tool_ceiling(["find", "session"])?;
        let nested = narrowed.clone().with_tool_ceiling(["admin", "session"])?;
        assert!(original.allows_tool("admin"));
        assert!(narrowed.allows_tool("find"));
        assert!(!narrowed.allows_tool("admin"));
        assert_eq!(
            nested.tool_ceiling(),
            Some(["session".to_owned()].as_slice())
        );
        assert!(!nested.allows_tool("admin"));
        assert!(!nested.allows_tool("find"));
        assert_eq!(nested.deadline(), original.deadline());
        original.cancellation().cancel();
        assert!(nested.should_stop());
        assert!(narrowed.should_stop());
        Ok(())
    }

    #[test]
    fn an_empty_ceiling_denies_all_and_invalid_or_oversized_ceilings_fail_closed()
    -> Result<(), ToolContractError> {
        let context = ToolCallContext::local(Duration::from_secs(10));
        let empty = context.clone().with_tool_ceiling([])?;
        assert!(!empty.allows_tool("find"));
        assert!(!empty.with_tool_ceiling(["find"])?.allows_tool("find"));
        assert!(matches!(
            context.clone().with_tool_ceiling(["bad name"]),
            Err(ToolContractError::InvalidName)
        ));
        assert!(matches!(
            context.with_tool_ceiling(std::iter::repeat_n("find", 257)),
            Err(ToolContractError::InvalidToolCeiling)
        ));
        Ok(())
    }
}

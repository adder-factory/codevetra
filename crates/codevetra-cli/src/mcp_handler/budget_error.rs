//! Only typed native budget failures may cross the internal-error boundary.
use super::{
    RetrievalError, SemanticStorageError, StorageError, ToolError, ToolErrorCode,
    ToolErrorDiagnostic, safe_error,
};
use codevetra_db::NativeBudgetError;

#[derive(Clone, Copy)]
pub(super) enum Failure {
    Limit(&'static str),
    Deadline(&'static str),
    Redacted,
}

impl From<StorageError> for Failure {
    fn from(error: StorageError) -> Self {
        error.native_budget().map_or(Self::Redacted, Self::from)
    }
}

impl From<NativeBudgetError> for Failure {
    fn from(error: NativeBudgetError) -> Self {
        match error {
            NativeBudgetError::Capacity { resource } => Self::Limit(resource),
            NativeBudgetError::Deadline { operation } => Self::Deadline(operation),
        }
    }
}

impl From<RetrievalError> for Failure {
    fn from(error: RetrievalError) -> Self {
        match error {
            RetrievalError::Storage(error) => error.into(),
            RetrievalError::Semantic(error) => error.into(),
            RetrievalError::InvalidInput { .. } => Self::Redacted,
        }
    }
}

impl From<SemanticStorageError> for Failure {
    fn from(error: SemanticStorageError) -> Self {
        match error {
            SemanticStorageError::NativeCapacityExceeded { resource } => Self::Limit(resource),
            SemanticStorageError::StatementTimeout { operation } => Self::Deadline(operation),
            _ => Self::Redacted,
        }
    }
}

impl From<serde_json::Error> for Failure {
    fn from(_: serde_json::Error) -> Self {
        Self::Redacted
    }
}

impl From<codevetra_db::IssueHistoryError> for Failure {
    fn from(error: codevetra_db::IssueHistoryError) -> Self {
        match error {
            codevetra_db::IssueHistoryError::Budget(budget) => budget.into(),
            _ => Self::Redacted,
        }
    }
}

impl From<codevetra_agent::LayerAnalysisError> for Failure {
    fn from(error: codevetra_agent::LayerAnalysisError) -> Self {
        match error {
            codevetra_agent::LayerAnalysisError::Budget(budget) => budget.into(),
            _ => Self::Redacted,
        }
    }
}

impl From<std::num::TryFromIntError> for Failure {
    fn from(_: std::num::TryFromIntError) -> Self {
        Self::Redacted
    }
}

const LEXICAL_ADVICE: &str =
    "Try a narrower query with fewer or rarer terms. For a full scan, try exact name lookup.";

fn lexical_advice(resource: &str) -> &'static str {
    match resource {
        "read_bytes" | "read_rows" => LEXICAL_ADVICE,
        _ => advice(resource),
    }
}

pub(super) fn advice(resource: &str) -> &'static str {
    match resource {
        "lexical_query_terms" => {
            "Use 1 to 32 distinct tokens. To narrow the query, remove words or identifier parts."
        }
        "read_bytes" | "read_rows" => {
            "Try a narrower request. For graph traversal, reduce depth or roots. Output filters cannot shrink a required inventory."
        }
        "lexical_workspace_bytes" => LEXICAL_ADVICE,
        "finding_computation" => "Another finding computation is active. Retry when it finishes.",
        "deadline" | "operation_deadline" | "read_deadline" => {
            "Retry once with a narrower query or smaller scope."
        }
        _ => {
            "A narrower query may not help with this fixed resource limit. Check status and doctor."
        }
    }
}

pub(super) fn section(error: &StorageError, report: serde_json::Value) -> serde_json::Value {
    budget_section(error.native_budget(), report)
}

pub(super) fn budget_section(
    error: Option<NativeBudgetError>,
    mut report: serde_json::Value,
) -> serde_json::Value {
    if let Some(NativeBudgetError::Capacity { resource }) = error {
        report["resource"] = serde_json::json!(resource);
        report["retryGuidance"] = serde_json::json!(advice(resource));
    }
    report
}

pub(super) fn internal_error(error: impl Into<Failure>) -> ToolError {
    diagnostic(error.into(), advice)
}

pub(super) fn lexical_error(error: RetrievalError) -> ToolError {
    diagnostic(error.into(), lexical_advice)
}

fn diagnostic(error: Failure, guidance: fn(&str) -> &'static str) -> ToolError {
    let (code, resource, retryable) = match error {
        Failure::Redacted => return ToolError::internal(),
        Failure::Deadline(label) => {
            let resource = match label {
                "read_deadline" | "operation_deadline" => label,
                _ => "deadline",
            };
            (ToolErrorCode::Timeout, resource, true)
        }
        Failure::Limit("lexical_query_terms") => (
            ToolErrorCode::InvalidArguments,
            "lexical_query_terms",
            false,
        ),
        Failure::Limit(label) => (
            ToolErrorCode::Unavailable,
            label,
            NativeBudgetError::Capacity { resource: label }.retryable(),
        ),
    };
    if resource.is_empty()
        || resource.len() > 64
        || !resource.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
    {
        return ToolError::internal();
    }
    let next_action = guidance(resource);
    safe_error(
        code,
        format!("Native limit reached ({resource}). {next_action}"),
    )
    .with_diagnostic(ToolErrorDiagnostic {
        code: "native_limit_exceeded",
        stage: "storage",
        cause: resource,
        retryable,
        next_action,
    })
}

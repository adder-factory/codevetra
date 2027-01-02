use thiserror::Error;

/// Source-free budget failures that evidence services can retain without
/// forwarding other storage details.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum NativeBudgetError {
    /// A fixed admission or read allowance was exhausted.
    #[error("CodeVetra native storage request exceeded its {resource} limit")]
    Capacity {
        /// Static native resource name.
        resource: &'static str,
    },
    /// The native read ran out of time.
    #[error("CodeVetra native storage request reached its deadline")]
    Deadline {
        /// Static operation label, subject to the public deadline allowlist.
        operation: &'static str,
    },
}

impl NativeBudgetError {
    /// An unchanged request may succeed once the current operation finishes.
    #[must_use]
    pub const fn retryable(self) -> bool {
        match self {
            Self::Deadline { .. } => true,
            Self::Capacity { resource } => matches!(resource.as_bytes(), b"finding_computation"),
        }
    }
}

impl StorageError {
    /// Distinguish timeouts from other named native allowances.
    #[must_use]
    pub fn from_native_limit(resource: &'static str) -> Self {
        match resource {
            "deadline" | "read_deadline" | "operation_deadline" => Self::StatementTimeout {
                operation: resource,
            },
            _ => Self::NativeCapacityExceeded { resource },
        }
    }

    /// Preserve only the bounded cause that can guide a retry.
    #[must_use]
    pub const fn native_budget(&self) -> Option<NativeBudgetError> {
        match *self {
            Self::NativeCapacityExceeded { resource } => {
                Some(NativeBudgetError::Capacity { resource })
            }
            Self::StatementTimeout { operation } => Some(NativeBudgetError::Deadline { operation }),
            _ => None,
        }
    }
}

/// Expected persistence failures with credential-safe public messages.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum StorageError {
    /// An exact immutable key was replayed with different contents.
    #[error("CodeVetra immutable storage key conflicts with durable contents")]
    ImmutableConflict,
    /// A caller supplied an invalid bounded field.
    #[error("invalid {field} in CodeVetra storage request")]
    InvalidInput {
        /// Stable field name; input contents are intentionally omitted.
        field: &'static str,
    },
    /// A database operation failed. Driver text is omitted because it may
    /// contain query data or deployment details.
    #[error("CodeVetra native storage operation failed during {operation}")]
    DatabaseOperation {
        /// Stable operation identifier.
        operation: &'static str,
    },
    /// A bounded statement exceeded its native request deadline.
    #[error("CodeVetra native storage operation timed out during {operation}")]
    StatementTimeout {
        /// Stable operation identifier.
        operation: &'static str,
    },
    /// A native read or admission budget was exhausted without changing data.
    #[error("CodeVetra native storage request exceeded its {resource} limit")]
    NativeCapacityExceeded {
        /// Static resource identifier, never query text or a path.
        resource: &'static str,
    },
    /// Native records or format metadata could not satisfy the typed read contract.
    #[error("CodeVetra native storage record or format contract is invalid")]
    NativeRecordInvalid,
    /// A type-state transition disagreed with durable database state.
    #[error("generation cannot transition from {actual} to {requested}")]
    InvalidGenerationTransition {
        /// State currently stored in native storage.
        actual: String,
        /// State required by this operation.
        requested: &'static str,
    },
    /// A database row contains an identity or enum value this binary cannot parse.
    #[error("CodeVetra native storage data violates the {field} domain contract")]
    CorruptStoredValue {
        /// Stable field name; raw stored contents are intentionally omitted.
        field: &'static str,
    },
    /// A generation token no longer has a corresponding durable row.
    #[error("generation does not exist in the project CodeVetra store")]
    GenerationNotFound,
    /// A newer generation is already visible and cannot be replaced by an
    /// older ready token.
    #[error(
        "generation sequence {candidate_sequence} is not newer than current sequence {current_sequence}"
    )]
    StaleGeneration {
        /// Sequence carried by the ready token.
        candidate_sequence: i64,
        /// Sequence already published for the project.
        current_sequence: i64,
    },
    /// A generation mutation did not hold the current unexpired exact lease token.
    #[error("CodeVetra generation mutation lost its exact native storage lease fence")]
    LeaseFenceLost,
    /// A read stage's expected publication is no longer the project pointer.
    #[error("CodeVetra current generation changed during bounded retrieval")]
    CurrentGenerationChanged,
    /// A generation has no verified immutable BM25 relation.
    #[error("CodeVetra generation search relation is unavailable")]
    SearchRelationUnavailable,
    /// A project reached the hard bound for retained generation search relations.
    #[error("CodeVetra project search relation limit is reached")]
    SearchRelationLimitReached,
    /// A generation spill exhausted its explicit row or logical-byte quota.
    #[error("CodeVetra native generation spill exceeded its {resource} limit")]
    GenerationSpillLimitReached {
        /// Stable quota name; source and database details are intentionally omitted.
        resource: &'static str,
    },
    /// A repeated spill batch disagreed with the already durable deterministic batch.
    #[error("CodeVetra native generation spill batch conflicts with durable state")]
    GenerationSpillConflict,
    /// Cooperative cancellation stopped spill reduction or digest traversal.
    #[error("CodeVetra native generation spill was cancelled")]
    GenerationSpillCancelled,
}

pub(crate) const fn validate_bounded_limit(limit: u16, maximum: u16) -> Result<(), StorageError> {
    if limit == 0 || limit > maximum {
        Err(StorageError::InvalidInput { field: "limit" })
    } else {
        Ok(())
    }
}

pub(crate) fn validate_json_object(
    value: &serde_json::Value,
    maximum_bytes: usize,
    field: &'static str,
) -> Result<(), StorageError> {
    let encoded = serde_json::to_vec(value).map_err(|_| StorageError::InvalidInput { field })?;
    if value.is_object() && encoded.len() <= maximum_bytes {
        Ok(())
    } else {
        Err(StorageError::InvalidInput { field })
    }
}

//! A rejected charge stops the stage immediately. Keep that measurement and
//! admission totals without retaining files, sampling source or replaying work.

use super::{
    BTreeMap, NativePipelineError, NormalizedPath, PipelineFailureReason, PipelineStage,
    SourceLanguage, StageItemFailure,
};
use codevetra_db::{GenerationByteLimit, GenerationCapacity, SourceContribution};
use std::fmt;

/// Redacted charge at a generation bound, with a file only for file-local admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationCapacityFailure {
    /// Exact stage that rejected the charge.
    pub stage: PipelineStage,
    /// Input crossing the bound, when rejection was file-local.
    pub path: Option<NormalizedPath>,
    /// First rejected charge and largest admitted source languages.
    pub capacity: GenerationCapacity,
}

impl fmt::Display for GenerationCapacityFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{} ({})",
            self.stage,
            PipelineFailureReason::GenerationCapacityExceeded,
            self.capacity.usage
        )?;
        if let Some(path) = &self.path {
            write!(
                f,
                " at project-relative path {}",
                path.as_str().escape_debug()
            )?;
        }
        for source in &self.capacity.largest_sources {
            write!(
                f,
                ", {} source {} bytes in {} files",
                source.language.as_str(),
                source.source_bytes,
                source.files
            )?;
        }
        Ok(())
    }
}

impl NativePipelineError {
    pub(super) fn capacity(
        stage: PipelineStage,
        usage: GenerationByteLimit,
        path: Option<NormalizedPath>,
    ) -> Self {
        Self::Capacity(Box::new(GenerationCapacityFailure {
            stage,
            path,
            capacity: GenerationCapacity {
                usage,
                largest_sources: Vec::new(),
            },
        }))
    }

    pub(super) fn with_sources(
        mut self,
        totals: &BTreeMap<SourceLanguage, SourceContribution>,
    ) -> Self {
        if let Self::Capacity(detail) = &mut self {
            // At most one row per registered language. Break ties by stable name.
            let mut sources = totals.values().collect::<Vec<_>>();
            sources.sort_unstable_by_key(|row| {
                (std::cmp::Reverse(row.source_bytes), row.language.as_str())
            });
            detail.capacity.largest_sources = sources
                .into_iter()
                .take(GenerationCapacity::MAXIMUM_CONTRIBUTORS)
                .cloned()
                .collect();
        }
        self
    }
}

/// The stage runner only accepts a unit error, so the ordered fold retains the cause.
#[derive(Debug)]
pub(super) struct ParseRejection(pub(super) NativePipelineError);

impl ParseRejection {
    pub(super) fn measured(needed_bytes: u64, limit_bytes: u64, path: &str) -> Self {
        Self(NativePipelineError::capacity(
            PipelineStage::Parse,
            GenerationByteLimit {
                needed_bytes,
                limit_bytes,
            },
            NormalizedPath::parse(path).ok(),
        ))
    }
}

impl From<StageItemFailure> for ParseRejection {
    fn from(_: StageItemFailure) -> Self {
        Self(NativePipelineError::StageWithReason {
            stage: PipelineStage::Parse,
            reason: PipelineFailureReason::GenerationCapacityExceeded,
        })
    }
}

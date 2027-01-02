//! Record which Git commit a published generation was built from.
//!
//! A linked worktree is compared with that commit. The record is optional evidence:
//! a project without Git, or Git that does not answer in time, never fails an index.

use std::time::Duration;

use codevetra_db::{IndexedCheckout, rocks::StorageRequest};
use codevetra_domain::GenerationId;
use tokio::time::Instant;

use super::RocksProjectRuntime;
use crate::{CodeVetraDatabase, ProjectCancellation, ReviewError, review::GitReader};

/// Longest that describing the checkout may delay the end of one index run.
const MAXIMUM_DURATION: Duration = Duration::from_secs(5);
/// Most changed paths one record names.
const MAXIMUM_CHANGED_PATHS: usize = 2_000;

impl RocksProjectRuntime {
    /// Git state of the indexed sources when this generation does not have one yet.
    pub(super) async fn observe_missing_checkout(
        &self,
        generation: &GenerationId,
        request: &StorageRequest,
    ) -> Option<IndexedCheckout> {
        let recorded = CodeVetraDatabase::with_request(
            request.clone(),
            self.database.indexed_checkout(generation),
        )
        .await;
        if matches!(recorded, Ok(None)) {
            self.observe_checkout(request).await
        } else {
            None
        }
    }

    /// Git state of sources that were read before this call. The caller records it only
    /// after confirming that the sources still match.
    pub(super) async fn observe_checkout(
        &self,
        request: &StorageRequest,
    ) -> Option<IndexedCheckout> {
        let cancellation = ProjectCancellation::new();
        let observation = self.describe_checkout(&cancellation);
        tokio::pin!(observation);
        tokio::select! {
            biased;
            _ = request.stopped() => {
                // Let the running Git command be reaped before giving up.
                cancellation.cancel();
                observation.await
            },
            described = &mut observation => described,
        }
        .ok()
    }

    async fn describe_checkout(
        &self,
        cancellation: &ProjectCancellation,
    ) -> Result<IndexedCheckout, ReviewError> {
        let git = GitReader::within(&self.root, Instant::now() + MAXIMUM_DURATION, cancellation);
        let commit = git.commit_of("HEAD").await?;
        let changed = match git.changes_since(&commit).await {
            Ok(changed) => Some(changed),
            // The commit is known, so record it and that the paths are not.
            Err(ReviewError::GitOutputLimitExceeded | ReviewError::GitOutputInvalid) => None,
            Err(error) => return Err(error),
        };
        IndexedCheckout::new(
            commit,
            changed
                .filter(|changed| changed.len() <= MAXIMUM_CHANGED_PATHS)
                .map(|changed| changed.into_keys().collect()),
        )
        .map_err(|_| ReviewError::GitOutputInvalid)
    }

    pub(super) async fn record_checkout(
        &self,
        generation: &GenerationId,
        checkout: Option<IndexedCheckout>,
        request: &StorageRequest,
    ) {
        let Some(checkout) = checkout else {
            return;
        };
        // A reply states that the indexed commit is unknown when this did not succeed.
        let _recorded = CodeVetraDatabase::with_request(
            request.clone(),
            self.database.record_indexed_checkout(generation, checkout),
        )
        .await;
    }
}

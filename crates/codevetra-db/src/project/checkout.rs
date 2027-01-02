//! The Git checkout whose sources a published generation holds.
//!
//! A linked worktree is compared with the commit its evidence was indexed at. The
//! record belongs to one generation and is replaced with it, so a comparison can never
//! pair one generation's rows with another generation's commit.

use codevetra_domain::{ContentDigest, FileId, GenerationId, NormalizedPath};
use serde::{Deserialize, Serialize};

use crate::{
    DEFAULT_INSIGHT_TIMEOUT, NativeDatabase, StorageError,
    native_database::{decode, encode},
    rocks::{StateAccess, StateNamespace},
};

const KEY: &[u8] = b"indexed-checkout";
/// Most encoded bytes of one record; a longer path list is recorded as unknown.
const MAXIMUM_RECORD_BYTES: u32 = 512 * 1_024;
/// Most file identities one point lookup resolves.
const MAXIMUM_FILE_LOOKUPS: usize = 1_000;
/// Hexadecimal digits of a SHA-1 and of a SHA-256 object name.
const COMMIT_LENGTHS: [usize; 2] = [40, 64];

/// Git state of the indexed checkout when its sources were read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedCheckout {
    commit: String,
    changed_paths: Option<Vec<NormalizedPath>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCheckout {
    generation_id: GenerationId,
    checkout: IndexedCheckout,
}

impl IndexedCheckout {
    /// Describe the indexed sources as a commit plus the paths that differed from it.
    /// `None` records that too many paths differed to name them.
    /// # Errors
    /// Rejects text that is not a full hexadecimal commit name.
    pub fn new(
        commit: String,
        changed_paths: Option<Vec<NormalizedPath>>,
    ) -> Result<Self, StorageError> {
        let checkout = Self {
            commit,
            changed_paths,
        };
        checkout
            .names_a_commit()
            .then_some(checkout)
            .ok_or(StorageError::InvalidInput {
                field: "indexed_checkout",
            })
    }

    /// Full name of the commit that was checked out.
    #[must_use]
    pub fn commit(&self) -> &str {
        &self.commit
    }

    /// Paths whose indexed content may differ from [`Self::commit`], when they are known.
    #[must_use]
    pub fn changed_paths(&self) -> Option<&[NormalizedPath]> {
        self.changed_paths.as_deref()
    }

    fn names_a_commit(&self) -> bool {
        COMMIT_LENGTHS.contains(&self.commit.len())
            && self.commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

impl NativeDatabase {
    /// Keep the Git state of the current generation's sources.
    /// # Errors
    /// Rejects a generation that is no longer current and bounded native write failures.
    pub async fn record_indexed_checkout(
        &self,
        generation: &GenerationId,
        checkout: IndexedCheckout,
    ) -> Result<(), StorageError> {
        let mut record = StoredCheckout {
            generation_id: generation.clone(),
            checkout,
        };
        self.state(
            StateAccess::write(Some(generation.clone()), MAXIMUM_RECORD_BYTES, 1),
            move |transaction, _| {
                let mut bytes = encode(&record)?;
                // Key bytes count towards the same bound, so leave room for them.
                if bytes.len() > MAXIMUM_RECORD_BYTES as usize / 2 {
                    record.checkout.changed_paths = None;
                    bytes = encode(&record)?;
                }
                transaction.put(StateNamespace::Metadata, KEY, bytes)
            },
        )
        .await
    }

    /// Git state recorded for exactly this generation, when there is one.
    /// # Errors
    /// Rejects a generation that is no longer current and malformed or unreadable records.
    pub async fn indexed_checkout(
        &self,
        generation: &GenerationId,
    ) -> Result<Option<IndexedCheckout>, StorageError> {
        let expected = generation.clone();
        self.state_with_timeout(
            StateAccess::read_only(Some(generation.clone())),
            DEFAULT_INSIGHT_TIMEOUT,
            move |transaction, budget| {
                let Some(bytes) = transaction.get(StateNamespace::Metadata, KEY, budget)? else {
                    return Ok(None);
                };
                let record: StoredCheckout = decode(&bytes)?;
                if !record.checkout.names_a_commit() {
                    return Err(crate::rocks::RocksError::Corrupt {
                        field: "indexed_checkout",
                    });
                }
                Ok((record.generation_id == expected).then_some(record.checkout))
            },
        )
        .await
    }

    /// Content hashes that one generation stores for these files, in request order.
    /// # Errors
    /// Rejects too many files, a generation that is no longer current and read failures.
    pub async fn generation_file_hashes(
        &self,
        generation: &GenerationId,
        files: Vec<FileId>,
    ) -> Result<Vec<Option<ContentDigest>>, StorageError> {
        if files.len() > MAXIMUM_FILE_LOOKUPS {
            return Err(StorageError::InvalidInput {
                field: "file_hash_lookup",
            });
        }
        self.graph(generation, DEFAULT_INSIGHT_TIMEOUT, move |graph, budget| {
            files
                .iter()
                .map(|file| Ok(graph.file(file, budget)?.map(|file| file.content_hash)))
                .collect()
        })
        .await
    }
}

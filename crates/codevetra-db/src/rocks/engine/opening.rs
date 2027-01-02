//! One requested native opening carries its path, identity and resource policy.

use super::{
    ACTIVE_KEY, Cache, ContentDigest, DB, FORMAT_KEY, FORMAT_VERSION, Inner, IteratorMode,
    PROJECT_KEY, ProjectStore, Result, RevisionState, RocksError, StorePolicy, WriteBatch,
    database_options, family_names, operation, ownership, private_directory, put_revision,
    shared_cache, staging,
};
use crate::rocks::StorageRequest;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

/// Requested storage configuration, held intact through asynchronous admission.
/// Construction does not validate policy, inspect the filesystem, or acquire ownership.
#[derive(Clone)]
pub struct ProjectOpening {
    pub(in crate::rocks) root: PathBuf,
    pub(in crate::rocks) identity: ContentDigest,
    pub(in crate::rocks) policy: StorePolicy,
    creation: StoreCreation,
}

/// Whether an opening may bring project storage into existence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreCreation {
    /// Create missing storage: an explicit index, initialization or watching host.
    IfMissing,
    /// Fail with [`RocksError::StorageMissing`], also when the storage disappears
    /// between an earlier check and this opening.
    Never,
}

impl ProjectOpening {
    /// Bind requested path, expected project identity and resource limits without I/O.
    /// Opening creates missing storage unless [`Self::with_creation`] forbids it.
    #[must_use]
    pub const fn new(root: PathBuf, identity: ContentDigest, policy: StorePolicy) -> Self {
        Self {
            root,
            identity,
            policy,
            creation: StoreCreation::IfMissing,
        }
    }

    /// Choose whether this opening may create missing storage.
    #[must_use]
    pub const fn with_creation(mut self, creation: StoreCreation) -> Self {
        self.creation = creation;
        self
    }

    pub(in crate::rocks) fn open(&self, control: Option<StorageRequest>) -> Result<ProjectStore> {
        self.open_with_options(control, shared_cache, database_options)
    }

    pub(super) fn open_with_options(
        &self,
        control: Option<StorageRequest>,
        cache_for: impl Fn(StorePolicy) -> Result<Arc<Cache>>,
        options_for: impl FnOnce(
            StorePolicy,
            &Cache,
        ) -> (rocksdb::Options, Vec<rocksdb::ColumnFamilyDescriptor>),
    ) -> Result<ProjectStore> {
        if let Some(control) = &control {
            control.check()?;
        }
        let policy = self.policy.validate()?;
        let root = self
            .root
            .canonicalize()
            .map_err(|_| RocksError::Directory)?;
        if !root.is_dir() {
            return Err(RocksError::Directory);
        }
        #[cfg(windows)]
        let admission = {
            let wait = std::time::Duration::from_secs(2);
            let wait = control.as_ref().map_or(Ok(wait), |request| {
                request
                    .remaining_timeout()
                    .map(|remaining| remaining.min(wait))
            })?;
            codevetra_config::StateAdmission::acquire_until(
                &root,
                std::time::Instant::now() + wait,
            )?
        };
        if let Some(control) = &control {
            control.check()?;
        }
        let state = codevetra_config::prepare_project_state(&root)?;
        // Check the process budget before creating any project state. Existing
        // stores must pass read-only validation before joining the cache.
        let reserved = match ownership::require_storage(&state) {
            Ok(()) => None,
            Err(RocksError::StorageMissing) if self.creation == StoreCreation::IfMissing => {
                Some(cache_for(policy)?)
            }
            Err(error) => return Err(error),
        };
        private_directory(&state)?;
        let primary = ownership::lock_primary(&state)?;
        #[cfg(windows)]
        drop(admission);
        let directory = state.join("data");
        // RocksDB appends slash-separated filenames. Win32 verbatim paths do
        // not normalize those slashes, so use the equivalent ordinary path
        // only when it preserves the exact Windows filename semantics.
        #[cfg(windows)]
        let directory = dunce::simplified(&directory).to_path_buf();
        // Another process may have removed the storage before this one owned it.
        self.admit_directory(&state)?;
        private_directory(&directory)?;
        // Refuse foreign storage before RocksDB can recover a WAL, create a
        // column family, or write its options/log files.
        ownership::admit(&directory, &self.identity)?;
        ownership::validate_native(&directory, &self.identity, policy)?;
        if let Some(control) = &control {
            control.check()?;
        }
        let cache = reserved.map_or_else(|| cache_for(policy), Ok)?;
        let (mut options, families) = options_for(policy, &cache);
        if self.creation == StoreCreation::Never {
            options.create_if_missing(false);
        }
        let database = DB::open_cf_descriptors(&options, &directory, families)
            .map_err(|_| operation("open"))?;
        let store = ProjectStore {
            inner: Arc::new(Inner {
                database,
                _primary: primary,
                _cache: cache,
                identity: self.identity.clone(),
                mutation: RwLock::new(()),
                stripes: std::array::from_fn(|_| Mutex::new(())),
                writer: Mutex::new(None),
                policy,
                #[cfg(test)]
                durable_writes: std::sync::atomic::AtomicU64::new(0),
                #[cfg(test)]
                continued_page_gate: Mutex::new(None),
            }),
            control,
        };
        self.initialize(&store)?;
        Ok(ProjectStore {
            control: None,
            ..store
        })
    }
}

impl ProjectOpening {
    /// Prepare the state directory, or require that it already holds native storage.
    fn admit_directory(&self, state: &Path) -> Result<()> {
        if self.creation == StoreCreation::Never {
            ownership::require_storage(state)?;
        }
        private_directory(state)
    }

    fn initialize(&self, store: &ProjectStore) -> Result<()> {
        let identity = &self.identity;
        let format = store.get_meta(FORMAT_KEY)?;
        let mut batch = WriteBatch::default();
        let meta = store.meta()?;
        if let Some(format) = format {
            if format != FORMAT_VERSION {
                return Err(RocksError::Format);
            }
            if store.get_meta(PROJECT_KEY)?.as_deref() != Some(identity.as_str().as_bytes()) {
                return Err(RocksError::ProjectMismatch);
            }
        } else {
            // A marker alone never permits adoption of unknown native rows.
            for name in family_names() {
                let family = store
                    .inner
                    .database
                    .cf_handle(name)
                    .ok_or(RocksError::Format)?;
                if store
                    .inner
                    .database
                    .iterator_cf(&family, IteratorMode::Start)
                    .next()
                    .is_some()
                {
                    return Err(RocksError::Format);
                }
            }
            batch.put_cf(&meta, FORMAT_KEY, FORMAT_VERSION);
            batch.put_cf(&meta, PROJECT_KEY, identity.as_str());
        }
        if let Some(sequence) = store.optional_sequence(ACTIVE_KEY)? {
            let mut revision = store.revision(sequence)?;
            if !matches!(
                revision.state,
                RevisionState::Staging | RevisionState::Ready
            ) {
                return Err(RocksError::Corrupt {
                    field: "active_revision",
                });
            }
            revision.state = RevisionState::Failed;
            put_revision(&mut batch, &meta, &revision)?;
            batch.delete_cf(&meta, ACTIVE_KEY);
            batch.delete_cf(&meta, staging::byte_count_key(sequence));
            store.clear_claims(&mut batch, sequence)?;
        }
        store.write(&batch)
    }
}

//! Reuse of content observations for unchanged files in query freshness scans.
//!
//! A query checks directory membership and reads every candidate file's metadata.
//! An earlier content hash is reused only when the file's device, inode, size,
//! modification time and status-change time all equal the stamp taken before
//! its bytes were last read, every directory between the project root and the
//! file is a plain directory, and both times preceded that earlier scan by
//! more than the racy-write window. Any later write advances the status-change
//! time, which userspace cannot set, so an equal stamp proves the bytes are the
//! ones already hashed. Index publication and its verification never reuse
//! observations; they always read every byte.

use codevetra_config::ProjectSourceSettings;
use codevetra_domain::{ContentDigest, NormalizedPath};
pub(crate) use codevetra_extract::SourceStamp as FileStamp;
use codevetra_extract::{
    DiscoveredSource, DiscoveryLimits, DiscoveryWitness, QueryDiscovery, RACY_WRITE_WINDOW,
    SourceDiscoveryError, SourceExclusionEvidence, SourceRoot,
};
use std::{
    collections::{HashMap, hash_map::Entry},
    mem::DropGuard,
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime},
};

/// Modeled retained bytes of one owner's observations.
const MAXIMUM_RETAINED_BYTES: usize = 64 * 1_048_576;
/// Modeled bytes of one retained observation beyond its path text.
const OBSERVATION_BYTES: usize = 192;

/// Every input that can change an unchanged file's observation.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ObservationPolicy {
    settings: ProjectSourceSettings,
    excludes: Vec<String>,
    maximum_bytes: usize,
}

impl std::fmt::Debug for ObservationPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObservationPolicy")
            .field("exclusion_count", &self.excludes.len())
            .field("maximum_bytes", &self.maximum_bytes)
            .finish_non_exhaustive()
    }
}

impl ObservationPolicy {
    pub(crate) fn into_settings(self) -> ProjectSourceSettings {
        self.settings
    }

    pub(crate) fn admits_publication(
        &self,
        run_excludes: &[String],
        ceiling: Option<usize>,
    ) -> bool {
        if !codevetra_db::rocks::GraphPublicationInput::valid_stored_admission(
            run_excludes,
            ceiling,
        ) {
            return false;
        }
        let configured = self
            .settings
            .maximum_file_bytes()
            .unwrap_or(crate::DEFAULT_MAX_SOURCE_BYTES);
        if self.maximum_bytes != ceiling.map_or(configured, |limit| limit.min(configured)) {
            return false;
        }
        let effective = self.settings.excludes().iter().chain(run_excludes);
        // Discovery compiles positive and negated globs into independent sets.
        effective.clone().eq(&self.excludes)
            || (codevetra_extract::DiscoveryPolicy::validate_exclusion_bounds(
                self.settings.excludes(),
                run_excludes,
            )
            .is_ok()
                && effective.collect::<std::collections::BTreeSet<_>>()
                    == self.excludes.iter().collect())
    }

    pub(crate) fn new(
        settings: ProjectSourceSettings,
        excludes: Vec<String>,
        maximum_bytes: usize,
    ) -> Self {
        Self {
            settings,
            excludes,
            maximum_bytes,
        }
    }
}

/// One request owns one source namespace. Concurrent consumers initialize it
/// on the supervised blocking workers. Every later consumer verifies its fixed
/// directory inventory with live rules before reading any source.
#[derive(Default)]
pub(crate) struct QuerySourceScope {
    state: Mutex<ScopeState>,
    published: Condvar,
    #[cfg(test)]
    before_validation: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    discoveries: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl QuerySourceScope {
    pub(crate) fn before_next_validation(&self, action: impl FnOnce() + Send + 'static) {
        *self
            .before_validation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(action));
    }

    pub(crate) fn discovery_count(&self) -> usize {
        self.discoveries.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[derive(Default)]
enum ScopeState {
    #[default]
    Empty,
    Initializing,
    Ready(Result<Arc<ScopedSource>, crate::ProjectError>),
}

struct ScopedSource {
    policy: ObservationPolicy,
    witness: DiscoveryWitness,
}

impl QuerySourceScope {
    /// Only blocking workers wait here. An initializer leaves the critical
    /// section before it observes the checkout; waiters retain their own stop.
    fn claim(
        &self,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<Option<Arc<ScopedSource>>, crate::ProjectError> {
        loop {
            if cancelled() {
                return Err(crate::ProjectError::RequestCancelled);
            }
            let mut state = self
                .state
                .lock()
                .map_err(|_| crate::ProjectError::SourceScanFailed)?;
            match &*state {
                ScopeState::Empty => {
                    *state = ScopeState::Initializing;
                    return Ok(None);
                }
                ScopeState::Ready(result) => return result.clone().map(Some),
                ScopeState::Initializing => {
                    drop(
                        self.published
                            .wait_timeout(state, Duration::from_millis(10))
                            .map_err(|_| crate::ProjectError::SourceScanFailed)?,
                    );
                }
            }
        }
    }

    fn publish(&self, result: Result<Arc<ScopedSource>, crate::ProjectError>) {
        // The only poisoned state that can reach here is a failed initializer.
        // Readers of a poisoned lock keep reporting a source-scan failure.
        if let Ok(mut state) = self.state.lock() {
            *state = ScopeState::Ready(result);
        }
        self.published.notify_all();
    }

    fn files(
        &self,
        current: &QueryDiscovery,
        policy: &ObservationPolicy,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<
        (
            Vec<DiscoveredSource>,
            SourceExclusionEvidence,
            QueryDiscovery,
        ),
        crate::ProjectError,
    > {
        if let Some(recorded) = self.claim(&mut cancelled)? {
            if &recorded.policy != policy {
                return Err(crate::ProjectError::QuerySourceChanged);
            }
            #[cfg(test)]
            {
                let action = self
                    .before_validation
                    .lock()
                    .map_err(|_| crate::ProjectError::SourceScanFailed)?
                    .take();
                if let Some(action) = action {
                    action();
                }
            }
            return current
                .verify(&recorded.witness, cancelled)
                .map_err(query_scan_error);
        }
        let fallback = DropGuard::new(self, |scope| {
            scope.publish(Err(crate::ProjectError::SourceScanFailed));
        });
        #[cfg(test)]
        self.discoveries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let result = match current.observe(cancelled).map_err(query_scan_error) {
            Ok((files, exclusions, next, witness)) => {
                self.publish(Ok(Arc::new(ScopedSource {
                    policy: policy.clone(),
                    witness,
                })));
                Ok((files, exclusions, next))
            }
            Err(error) => {
                self.publish(Err(error.clone()));
                Err(error)
            }
        };
        DropGuard::dismiss(fallback);
        result
    }
}

fn query_scan_error(error: SourceDiscoveryError) -> crate::ProjectError {
    match error {
        SourceDiscoveryError::Changed => crate::ProjectError::QuerySourceChanged,
        SourceDiscoveryError::Cancelled => crate::ProjectError::RequestCancelled,
        other => super::discovery_error(other),
    }
}

/// One admitted file's content observation and the stamp taken before reading it.
#[derive(Clone)]
pub(crate) struct ObservedFile {
    pub(crate) stamp: FileStamp,
    pub(crate) hash: ContentDigest,
    pub(crate) bytes: u64,
    pub(crate) v1: bool,
}

/// Settled observations of one complete scan under one source policy.
pub(crate) struct ObservedSources {
    policy: ObservationPolicy,
    discovery: Option<QueryDiscovery>,
    files: HashMap<NormalizedPath, ObservedFile>,
    retained_bytes: usize,
    maximum_retained_bytes: usize,
}

impl ObservedSources {
    /// An empty set that records observations made under `policy`.
    pub(crate) fn new(policy: ObservationPolicy) -> Self {
        Self {
            policy,
            files: HashMap::new(),
            discovery: None,
            retained_bytes: 0,
            maximum_retained_bytes: MAXIMUM_RETAINED_BYTES,
        }
    }

    /// Replace one recorded hash to prove a later scan reused it.
    #[cfg(all(test, unix))]
    pub(crate) fn forge_hash(&mut self, path: &NormalizedPath, hash: ContentDigest) -> bool {
        self.files
            .get_mut(path)
            .map(|file| file.hash = hash)
            .is_some()
    }

    /// `latest` only when it was observed under exactly `policy`.
    pub(crate) fn matching(
        latest: Option<Arc<Self>>,
        policy: &ObservationPolicy,
    ) -> Option<Arc<Self>> {
        latest.filter(|latest| &latest.policy == policy)
    }

    pub(crate) fn discover(
        &mut self,
        previous: Option<&Self>,
        root: &SourceRoot,
        limits: DiscoveryLimits,
        scope: Option<&QuerySourceScope>,
        cancelled: impl FnMut() -> bool,
    ) -> Result<
        (
            Vec<DiscoveredSource>,
            codevetra_extract::SourceExclusionEvidence,
        ),
        crate::ProjectError,
    > {
        let empty;
        let reuse = self.policy.settings.reuse_query_directory_listings();
        let discovery = match previous
            .filter(|_| reuse)
            .and_then(|prior| prior.discovery.as_ref())
        {
            Some(cached) if cached.matches_root(root, limits) => cached,
            _ => {
                empty = QueryDiscovery::with_listing_reuse(root.clone(), limits, reuse);
                &empty
            }
        };
        let (files, evidence, next) = match scope {
            Some(scope) => scope.files(discovery, &self.policy, cancelled)?,
            None => discovery.discover(cancelled).map_err(query_scan_error)?,
        };
        self.retained_bytes = next.retained_bytes();
        self.discovery = reuse.then_some(next);
        Ok((files, evidence))
    }

    /// Retain one settled observation while the modeled bound allows it.
    pub(crate) fn record(&mut self, path: NormalizedPath, file: ObservedFile) {
        let bytes = path.as_str().len().saturating_add(OBSERVATION_BYTES);
        if self.retained_bytes.saturating_add(bytes) > self.maximum_retained_bytes {
            return;
        }
        if let Entry::Vacant(slot) = self.files.entry(path) {
            slot.insert(file);
            self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        }
    }

    fn get(&self, path: &NormalizedPath, stamp: &FileStamp) -> Option<&ObservedFile> {
        self.files.get(path).filter(|file| &file.stamp == stamp)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn len(&self) -> usize {
        self.files.len()
    }
}

/// The latest complete observation set of one project owner.
#[derive(Default)]
pub(crate) struct ObservationCache(Mutex<Option<Arc<ObservedSources>>>);

impl ObservationCache {
    pub(crate) fn latest(&self) -> Option<Arc<ObservedSources>> {
        self.0.lock().ok().and_then(|latest| latest.clone())
    }

    pub(crate) fn replace(&self, next: ObservedSources) {
        let next = Arc::new(next);
        let previous = self
            .0
            .lock()
            .ok()
            .and_then(|mut latest| latest.replace(next));
        drop(previous);
    }
}

/// One scan's view of earlier observations and of plain source directories.
pub(crate) struct ObservationReuse<'a> {
    root: &'a Path,
    previous: Option<&'a ObservedSources>,
    cutoff: Option<SystemTime>,
    plain_directories: HashMap<String, bool>,
}

impl<'a> ObservationReuse<'a> {
    /// Fix the racy-write cutoff before any file in this scan is stamped and
    /// verify every source directory below the root is not a symlink.
    pub(crate) fn new(
        root: &'a Path,
        previous: Option<&'a ObservedSources>,
        files: &[DiscoveredSource],
    ) -> Self {
        let cutoff = SystemTime::now().checked_sub(RACY_WRITE_WINDOW);
        let mut reuse = Self {
            root,
            previous,
            cutoff,
            plain_directories: HashMap::new(),
        };
        for file in files {
            if let Some((parent, _)) = file.path().as_str().rsplit_once('/') {
                reuse.verify_directory(parent);
            }
        }
        reuse
    }

    fn verify_directory(&mut self, directory: &str) -> bool {
        if let Some(plain) = self.plain_directories.get(directory) {
            return *plain;
        }
        let parent_plain = directory
            .rsplit_once('/')
            .is_none_or(|(parent, _)| self.verify_directory(parent));
        let plain = parent_plain
            && std::fs::symlink_metadata(self.root.join(directory))
                .is_ok_and(|metadata| metadata.file_type().is_dir());
        self.plain_directories.insert(directory.to_owned(), plain);
        plain
    }

    /// A settled stamp for a file below plain directories, or `None` when its
    /// bytes must be read without recording the observation.
    pub(crate) fn stamp(&self, path: &NormalizedPath) -> Option<FileStamp> {
        let plain = path
            .as_str()
            .rsplit_once('/')
            .is_none_or(|(parent, _)| self.plain_directories.get(parent) == Some(&true));
        if !plain {
            return None;
        }
        FileStamp::read(&self.root.join(path.as_str()))
            .filter(|stamp| self.cutoff.is_some_and(|cutoff| stamp.settled(cutoff)))
    }

    /// The earlier observation of exactly this stamped file, if any.
    pub(crate) fn previous(
        &self,
        path: &NormalizedPath,
        stamp: &FileStamp,
    ) -> Option<&ObservedFile> {
        self.previous?.get(path, stamp)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn policy(maximum_bytes: usize) -> ObservationPolicy {
        ObservationPolicy::new(ProjectSourceSettings::default(), Vec::new(), maximum_bytes)
    }

    #[test]
    fn request_coordination_is_unlocked_during_discovery_and_verification()
    -> Result<(), Box<dyn std::error::Error>> {
        let fixture = tempfile::tempdir()?;
        std::fs::write(fixture.path().join("lib.rs"), "pub fn example() {}\n")?;
        let discovery = QueryDiscovery::new(
            SourceRoot::open(fixture.path())?,
            DiscoveryLimits::new(32, 65536)?,
        );
        let scope = QuerySourceScope::default();
        for _ in 0..2 {
            scope.files(&discovery, &policy(128), || {
                assert!(
                    scope.state.try_lock().is_ok(),
                    "request lock held at source I/O checkpoint"
                );
                false
            })?;
        }
        assert_eq!(scope.discovery_count(), 1);
        Ok(())
    }

    #[test]
    fn a_waiting_consumer_can_cancel_while_the_initializer_is_reading()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let discovery = QueryDiscovery::new(
            SourceRoot::open(root.path())?,
            DiscoveryLimits::new(10, 65_536)?,
        );
        let scope = QuerySourceScope::default();
        let policy = policy(128);
        std::thread::scope(|threads| -> Result<(), Box<dyn std::error::Error>> {
            let (started, reading) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let (scope, policy, discovery) = (&scope, &policy, &discovery);
            let initializer = threads.spawn(move || {
                let mut started = Some(started);
                scope
                    .files(discovery, policy, || {
                        if scope.discovery_count() == 1
                            && let Some(started) = started.take()
                        {
                            return started.send(()).is_err()
                                || resume.recv_timeout(Duration::from_secs(5)).is_err();
                        }
                        false
                    })
                    .map(|_| ())
            });
            reading.recv_timeout(Duration::from_secs(5))?;
            let mut checks = 0;
            let result = scope.files(discovery, policy, || {
                checks += 1;
                checks > 1
            });
            release.send(())?;
            initializer.join().map_err(|_| "initializer panicked")??;
            assert!(matches!(result, Err(crate::ProjectError::RequestCancelled)));
            scope.files(discovery, policy, || false)?;
            assert_eq!(scope.discovery_count(), 1);
            Ok(())
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changing_query_directory_reuse_takes_effect_without_reindexing()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("lib.rs"), "fn example() {}\n")?;
        let runtime = crate::ProjectRuntime::open(root.path()).await?;
        runtime.index(crate::IndexOptions::default()).await?;
        let fresh = || runtime.freshness_status(crate::ProjectCancellation::new());
        let original = fresh().await?;
        assert!(original.fresh);
        let has_directory_cache = || {
            let cache = runtime.native.observations.clone();
            tokio::task::spawn_blocking(move || cache.latest().map(|set| set.discovery.is_some()))
        };
        assert_eq!(has_directory_cache().await?, Some(true));
        let config = root.path().join(".codevetra/config.json");
        std::fs::write(&config, r#"{"reuseQueryDirectoryListings":false}"#)?;
        let full = fresh().await?;
        assert!(full.fresh);
        assert_eq!(full.live_source_revision, original.live_source_revision);
        assert_eq!(has_directory_cache().await?, Some(false));
        let changed = root.path().join("new.rs");
        std::fs::write(&changed, "fn new() {}\n")?;
        assert!(!fresh().await?.fresh);
        std::fs::remove_file(changed)?;
        assert!(fresh().await?.fresh);
        std::fs::write(&config, r#"{"reuseQueryDirectoryListings":true}"#)?;
        assert!(fresh().await?.fresh);
        assert_eq!(has_directory_cache().await?, Some(true));
        Ok(())
    }

    #[test]
    fn equivalent_exclusions_cannot_hide_invalid_replacement_admission() {
        let one = "a".repeat(4096);
        let observed = ObservationPolicy::new(
            ProjectSourceSettings::default(),
            vec![one.clone()],
            crate::DEFAULT_MAX_SOURCE_BYTES,
        );
        assert!(observed.admits_publication(std::slice::from_ref(&one), None));
        assert!(!observed.admits_publication(
            std::slice::from_ref(&one),
            Some(crate::DEFAULT_MAX_SOURCE_BYTES + 1)
        ));
        assert!(!observed.admits_publication(std::slice::from_ref(&one), Some(0)));
        assert!(!observed.admits_publication(&vec![one; 1025], None));
        let pattern = "b".repeat(1010);
        let slots = ObservationPolicy::new(
            ProjectSourceSettings::default(),
            vec![pattern.clone()],
            crate::DEFAULT_MAX_SOURCE_BYTES,
        );
        assert!(!slots.admits_publication(&vec![pattern; 4096], None));
        let repeated = ObservationPolicy::new(
            ProjectSourceSettings::default(),
            vec!["x".into()],
            crate::DEFAULT_MAX_SOURCE_BYTES,
        );
        assert!(!repeated.admits_publication(&vec!["x".into(); 4097], None));
    }

    #[test]
    fn a_recent_write_is_never_settled_and_a_changed_policy_drops_reuse()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("src"))?;
        std::fs::write(root.path().join("src/a.rs"), "pub fn a() {}\n")?;
        let files = vec![DiscoveredSource::new(
            NormalizedPath::parse("src/a.rs")?,
            14,
        )];
        let reuse = ObservationReuse {
            cutoff: Some(std::fs::metadata(root.path().join("src/a.rs"))?.modified()?),
            ..ObservationReuse::new(root.path(), None, &files)
        };
        // A stamp at the cutoff is racy even if the test is descheduled.
        assert_eq!(reuse.stamp(files[0].path()), None);
        let latest = Arc::new(ObservedSources::new(policy(10)));
        assert!(ObservedSources::matching(Some(Arc::clone(&latest)), &policy(10)).is_some());
        assert!(ObservedSources::matching(Some(latest), &policy(11)).is_none());
        Ok(())
    }

    #[test]
    fn stamps_change_with_any_rewrite_and_symlinked_directories_are_never_stamped()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("src"))?;
        std::fs::write(root.path().join("src/a.rs"), "pub fn a() {}\n")?;
        std::fs::write(outside.path().join("b.rs"), "pub fn b() {}\n")?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("linked"))?;
        let file = root.path().join("src/a.rs");
        let before = FileStamp::read(&file).ok_or("no stamp")?;
        let linked = FileStamp::read(&outside.path().join("b.rs")).ok_or("no target stamp")?;
        super::super::settled_stamps::settled_cutoff(RACY_WRITE_WINDOW, |cutoff| {
            before.settled(cutoff) && linked.settled(cutoff)
        })?;
        let files = vec![
            DiscoveredSource::new(NormalizedPath::parse("src/a.rs")?, 14),
            DiscoveredSource::new(NormalizedPath::parse("linked/b.rs")?, 14),
        ];
        let reuse = ObservationReuse::new(root.path(), None, &files);
        assert!(reuse.stamp(files[0].path()).is_some());
        assert_eq!(reuse.stamp(files[1].path()), None);
        // Keep inode, size and mtime fixed so only ctime can invalidate the hash.
        let modified = std::fs::metadata(&file)?.modified()?;
        std::fs::write(&file, "pub fn b() {}\n")?;
        std::fs::File::open(&file)?.set_modified(modified)?;
        assert_eq!(std::fs::metadata(&file)?.modified()?, modified);
        assert_ne!(before, FileStamp::read(&file).ok_or("no stamp")?);
        Ok(())
    }

    #[test]
    fn only_an_identical_stamp_reuses_an_observation_and_retention_is_bounded()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("a.rs"), "pub fn a() {}\n")?;
        let path = NormalizedPath::parse("a.rs")?;
        let stamp = FileStamp::read(&root.path().join("a.rs")).ok_or("no stamp")?;
        let observed = ObservedFile {
            stamp,
            hash: ContentDigest::from_bytes([7; 32]),
            bytes: 14,
            v1: true,
        };
        let mut sources = ObservedSources::new(policy(10));
        sources.record(path.clone(), observed.clone());
        let files = vec![DiscoveredSource::new(path.clone(), 14)];
        let reuse = ObservationReuse::new(root.path(), Some(&sources), &files);
        assert!(reuse.previous(&path, &stamp).is_some());
        std::fs::write(root.path().join("b.rs"), "pub fn a() {}\n")?;
        let moved = FileStamp::read(&root.path().join("b.rs")).ok_or("no stamp")?;
        assert!(reuse.previous(&path, &moved).is_none());
        let mut bounded = ObservedSources::new(policy(10));
        assert_eq!(bounded.maximum_retained_bytes, MAXIMUM_RETAINED_BYTES);
        bounded.maximum_retained_bytes = 3 * (OBSERVATION_BYTES + 8);
        for index in 0..5 {
            bounded.record(
                NormalizedPath::parse(&format!("f{index}.rs"))?,
                observed.clone(),
            );
        }
        assert_eq!(bounded.len(), 3);
        assert!(bounded.retained_bytes <= bounded.maximum_retained_bytes);
        Ok(())
    }
}

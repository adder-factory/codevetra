//! Joined, bounded source hashing. Query scans recheck the namespace and may
//! reuse hashes for settled files. Publication observes every byte afresh.

#[cfg(all(test, unix))]
#[path = "../../codevetra-extract/test_support/settled_stamps.rs"]
mod settled_stamps;

mod audit;
mod observed;
pub(crate) use audit::{AuditCorpus, AuditManifest};

pub(crate) use observed::{
    ObservationCache, ObservationPolicy, ObservationReuse, ObservedFile, ObservedSources,
    QuerySourceScope,
};

use super::{ProjectError, oversized_source_digest};
use codevetra_domain::{ContentDigest, NormalizedPath, SourceLanguage};
use codevetra_extract::{
    DiscoveredSource, SourceLimits, SourceReadError, SourceReadOptions, SourceRoot,
};
use std::{
    collections::BTreeSet,
    sync::{Mutex, mpsc},
};

/// A changed checkout proves the query is stale but supplies no verified live bytes.
pub(super) fn stable_query_source<T>(
    source: Result<T, ProjectError>,
) -> Result<Option<T>, ProjectError> {
    match source {
        Ok(observation) => Ok(Some(observation)),
        Err(ProjectError::QuerySourceChanged) => Ok(None),
        Err(error) => Err(error),
    }
}

// A listed regular file was within the byte ceiling. An absence or replacement
// at its actual read is source drift, even if the pathname is restored.
fn listed_source<T>(
    path: &NormalizedPath,
    source: Result<Option<T>, SourceReadError>,
    query: bool,
) -> Result<Option<T>, ProjectError> {
    match source {
        Ok(Some(snapshot)) => Ok(Some(snapshot)),
        Err(SourceReadError::UnsupportedLanguage) => Ok(None),
        Ok(None) | Err(SourceReadError::NotRegularFile | SourceReadError::SourceTooLarge)
            if query =>
        {
            Err(ProjectError::QuerySourceChanged)
        }
        Err(SourceReadError::Cancelled) if query => Err(ProjectError::RequestCancelled),
        Ok(None) | Err(_) => Err(ProjectError::SourceReadFailed {
            path: path.clone(),
            cause: source.err().unwrap_or(SourceReadError::Missing),
        }),
    }
}

pub(crate) fn discovery_error(
    error: codevetra_extract::SourceDiscoveryError,
) -> crate::ProjectError {
    match error {
        codevetra_extract::SourceDiscoveryError::IgnoreMarkerTooLarge(marker) => {
            crate::ProjectError::IgnoreMarkerTooLarge(marker)
        }
        other => crate::ProjectError::SourceDiscoveryFailed(other),
    }
}

pub(super) struct HashScan<'a> {
    pub(super) root: &'a SourceRoot,
    pub(super) files: &'a [DiscoveredSource],
    pub(super) limits: SourceLimits,
    pub(super) maximum_bytes: usize,
    pub(super) retain_native: bool,
    /// Stamp query files. A requested capture always reads its exact bytes.
    pub(super) reuse: Option<&'a ObservationReuse<'a>>,
}

const HASH_WORKERS: usize = 4;
const HASH_CHANNEL_CAPACITY: usize = 8;
const PARALLEL_MINIMUM_FILES: usize = 32;
const PARALLEL_MAXIMUM_FILE_BYTES: usize = 8 * 1_048_576;

pub(super) struct CaptureSink<'a> {
    pub(super) paths: &'a BTreeSet<NormalizedPath>,
    pub(super) captures: &'a mut super::SourceCaptures,
}

impl CaptureSink<'_> {
    fn capture(
        &mut self,
        file: &DiscoveredSource,
        snapshot: &codevetra_extract::SourceSnapshot,
    ) -> Result<(), ProjectError> {
        if self.paths.contains(file.path()) {
            self.captures.insert(file.path(), snapshot)?;
        }
        Ok(())
    }
}

pub(super) struct Observation {
    pub(super) path: NormalizedPath,
    pub(super) hash: ContentDigest,
    pub(super) bytes: u64,
    pub(super) admitted: bool,
    pub(super) v1: bool,
    pub(super) native: Option<codevetra_indexer::NativeObservedFile>,
    /// Settled pre-read stamp when this scan records observations.
    pub(super) stamp: Option<observed::FileStamp>,
}

impl Observation {
    /// Retain this settled observation for the next freshness scan.
    pub(super) fn record_into(&self, next: Option<&mut ObservedSources>) {
        if let (Some(next), Some(stamp)) = (next, self.stamp) {
            next.record(
                self.path.clone(),
                ObservedFile {
                    stamp,
                    hash: self.hash.clone(),
                    bytes: self.bytes,
                    v1: self.v1,
                },
            );
        }
    }
}

/// Discard incomplete observations and rediscover after a concurrent edit.
/// The caller retains the original deadline/cancellation across all attempts.
pub(super) fn retry_complete_scan<T>(
    scan: impl FnMut() -> Result<T, ProjectError>,
) -> Result<T, ProjectError> {
    observed_scan(None, scan)
}

pub(super) fn observed_scan<T>(
    observer: Option<&dyn crate::NativeIndexObserver>,
    mut scan: impl FnMut() -> Result<T, ProjectError>,
) -> Result<T, ProjectError> {
    let mut interrupted = 0;
    for attempt in 0..3 {
        match scan() {
            Err(ProjectError::SourceReadFailed { cause, .. }) if attempt < 2 => {
                interrupted += u64::from(cause.may_be_edit());
            }
            Err(ProjectError::SourceScanFailed | ProjectError::SourceDiscoveryFailed(_))
                if attempt < 2 => {}
            Ok(value) => {
                if let Some(observer) = observer {
                    observer.recovered_reads(interrupted);
                }
                return Ok(value);
            }
            Err(error) => return Err(error),
        }
    }
    Err(ProjectError::SourceScanFailed)
}

impl HashScan<'_> {
    pub(super) fn read_sources<Cancel>(
        mut self,
        cancelled: &mut Cancel,
        mut capture: CaptureSink<'_>,
        mut observe: impl FnMut(Observation) -> Result<(), ProjectError>,
    ) -> Result<(), ProjectError>
    where
        Cancel: FnMut() -> bool + Send,
    {
        let parallel = capture.paths.is_empty()
            && self.files.len() >= PARALLEL_MINIMUM_FILES
            && self
                .files
                .iter()
                .all(|file| file.byte_size() <= PARALLEL_MAXIMUM_FILE_BYTES as u64);
        if parallel {
            self.limits =
                super::source_limits_with_max(self.maximum_bytes.min(PARALLEL_MAXIMUM_FILE_BYTES))?;
            return self.read_hashes(cancelled, observe);
        }
        for file in self.files {
            if let Some(observation) = self.read_one(
                file,
                capture.paths.contains(file.path()),
                &mut *cancelled,
                |snapshot| capture.capture(file, snapshot),
            )? {
                observe(observation)?;
            }
        }
        Ok(())
    }

    fn read_hashes<Cancel>(
        &self,
        cancelled: &mut Cancel,
        observe: impl FnMut(Observation) -> Result<(), ProjectError>,
    ) -> Result<(), ProjectError>
    where
        Cancel: FnMut() -> bool + Send,
    {
        // Four source buffers retain at most 32 MiB. Each producer can retain only
        // eight compact observations; strided reduction preserves manifest order.
        let cancellation = Mutex::new(cancelled);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut receivers = Vec::new();
            for worker in 0..HASH_WORKERS {
                let (sender, receiver) = mpsc::sync_channel(HASH_CHANNEL_CAPACITY);
                receivers.push(receiver);
                let cancellation = &cancellation;
                if let Ok(handle) = std::thread::Builder::new()
                    .name("codevetra-source-hash".into())
                    .spawn_scoped(scope, move || {
                        self.hash_files(worker, cancellation, &sender);
                    })
                {
                    handles.push(handle);
                } else {
                    drop(receivers);
                    join_hash_workers(handles)?;
                    return Err(ProjectError::SourceScanFailed);
                }
            }
            let result = observe_hashes(&receivers, self.files.len(), observe);
            drop(receivers);
            join_hash_workers(handles)?;
            result
        })
    }

    fn hash_files<Cancel>(
        &self,
        worker: usize,
        cancellation: &Mutex<&mut Cancel>,
        sender: &mpsc::SyncSender<HashResult>,
    ) where
        Cancel: FnMut() -> bool + Send,
    {
        for file in self.files.iter().skip(worker).step_by(HASH_WORKERS) {
            let stopped = || cancellation.lock().map_or(true, |mut check| check());
            let value = self.read_one(file, false, stopped, |_| Ok(()));
            let failed = value.is_err();
            if sender.send(value).is_err() || failed {
                break;
            }
        }
    }

    fn read_one(
        &self,
        file: &DiscoveredSource,
        capture_bytes: bool,
        mut cancelled: impl FnMut() -> bool,
        mut capture: impl FnMut(&codevetra_extract::SourceSnapshot) -> Result<(), ProjectError>,
    ) -> Result<Option<Observation>, ProjectError> {
        if cancelled() {
            return Err(ProjectError::SourceScanFailed);
        }
        if file.byte_size() > self.maximum_bytes as u64 {
            return Ok(Some(Observation {
                path: file.path().clone(),
                hash: oversized_source_digest(file),
                bytes: 0,
                admitted: false,
                v1: SourceLanguage::is_v1_candidate_path(file.path().as_str()),
                native: None,
                stamp: None,
            }));
        }
        // The stamp precedes the read: a write during the read changes the next stamp.
        let stamp = self.reuse.and_then(|reuse| reuse.stamp(file.path()));
        if !capture_bytes
            && let (Some(reuse), Some(stamp)) = (self.reuse, stamp)
            && let Some(previous) = reuse.previous(file.path(), &stamp)
        {
            return Ok(Some(Observation {
                path: file.path().clone(),
                hash: previous.hash.clone(),
                bytes: previous.bytes,
                admitted: true,
                v1: previous.v1,
                native: None,
                stamp: Some(stamp),
            }));
        }
        let Some(snapshot) = listed_source(
            file.path(),
            self.root.read_listed_with_cancellation(
                file.path(),
                SourceReadOptions::new(self.limits, &mut cancelled),
            ),
            self.reuse.is_some(),
        )?
        else {
            return Ok(None);
        };
        capture(&snapshot)?;
        Ok(Some(Observation {
            path: file.path().clone(),
            hash: snapshot.content_hash().clone(),
            bytes: snapshot.byte_size(),
            admitted: true,
            v1: SourceLanguage::for_v1_normalized_path_with_source(
                file.path().as_str(),
                snapshot.source(),
            )
            .is_some(),
            native: self
                .retain_native
                .then(|| codevetra_indexer::NativeObservedFile::from_snapshot(&snapshot)),
            stamp,
        }))
    }
}

type HashResult = Result<Option<Observation>, ProjectError>;

fn observe_hashes(
    receivers: &[mpsc::Receiver<HashResult>],
    files: usize,
    mut observe: impl FnMut(Observation) -> Result<(), ProjectError>,
) -> Result<(), ProjectError> {
    for index in 0..files {
        if let Some(observation) = receivers[index % HASH_WORKERS]
            .recv()
            .map_err(|_| ProjectError::SourceScanFailed)??
        {
            observe(observation)?;
        }
    }
    Ok(())
}

fn join_hash_workers(
    handles: Vec<std::thread::ScopedJoinHandle<'_, ()>>,
) -> Result<(), ProjectError> {
    let mut joined = true;
    for handle in handles {
        joined &= handle.join().is_ok();
    }
    if joined {
        Ok(())
    } else {
        Err(ProjectError::SourceScanFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    #[tokio::test]
    async fn captured_source_queue_retains_the_inherited_native_deadline()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::write(root.path().join("a.rs"), "pub fn value() {}\n")?;
        let policy = project_source_policy(root.path())?;
        let permits = Arc::new(Semaphore::new(1));
        let held = permits.clone().acquire_owned().await?;
        let counters = Arc::new(SourceScanCounters::default());
        let request = codevetra_db::rocks::StorageRequest::new(Duration::from_millis(25))?;
        let scan = CodeVetraDatabase::with_request(
            request,
            scan_source_path(SourceScanRequest {
                observations: None,
                root: root.path().to_owned(),
                permits,
                counters: counters.clone(),
                capture_paths: BTreeSet::from([NormalizedPath::parse("a.rs")?]),
                retain_scip_overlay: false,
                max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
                discovery_policy: policy.discovery,
                index_policy: policy.index,
                cancellation: ProjectCancellation::new(),
            }),
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), scan).await?,
            Err(ProjectError::RequestCancelled)
        ));
        assert_eq!(counters.observations.load(Ordering::Relaxed), 0);
        drop(held);
        Ok(())
    }

    #[derive(Default)]
    struct Recovered(std::sync::atomic::AtomicU64);
    impl crate::NativeIndexObserver for Recovered {
        fn observe(
            &self,
            _: crate::NativeIndexPhase,
        ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::ready(()))
        }
        fn recovered_reads(&self, count: u64) {
            self.0
                .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn complete_scan_restarts_after_a_discovered_file_disappears()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for name in ["a.rs", "b.rs", "c.rs"] {
            std::fs::write(root.path().join(name), "pub fn value() {}\n")?;
        }
        let source_root = SourceRoot::open(root.path())?;
        let mut attempts = 0;
        let recovered = Recovered::default();
        let paths = super::observed_scan(Some(&recovered), || {
            attempts += 1;
            let files = source_root
                .discover(discovery_limits()?)
                .map_err(|_| ProjectError::SourceScanFailed)?;
            if attempts == 1 {
                std::fs::remove_file(root.path().join("c.rs"))
                    .map_err(|_| ProjectError::SourceScanFailed)?;
            }
            let mut paths = Vec::new();
            super::HashScan {
                root: &source_root,
                files: &files,
                limits: source_limits_with_max(DEFAULT_MAX_SOURCE_BYTES)?,
                maximum_bytes: DEFAULT_MAX_SOURCE_BYTES,
                retain_native: false,
                reuse: None,
            }
            .read_sources(
                &mut || false,
                super::CaptureSink {
                    paths: &BTreeSet::new(),
                    captures: &mut SourceCaptures::default(),
                },
                |observation| {
                    paths.push(observation.path);
                    Ok(())
                },
            )?;
            Ok(paths)
        })?;
        assert_eq!(attempts, 2);
        assert_eq!(recovered.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            paths.iter().map(NormalizedPath::as_str).collect::<Vec<_>>(),
            ["a.rs", "b.rs"]
        );
        attempts = 0;
        assert!(matches!(
            super::retry_complete_scan::<()>(|| {
                attempts += 1;
                Err(ProjectError::SourceScanFailed)
            }),
            Err(ProjectError::SourceScanFailed)
        ));
        assert_eq!(attempts, 3);
        attempts = 0;
        assert!(matches!(
            super::retry_complete_scan::<()>(|| {
                attempts += 1;
                Err(ProjectError::RequestCancelled)
            }),
            Err(ProjectError::RequestCancelled)
        ));
        assert_eq!(attempts, 1);
        Ok(())
    }

    #[test]
    fn retried_capture_discards_bytes_from_the_incomplete_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let captured_path = NormalizedPath::parse("a.rs")?;
        std::fs::write(root.path().join("a.rs"), "pub fn old_value() {}\n")?;
        std::fs::write(root.path().join("b.rs"), "pub fn removed() {}\n")?;
        let source_root = SourceRoot::open(root.path())?;
        let mut attempts = 0;
        let captures = super::retry_complete_scan(|| {
            attempts += 1;
            let files = source_root
                .discover(discovery_limits()?)
                .map_err(|_| ProjectError::SourceScanFailed)?;
            let mut captures = SourceCaptures::default();
            super::HashScan {
                root: &source_root,
                files: &files,
                limits: source_limits_with_max(DEFAULT_MAX_SOURCE_BYTES)?,
                maximum_bytes: DEFAULT_MAX_SOURCE_BYTES,
                retain_native: false,
                reuse: None,
            }
            .read_sources(
                &mut || false,
                super::CaptureSink {
                    paths: &BTreeSet::from([captured_path.clone()]),
                    captures: &mut captures,
                },
                |observation| {
                    if attempts == 1 && observation.path == captured_path {
                        std::fs::write(root.path().join("a.rs"), "pub fn new_value() {}\n")
                            .map_err(|_| ProjectError::SourceScanFailed)?;
                        std::fs::remove_file(root.path().join("b.rs"))
                            .map_err(|_| ProjectError::SourceScanFailed)?;
                    }
                    Ok(())
                },
            )?;
            Ok(captures)
        })?;
        assert_eq!(attempts, 2);
        assert_eq!(captures.entries.len(), 1);
        assert_eq!(
            captures.entries[&captured_path].source.as_ref(),
            "pub fn new_value() {}\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn freshness_scans_reuse_only_unchanged_stamps_and_match_full_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("nested"))?;
        for index in 0..64 {
            std::fs::write(
                root.path().join(format!("nested/file_{index:03}.rs")),
                format!("pub fn value_{index}() -> u32 {{ {index} }}\n"),
            )?;
        }
        let policy = project_source_policy(root.path())?;
        let no_captures = BTreeSet::new();
        let request = |policy: &ProjectSourcePolicy| SourceRevisionRequest {
            scope: None,
            root: root.path(),
            capture_paths: &no_captures,
            retain_scip_overlay: false,
            max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
            discovery_policy: policy.discovery.clone(),
            index_policy: policy.index,
        };
        let stamps = (0..64)
            .map(|i| {
                super::observed::FileStamp::read(
                    &root.path().join(format!("nested/file_{i:03}.rs")),
                )
                .ok_or("no file stamp")
            })
            .collect::<Result<Vec<_>, _>>()?;
        super::settled_stamps::settled_cutoff(codevetra_extract::RACY_WRITE_WINDOW, |cutoff| {
            stamps.iter().all(|s| s.settled(cutoff))
        })?;
        let empty = || super::ObservedSources::new(policy.observation_policy());
        let full = source_revision_with_options(request(&policy), || false)?;
        let (first, observed) =
            source_revision_observing(request(&policy), Some((None, empty())), || false)?;
        let mut observed = observed.ok_or("observations were not recorded")?;
        assert_eq!(first.digest, full.digest);
        assert_eq!(observed.len(), 64);
        let (second, _) =
            source_revision_observing(request(&policy), Some((Some(&observed), empty())), || {
                false
            })?;
        assert_eq!(second.digest, full.digest);
        assert_eq!(second.source_bytes, full.source_bytes);
        assert_eq!(second.admitted_manifest, full.admitted_manifest);
        assert_eq!(second.v1_source_manifest, full.v1_source_manifest);
        // A forged hash for an unchanged stamp is reused, proving no bytes were read.
        let forged = NormalizedPath::parse("nested/file_007.rs")?;
        assert!(observed.forge_hash(&forged, ContentDigest::from_bytes([9; 32])));
        let (reused, _) =
            source_revision_observing(request(&policy), Some((Some(&observed), empty())), || {
                false
            })?;
        assert_ne!(reused.digest, full.digest);
        // An explicitly requested capture reads its bytes even if a settled
        // observation of that exact file has a different cached hash.
        let paths = BTreeSet::from([forged.clone()]);
        let mut capture = request(&policy);
        capture.capture_paths = &paths;
        let (captured, _) =
            source_revision_observing(capture, Some((Some(&observed), empty())), || false)?;
        assert_eq!(captured.digest, full.digest);
        assert!(captured.captures.contains_key(&forged));
        // An in-place rewrite of equal length changes the stamp and is read in full.
        std::fs::write(
            root.path().join("nested/file_007.rs"),
            "pub fn value_8() -> u32 { 7 }\n",
        )?;
        assert_ne!(
            Some(stamps[7]),
            super::observed::FileStamp::read(&root.path().join(forged.as_str()))
        );
        let changed = source_revision_with_options(request(&policy), || false)?;
        assert_ne!(changed.digest, full.digest);
        let (observed_change, _) =
            source_revision_observing(request(&policy), Some((Some(&observed), empty())), || {
                false
            })?;
        assert_eq!(observed_change.digest, changed.digest);
        // Native retention never stamps or reuses.
        let mut retained = request(&policy);
        retained.retain_scip_overlay = true;
        let (_, none) =
            source_revision_observing(retained, Some((Some(&observed), empty())), || false)?;
        assert!(none.is_none());
        Ok(())
    }

    #[test]
    fn parallel_source_hashing_matches_serial_bytes_and_detects_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        for index in 0..64 {
            std::fs::write(
                root.path().join(format!("file_{index:03}.rs")),
                format!("pub fn value_{index}() -> u32 {{ {index} }}\n"),
            )?;
        }
        let empty = BTreeSet::new();
        let unmatched = BTreeSet::from([NormalizedPath::parse("not-discovered.rs")?]);
        let scan = |captures: &BTreeSet<NormalizedPath>| -> Result<SourceRevision, ProjectError> {
            let policy = project_source_policy(root.path())?;
            source_revision_with_options(
                SourceRevisionRequest {
                    scope: None,
                    root: root.path(),
                    capture_paths: captures,
                    retain_scip_overlay: false,
                    max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
                    discovery_policy: policy.discovery,
                    index_policy: policy.index,
                },
                || false,
            )
        };
        let parallel = scan(&empty)?;
        let serial = scan(&unmatched)?;
        assert_eq!(parallel.digest, serial.digest);
        assert_eq!(parallel.admitted_manifest, serial.admitted_manifest);
        assert_eq!(parallel.v1_source_manifest, serial.v1_source_manifest);
        assert_eq!(parallel.source_bytes, serial.source_bytes);
        let policy = project_source_policy(root.path())?;
        let mut checkpoints = 0_u64;
        let cancelled = source_revision_with_options(
            SourceRevisionRequest {
                scope: None,
                root: root.path(),
                capture_paths: &empty,
                retain_scip_overlay: false,
                max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
                discovery_policy: policy.discovery,
                index_policy: policy.index,
            },
            || {
                checkpoints += 1;
                checkpoints > 80
            },
        );
        assert!(cancelled.is_err());
        Ok(())
    }
}

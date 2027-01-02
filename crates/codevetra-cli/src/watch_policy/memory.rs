//! Source-free transition records precede work. An OOM kill can suppress a
//! final sample, but cannot erase the last stage that actually started.
use super::WatchPolicy;
use codevetra_agent::{NativeIndexObserver, NativeIndexPhase};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{collections::BTreeMap, pin::Pin, sync::Arc, time::Duration};
use tokio::sync::{Mutex, oneshot};

const INTERVAL: Duration = Duration::from_millis(50);
static NEXT_OPERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) enum IndexJob {
    Automatic(Option<tokio::sync::watch::Receiver<bool>>),
    Status,
    Explicit,
}

/// The last started stage of this attempt, even after the final RSS sample.
#[derive(Default)]
pub(crate) struct Observation {
    pub stage: &'static str,
    pub operation_id: Option<u64>,
    pub recovered_reads: u64,
}

#[derive(Clone)]
pub(super) struct Peaks {
    pub(super) id: u64,
    pub(super) stage: &'static str,
    last_started: &'static str,
    pub(super) rss_kib: Option<u64>,
    pub(super) stages: BTreeMap<&'static str, u64>,
}

impl Peaks {
    fn new(stage: &'static str) -> Self {
        Self {
            id: NEXT_OPERATION.fetch_add(1, Ordering::Relaxed),
            stage,
            last_started: stage,
            rss_kib: None,
            stages: BTreeMap::new(),
        }
    }
}

fn logging(policy: Option<&WatchPolicy>) -> Option<&WatchPolicy> {
    policy.filter(|p| p.log_root.is_some() && p.log_unavailable_reason().is_none())
}

pub(crate) async fn measure_index<T>(
    policy: Option<&WatchPolicy>,
    work: impl Future<Output = T>,
) -> T {
    if logging(policy).is_none() {
        return codevetra_agent::with_index_host(None, None, work).await;
    }
    measure_sync(policy, IndexJob::Explicit, work).await.0
}

pub(crate) async fn measure_sync<T>(
    policy: Option<&WatchPolicy>,
    job: IndexJob,
    work: impl Future<Output = T>,
) -> (T, Observation) {
    let (event, stage, shutdown) = match job {
        IndexJob::Automatic(shutdown) => ("auto_sync", "waiting", shutdown),
        IndexJob::Explicit => ("explicit_index", "waiting", None),
        IndexJob::Status => ("status", "status", None),
    };
    let observer = Arc::new(IndexMemory {
        policy: logging(policy).cloned(),
        event,
        peaks: Mutex::new(Peaks::new(stage)),
        recovered_reads: AtomicU64::new(0),
    });
    let operation = codevetra_agent::with_index_host(Some(observer.clone()), shutdown, work);
    let output = if observer.policy.is_some() {
        let (finish, finished) = oneshot::channel();
        let run = async {
            let output = operation.await;
            let _ = finish.send(());
            output
        };
        // Every probe is reaped before returning. Sampling never owns the slot.
        tokio::join!(run, observer.sample_until(finished)).0
    } else {
        operation.await
    };
    let peaks = observer.peaks.lock().await;
    (
        output,
        Observation {
            stage: peaks.last_started,
            operation_id: observer.policy.as_ref().map(|_| peaks.id),
            recovered_reads: observer.recovered_reads.load(Ordering::Relaxed),
        },
    )
}

pub(crate) async fn measure_read<T>(
    policy: Option<&WatchPolicy>,
    label: &'static str,
    work: impl Future<Output = T>,
) -> T {
    let Some(policy) = logging(policy) else {
        return work.await;
    };
    let mut peaks = Peaks::new("scan");
    policy
        .write_event("owner_read", Some(label), Some(peaks.clone()))
        .await;
    // The operation releases its scan permit before the OS probe or log write.
    let output = work.await;
    if let Some(rss) = resident_kib().await
        && policy.read_peaks.record(label, rss)
    {
        peaks.rss_kib = Some(rss);
        policy
            .write_event("owner_read", Some(label), Some(peaks))
            .await;
    }
    output
}

#[derive(Default)]
pub(super) struct ReadPeaks(std::sync::Mutex<BTreeMap<&'static str, u64>>);

impl ReadPeaks {
    // Only the four static source scan labels can enter this table.
    fn record(&self, label: &'static str, rss: u64) -> bool {
        let Ok(mut labels) = self.0.lock() else {
            return false;
        };
        let previous = labels.entry(label).or_default();
        if *previous >= rss {
            return false;
        }
        *previous = rss;
        true
    }
}

struct IndexMemory {
    policy: Option<WatchPolicy>,
    recovered_reads: AtomicU64,
    event: &'static str,
    peaks: Mutex<Peaks>,
}

impl NativeIndexObserver for IndexMemory {
    fn recovered_reads(&self, count: u64) {
        self.recovered_reads.fetch_add(count, Ordering::Relaxed);
    }

    fn observe(&self, phase: NativeIndexPhase) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.transition(phase))
    }
}

impl IndexMemory {
    async fn transition(&self, phase: NativeIndexPhase) {
        let stage = match phase {
            NativeIndexPhase::Waiting => "waiting",
            NativeIndexPhase::Preparation => "preparation",
            NativeIndexPhase::Stage(stage) => stage.as_str(),
            NativeIndexPhase::Finished => {
                if self.policy.is_some() {
                    self.sample().await;
                }
                "finished"
            }
        };
        let mut peaks = self.peaks.lock().await;
        peaks.stage = stage;
        if phase != NativeIndexPhase::Finished {
            peaks.last_started = stage;
        }
        if let Some(policy) = &self.policy {
            policy
                .write_event(self.event, None, Some(peaks.clone()))
                .await;
        }
    }

    async fn sample_until(&self, mut finished: oneshot::Receiver<()>) {
        loop {
            tokio::select! {
                _ = &mut finished => return,
                () = tokio::time::sleep(INTERVAL) => self.sample().await,
            }
        }
    }

    async fn sample(&self) {
        let stage = self.peaks.lock().await.stage;
        if matches!(stage, "waiting" | "finished") {
            return;
        }
        let Some(rss) = resident_kib().await else {
            return;
        };
        let mut peaks = self.peaks.lock().await;
        if peaks.stage != stage || peaks.stages.get(stage).is_some_and(|peak| *peak >= rss) {
            return;
        }
        peaks.rss_kib = Some(peaks.rss_kib.unwrap_or_default().max(rss));
        peaks.stages.insert(stage, rss);
        if let Some(policy) = &self.policy {
            policy
                .write_event(self.event, None, Some(peaks.clone()))
                .await;
        }
    }
}

#[cfg(target_os = "linux")]
async fn resident_kib() -> Option<u64> {
    use tokio::io::AsyncReadExt as _;
    let file = tokio::fs::File::open("/proc/self/status").await.ok()?;
    let mut text = String::new();
    file.take(4096).read_to_string(&mut text).await.ok()?;
    let value = text.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    value.trim().strip_suffix("kB")?.trim().parse().ok()
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) async fn resident_kib() -> Option<u64> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;
    // No procfs on macOS. Ask the system utility for a single numeric column.
    let mut child = tokio::process::Command::new("/bin/ps")
        .env_clear()
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let probe = async {
        let mut text = String::new();
        child
            .stdout
            .take()?
            .take(64)
            .read_to_string(&mut text)
            .await
            .ok()?;
        child.wait().await.ok()?.success().then_some(())?;
        text.trim().parse().ok()
    };
    if let Ok(Some(rss)) = tokio::time::timeout(Duration::from_secs(1), probe).await {
        return Some(rss);
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    None
}

#[cfg(not(unix))]
fn resident_kib() -> impl Future<Output = Option<u64>> {
    std::future::ready(None)
}

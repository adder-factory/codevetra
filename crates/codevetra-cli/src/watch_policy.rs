//! Headless watcher admission, idle deadline and managed diagnostics.
use std::{path::PathBuf, str::FromStr, time::Duration};

use tokio::{sync::watch, time::Instant};

pub(crate) const LOG_PATH: &str = ".codevetra/logs/watch.log";
const MAX_IDLE_SECONDS: u64 = 7 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IdleExit(Duration);

impl Default for IdleExit {
    fn default() -> Self {
        Self(Duration::from_mins(30))
    }
}

impl IdleExit {
    pub(crate) const fn seconds(self) -> u64 {
        self.0.as_secs()
    }
}

impl FromStr for IdleExit {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let invalid = "idle exit must be 1 second to 7 days, for example 30m";
        let (number, multiplier) = match raw.as_bytes().last() {
            Some(b's') => (&raw[..raw.len() - 1], 1),
            Some(b'm') => (&raw[..raw.len() - 1], 60),
            Some(b'h') => (&raw[..raw.len() - 1], 3600),
            _ => (raw, 1),
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid);
        }
        number
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(multiplier))
            .filter(|secs| (1..=MAX_IDLE_SECONDS).contains(secs))
            .map(|secs| Self(Duration::from_secs(secs)))
            .ok_or(invalid)
    }
}

#[derive(Clone, Copy)]
struct Activity {
    last: Instant,
    active: usize,
    log_failed: bool,
}

#[derive(Clone)]
pub(crate) struct WatchPolicy {
    idle: IdleExit,
    changes: watch::Sender<Activity>,
    log_root: Option<PathBuf>,
    log_writer: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl WatchPolicy {
    #[cfg(unix)]
    pub(crate) const fn managed_log(&self) -> bool {
        self.log_root.is_some()
    }
    pub(crate) fn new(idle: IdleExit, log_root: Option<PathBuf>) -> Self {
        let (changes, _) = watch::channel(Activity {
            last: Instant::now(),
            active: 0,
            log_failed: false,
        });
        Self {
            idle,
            changes,
            log_root,
            log_writer: std::sync::Arc::default(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn touch(&self) {
        self.changes.send_modify(|s| s.last = Instant::now());
    }

    pub(crate) fn working(&self) -> WatchWork {
        self.changes.send_modify(|s| s.active += 1);
        WatchWork(self.changes.clone())
    }

    pub(crate) async fn record(
        &self,
        event: &'static str,
        code: Option<&'static str>,
    ) -> Result<(), String> {
        let Some(root) = self.log_root.clone() else {
            return Ok(());
        };
        let _writer = self.log_writer.lock().await;
        #[cfg(unix)]
        let result = tokio::task::spawn_blocking(move || log::append(&root, event, code))
            .await
            .map_err(|_| "watch log worker failed".to_owned())
            .and_then(|r| r.map_err(|_| "managed watcher log is unavailable".to_owned()));
        #[cfg(not(unix))]
        let result = {
            let _ = (root, event, code);
            Err("managed watcher logging requires Unix".to_owned())
        };
        if result.is_err() {
            self.changes.send_modify(|s| s.log_failed = true);
        }
        result
    }

    #[cfg(unix)]
    pub(crate) fn idle_since(&self) -> Option<Instant> {
        let state = self.changes.borrow();
        (!state.log_failed && state.active == 0 && state.last.elapsed() >= self.idle.0)
            .then_some(state.last)
    }

    #[cfg(unix)]
    pub(crate) async fn idle(&self) -> Result<(), String> {
        let mut activity = self.changes.subscribe();
        loop {
            let state = *activity.borrow_and_update();
            if state.log_failed {
                return Err("managed watcher log is unavailable".to_owned());
            }
            tokio::select! {
                biased;
                update = activity.changed() => update.map_err(|_| "watch activity closed".to_owned())?,
                () = tokio::time::sleep_until(state.last + self.idle.0), if state.active == 0 => return Ok(()),
            }
        }
    }

    pub(crate) const fn idle_seconds(&self) -> u64 {
        self.idle.seconds()
    }
}

pub(crate) struct WatchWork(watch::Sender<Activity>);

impl Drop for WatchWork {
    fn drop(&mut self) {
        self.0.send_modify(|s| {
            s.active -= 1;
            s.last = Instant::now();
        });
    }
}

#[cfg(unix)]
mod log;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn source_and_client_activity_postpone_idle_until_work_finishes() -> Result<(), String> {
        let policy = WatchPolicy::new("10s".parse()?, None);
        let idle = policy.idle();
        tokio::pin!(idle);
        assert!(
            tokio::time::timeout(Duration::from_secs(8), &mut idle)
                .await
                .is_err()
        );
        policy.touch();
        assert!(
            tokio::time::timeout(Duration::from_secs(8), &mut idle)
                .await
                .is_err()
        );
        let work = policy.working();
        assert!(
            tokio::time::timeout(Duration::from_secs(30), &mut idle)
                .await
                .is_err()
        );
        drop(work);
        assert!(
            tokio::time::timeout(Duration::from_secs(9), &mut idle)
                .await
                .is_err()
        );
        idle.await
    }
}

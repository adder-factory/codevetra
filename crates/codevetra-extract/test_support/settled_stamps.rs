//! Wait for observed filesystem timestamps to pass the real racy-write guard.

use std::{
    io, thread,
    time::{Duration, Instant, SystemTime},
};

pub(crate) fn settled_cutoff(
    window: Duration,
    settled: impl Fn(SystemTime) -> bool,
) -> io::Result<SystemTime> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let cutoff = SystemTime::now()
            .checked_sub(window)
            .ok_or_else(|| io::Error::other("invalid racy-write cutoff"))?;
        if settled(cutoff) {
            return Ok(cutoff);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "filesystem stamps did not settle within eight seconds",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

//! Process-wide counters (the executor's stats line, VMMATE_GPU_STATS).

use crate::task::Got;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// Cumulative counts; one 128-byte line of their own (Apple Silicon's line size), so the workers'
/// updates do not share a line with other hot data.
#[repr(align(128))]
#[derive(Debug, Default)]
pub struct Counters {
    /// Translations pushed to the pool.
    pub jobs: AtomicU64,
    /// Translations run inline because the pool was full or missing.
    pub inline: AtomicU64,
    /// Queued translations a consumer claimed and ran itself.
    pub stolen: AtomicU64,
    /// Consumers that waited for a running translation, and for how long in all.
    pub waits: AtomicU64,
    pub wait_us: AtomicU64,
    /// Waits that ran out of budget (the consumer then translated itself).
    pub timeouts: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    /// Files refused: bad tag, size, header or record.
    pub cache_bad: AtomicU64,
    pub cache_writes: AtomicU64,
    pub cache_write_errors: AtomicU64,
    /// Puts [`crate::DiskCache::put_async`] dropped because its queue was full.
    pub cache_write_drops: AtomicU64,
}

/// The process's counters.
pub static COUNTERS: Counters = Counters::new();

/// A copy of [`Counters`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub jobs: u64,
    pub inline: u64,
    pub stolen: u64,
    pub waits: u64,
    pub wait_us: u64,
    pub timeouts: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_bad: u64,
    pub cache_writes: u64,
    pub cache_write_errors: u64,
    pub cache_write_drops: u64,
}

impl Counters {
    pub const fn new() -> Counters {
        Counters {
            jobs: AtomicU64::new(0),
            inline: AtomicU64::new(0),
            stolen: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            wait_us: AtomicU64::new(0),
            timeouts: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            cache_bad: AtomicU64::new(0),
            cache_writes: AtomicU64::new(0),
            cache_write_errors: AtomicU64::new(0),
            cache_write_drops: AtomicU64::new(0),
        }
    }

    /// Counts what a [`crate::Task::get`] did.
    pub fn record(&self, got: Got, waited: Duration) {
        match got {
            Got::Ready => return,
            Got::Stolen => {
                self.stolen.fetch_add(1, Relaxed);
                return;
            }
            Got::Waited => {}
            Got::TimedOut => {
                self.timeouts.fetch_add(1, Relaxed);
            }
        }
        self.waits.fetch_add(1, Relaxed);
        self.wait_us.fetch_add(
            u64::try_from(waited.as_micros()).unwrap_or(u64::MAX),
            Relaxed,
        );
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            jobs: self.jobs.load(Relaxed),
            inline: self.inline.load(Relaxed),
            stolen: self.stolen.load(Relaxed),
            waits: self.waits.load(Relaxed),
            wait_us: self.wait_us.load(Relaxed),
            timeouts: self.timeouts.load(Relaxed),
            cache_hits: self.cache_hits.load(Relaxed),
            cache_misses: self.cache_misses.load(Relaxed),
            cache_bad: self.cache_bad.load(Relaxed),
            cache_writes: self.cache_writes.load(Relaxed),
            cache_write_errors: self.cache_write_errors.load(Relaxed),
            cache_write_drops: self.cache_write_drops.load(Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_take_a_line_of_their_own_and_count_waits() {
        assert_eq!(std::mem::align_of::<Counters>(), 128);
        let c = Counters::new();
        c.record(Got::Ready, Duration::from_millis(5));
        c.record(Got::Stolen, Duration::ZERO);
        c.record(Got::Waited, Duration::from_micros(300));
        c.record(Got::TimedOut, Duration::from_micros(700));
        let s = c.snapshot();
        assert_eq!((s.stolen, s.waits, s.wait_us, s.timeouts), (1, 2, 1000, 1));
    }
}

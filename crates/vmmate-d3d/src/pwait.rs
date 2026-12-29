//! PC1 present-cap on the Direct3D face's side: the app thread's present waits by cause
//! (`VMMATE_PRESENT_CAP=log|1` for the `present-wait:` line, `VMMATE_BOUNDARY_STATS=1` for the
//! `pw_*` boundary counters; docs/designs/present-cap.md). Each swap chain keeps a
//! [`Counters`]; the waits inside one Present (frame pacing, the frame-latency fence wait) are
//! also summed per thread, so the rest of the call can be counted as [`Cause::Other`].
//! Nothing here changes what a Present does.

use std::cell::Cell;
use vmmate_gpucmd::presentwait::{Cause, Counters, Mode};

/// `VMMATE_PRESENT_CAP` (read once).
pub fn mode() -> Mode {
    static M: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *M.get_or_init(|| Mode::parse(std::env::var("VMMATE_PRESENT_CAP").ok().as_deref()))
}

/// Present waits are timed (the line or the boundary counters are on).
pub fn on() -> bool {
    mode().counts() || crate::bstats::on()
}

/// The boundary counter column of a cause.
pub fn column(c: Cause) -> usize {
    use crate::bstats::col;
    match c {
        Cause::Pace => col::PW_PACE_NS,
        Cause::Queue => col::PW_QUEUE_NS,
        Cause::Seq => col::PW_SEQ_NS,
        Cause::Waitable => col::PW_WAITABLE_NS,
        Cause::Feed => col::PW_FEED_NS,
        Cause::Other => col::PW_OTHER_NS,
    }
}

thread_local! {
    /// Pace and queue waits of this thread so far (ns): a Present's own share is the difference.
    static IN_PRESENT: Cell<u64> = const { Cell::new(0) };
}

/// A wait of `ns` for `cause` on the calling thread. The face's [`Cause::Queue`] (the
/// frame-latency fence wait) goes to the line only: the recorder already counts it in the
/// boundary counters' `fw_present_ns`, so `pw_queue_ns` holds the display side's backlog wait
/// alone and no wait is counted twice.
pub fn waited(pw: &Counters, cause: Cause, ns: u64) {
    waited_in(mode(), pw, cause, ns);
}

fn waited_in(mode: Mode, pw: &Counters, cause: Cause, ns: u64) {
    if mode.counts() {
        pw.wait(cause, ns);
    }
    if cause != Cause::Queue {
        crate::bstats::add(column(cause), ns);
    }
    if matches!(cause, Cause::Pace | Cause::Queue) {
        IN_PRESENT.with(|a| a.set(a.get().wrapping_add(ns)));
    }
}

/// One Present call being timed (started only when [`on`]).
pub struct PresentTimer {
    mode: Mode,
    start: u64,
    waited: u64,
    sync: u32,
}

impl PresentTimer {
    /// A Present with sync interval `sync` starting at `now` (monotonic ns).
    pub fn start(now: u64, sync: u32) -> PresentTimer {
        PresentTimer::start_in(mode(), now, sync)
    }

    fn start_in(mode: Mode, now: u64, sync: u32) -> PresentTimer {
        PresentTimer {
            mode,
            start: now,
            waited: IN_PRESENT.with(Cell::get),
            sync,
        }
    }

    /// The call ended at `now`: its sync interval, and the time not spent in pace or queue
    /// waits as [`Cause::Other`]. Returns the swap chain's `present-wait:` line when one is
    /// due (`who` names the swap chain).
    pub fn finish(self, pw: &Counters, now: u64, who: impl FnOnce() -> String) -> Option<String> {
        let waited = IN_PRESENT.with(Cell::get).wrapping_sub(self.waited);
        let other = now.saturating_sub(self.start).saturating_sub(waited);
        waited_in(self.mode, pw, Cause::Other, other);
        if self.sync == 0 {
            crate::bstats::add(crate::bstats::col::PW_SYNC0, 1);
        }
        if !self.mode.counts() {
            return None;
        }
        pw.present(self.sync);
        pw.take(now)
            .filter(|_| self.mode.lines())
            .map(|s| s.line(&who()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_gpucmd::presentwait::LINE_NS;

    #[test]
    fn a_present_splits_into_its_waits_and_the_rest() {
        let pw = Counters::new();
        assert!(pw.take(1).is_none(), "starts the window at 1");
        let t = PresentTimer::start_in(Mode::Log, 1_000, 0);
        waited_in(Mode::Log, &pw, Cause::Pace, 300);
        waited_in(Mode::Log, &pw, Cause::Queue, 4_000);
        // the waitable object's lateness is not time spent in the call
        waited_in(Mode::Log, &pw, Cause::Waitable, 9_000);
        assert!(
            t.finish(&pw, 6_000, || "x".into()).is_none(),
            "not a second yet"
        );
        let t = PresentTimer::start_in(Mode::Log, 10_000, 1);
        let line = t
            .finish(&pw, 1 + LINE_NS, || "d3d hwnd=2a".into())
            .expect("a second passed");
        assert!(
            line.starts_with("present-wait: d3d hwnd=2a 1.0s: presents 2.0/s (sync 0:1 1:1 "),
            "{line}"
        );
        // other: 5000 - 4300 = 700 for the first, the whole second call for the second
        let second = 1 + LINE_NS - 10_000;
        let want = format!(" other {:.2};", (700 + second) as f64 / 1e6 / 2.0);
        assert!(line.contains(&want), "{want} in {line}");
        assert!(
            line.contains(" queue 0.00 ") && line.contains(" waitable 0.00 "),
            "{line}"
        );
    }

    #[test]
    fn off_counts_nothing_into_the_line() {
        let pw = Counters::new();
        let _ = pw.take(1);
        let t = PresentTimer::start_in(Mode::Off, 0, 0);
        waited_in(Mode::Off, &pw, Cause::Queue, 5);
        assert!(t.finish(&pw, 10, String::new).is_none());
        assert_eq!(pw.take(1 + LINE_NS).unwrap().presents(), 0);
    }
}

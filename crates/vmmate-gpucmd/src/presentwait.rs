//! Present waits by cause, and the frame route's admission rule for presents that would wait
//! (PC1 present-cap, `VMMATE_PRESENT_CAP=0|1|log`, docs/designs/present-cap.md).
//!
//! Both sides of a Present count here: the Direct3D face (vmmate-d3d, the app thread: frame
//! pacing, the frame-latency wait, the waitable object, the rest of the call) and the display
//! core (vmmate-display, the executor and presenter threads: the display pacer, the publication
//! backlog the executor waits for, the frame seqlock, the frame feeds). Each side keeps a
//! [`Counters`] (lock-free: relaxed atomics in one 128-byte-aligned block, so it shares no
//! line with its neighbours; the display side's one block is updated by the executor, presenter
//! and feed threads, which share its two lines at about ten adds a frame) and prints one
//! `present-wait:` line a second from [`Counters::take`]. The same waits go to the boundary
//! counters (`vmmate-bstats` columns `pw_*`) when those are on.
//!
//! [`admit`] is the one behaviour change behind `=1`: on the frame route, a Present with sync
//! interval 0 that finds the window's publication backlog full while the publish side is the
//! bottleneck is dropped (counted) instead of making the executor wait for the presenter thread.
//! The publish side is the bottleneck when its recent publishing phases (from the frame's
//! seqlock taken, through the copy, to the release; the seqlock spin itself is left out so a
//! foreign writer cannot push the average up) took [`PUBLISH_STALL_NS`] or more and each
//! publication started right after the one before ([`SATURATED_GAP_NS`]: they queue for the
//! presenter, not for the GPU). With a fast publish side (headless), or one that waits for frames
//! the GPU still renders, nothing is dropped. The frame the reader shows is the newest one
//! published; a sync interval of 1 or more is never dropped, so frame pacing is unchanged.
//!
//! A rule at the encoding side has a limit, which the model in the tests shows: a GPU-bound title
//! (frames still rendering fill the `MAX_QUEUED` backlog) behind a publish side coupled to the
//! reader's refresh gains app frames but loses shown ones. [`Backstop`] catches that shape at
//! run time: drops start only once a window without drops has given the publication rate, and
//! when a window with drops publishes fewer frames than that, drops are off for a cooldown
//! (four times as long each time the next try fails too).

use alloc::string::String;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, Ordering};

/// `VMMATE_PRESENT_CAP`: `0` nothing (the kill switch), `log` the counters and the line only, `1`
/// the counters, the line and [`admit`]'s drops; unset (the default since the all-on build) the
/// counters and the drops without the once-a-second line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Log,
    On,
    Quiet,
}

impl Mode {
    /// The switch's value: unset quiet, `1` on, `log` the line only; anything else is off.
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            None => Mode::Quiet,
            Some("1") => Mode::On,
            Some("log") => Mode::Log,
            _ => Mode::Off,
        }
    }

    /// The `present-wait:` line and the waits it reports are collected.
    pub fn counts(self) -> bool {
        self != Mode::Off
    }

    /// Presents that would wait for the publication backlog are dropped ([`admit`]).
    pub fn uncapped(self) -> bool {
        matches!(self, Mode::On | Mode::Quiet)
    }

    /// The `present-wait:` line is printed (`1` and `log`; not by default).
    pub fn lines(self) -> bool {
        matches!(self, Mode::On | Mode::Log)
    }
}

/// Why a Present (or its publication) waited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Frame pacing (the face's `pace`) and the display pacer (sync interval > 0).
    Pace,
    /// The frame-latency fence wait at Present (app thread) and the executor's wait for the
    /// presenter's publication backlog (`MAX_QUEUED`, display side).
    Queue,
    /// The frame's seqlock taken by the presenter thread (`begin_write` spinning on another
    /// writer).
    Seq,
    /// The frame-latency waitable object armed for a later instant than the Present.
    Waitable,
    /// A frame or layer feed's wait for its previous image (FIFO presents).
    Feed,
    /// The rest of the Present call on the app thread.
    Other,
}

/// Number of [`Cause`]s.
pub const CAUSES: usize = 6;

impl Cause {
    pub const ALL: [Cause; CAUSES] = [
        Cause::Pace,
        Cause::Queue,
        Cause::Seq,
        Cause::Waitable,
        Cause::Feed,
        Cause::Other,
    ];

    /// The name in the `present-wait:` line and in the boundary counters (`pw_<name>_ns`).
    pub fn name(self) -> &'static str {
        match self {
            Cause::Pace => "pace",
            Cause::Queue => "queue",
            Cause::Seq => "seq",
            Cause::Waitable => "waitable",
            Cause::Feed => "feed",
            Cause::Other => "other",
        }
    }
}

/// Sync intervals 0..=4 (DXGI's range; larger values count as 4).
pub const SYNC_BUCKETS: usize = 5;

/// Nanoseconds between two `present-wait:` lines.
pub const LINE_NS: u64 = 1_000_000_000;

/// What happens to a Present on the frame route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// Copied into the frame (the executor waits first if the backlog is full).
    Copy,
    /// Not copied: the frame keeps the newest published image, the next Present copies whole.
    Drop,
}

/// The typical publishing phase (from the presenter thread taking a publication after its
/// frame's GPU work, through the seqlock and the copy, to the release) from which the publish
/// side counts as the bottleneck. A whole 4K BGRA copy takes well under a millisecond on M1's
/// bandwidth, so 2 ms is a stall, never a copy.
pub const PUBLISH_STALL_NS: u64 = 2_000_000;

/// The typical gap between a publication's release and the next one's start below which the
/// publications queue for the presenter thread (the publish side is saturated) rather than
/// wait for the GPU to render their frames.
pub const SATURATED_GAP_NS: u64 = 250_000;

/// The typical publishing phase after one more sample: an exponential average with weight 1/8
/// (no floating point; a 0 average takes the first sample as it is).
pub fn publish_average(avg: u64, sample: u64) -> u64 {
    if avg == 0 {
        return sample;
    }
    avg - avg / 8 + sample / 8
}

/// A frame-route Present with sync interval `sync`, `inflight` publications of the same window
/// not yet released, at most `max_queued` outstanding before the executor waits (vmmate-gpu
/// `present::MAX_QUEUED`), `typical_ns`: [`publish_average`] of the window's recent
/// publishing phases, and `gap_ns`: [`publish_average`] of 1 + the time from each publication's
/// release to the next one's start (0: not known yet). With the switch on, a sync-0 Present
/// that would wait on a saturated publish side taking [`PUBLISH_STALL_NS`] or more is dropped;
/// everything else is copied as before.
pub fn admit(
    mode: Mode,
    sync: u32,
    inflight: u64,
    max_queued: u64,
    typical_ns: u64,
    gap_ns: u64,
) -> Admit {
    if mode.uncapped()
        && sync == 0
        && inflight >= max_queued
        && typical_ns >= PUBLISH_STALL_NS
        && gap_ns != 0
        && gap_ns < SATURATED_GAP_NS
    {
        Admit::Drop
    } else {
        Admit::Copy
    }
}

/// The window over which [`Backstop`] counts publications and drops.
pub const BACKSTOP_WINDOW_NS: u64 = LINE_NS / 2;

/// How long [`Backstop`] turns drops off the first time they cost shown frames; each failed
/// try after a cooldown makes it four times as long, up to [`BACKSTOP_MAX_COOLDOWN_NS`]: a
/// title that keeps losing frames to drops pays one window every minute at most.
pub const BACKSTOP_COOLDOWN_NS: u64 = 4 * LINE_NS;
pub const BACKSTOP_MAX_COOLDOWN_NS: u64 = 64 * LINE_NS;

/// The runtime check on [`admit`]'s drops for one window (`VMMATE_PRESENT_CAP=1`). The
/// presenter thread reports each release ([`Backstop::published`]); the executor reports each
/// drop ([`Backstop::dropped`]) and asks [`Backstop::allows`] before dropping. A window
/// ([`BACKSTOP_WINDOW_NS`]) without drops sets the baseline publication rate; a window with
/// drops that publishes less than 15/16 of it turns drops off for a cooldown, and a whole
/// window of drops that costs nothing resets the cooldown's length. Lock-free: the
/// window fields have one writer (the presenter thread), the drop count is an atomic add.
#[repr(align(128))]
pub struct Backstop {
    /// Start of the current window (0: none yet).
    since: AtomicU64,
    published: AtomicU64,
    dropped: AtomicU64,
    /// Publications per window without drops (0: not known yet).
    baseline: AtomicU64,
    /// The next cooldown's length (0: [`BACKSTOP_COOLDOWN_NS`]).
    cooldown: AtomicU64,
    /// Drops are off until this instant.
    off_until: AtomicU64,
    trips: AtomicU64,
}

impl Default for Backstop {
    fn default() -> Self {
        Self::new()
    }
}

impl Backstop {
    pub const fn new() -> Backstop {
        Backstop {
            since: AtomicU64::new(0),
            published: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            baseline: AtomicU64::new(0),
            cooldown: AtomicU64::new(0),
            off_until: AtomicU64::new(0),
            trips: AtomicU64::new(0),
        }
    }

    /// Drops may happen at `now`: the baseline is known and no cooldown runs.
    pub fn allows(&self, now: u64) -> bool {
        self.baseline.load(Ordering::Relaxed) != 0 && now >= self.off_until.load(Ordering::Relaxed)
    }

    /// A Present was dropped.
    pub fn dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Times drops were turned off for costing shown frames.
    pub fn trips(&self) -> u64 {
        self.trips.load(Ordering::Relaxed)
    }

    /// A publication was released at `now` (monotonic ns; presenter thread only).
    pub fn published(&self, now: u64) {
        let since = self.since.load(Ordering::Relaxed);
        if since == 0 {
            self.since.store(now.max(1), Ordering::Relaxed);
            return;
        }
        let n = self.published.fetch_add(1, Ordering::Relaxed) + 1;
        let span = now.saturating_sub(since);
        if span < BACKSTOP_WINDOW_NS {
            return;
        }
        self.since.store(now.max(1), Ordering::Relaxed);
        self.published.store(0, Ordering::Relaxed);
        let drops = self.dropped.swap(0, Ordering::Relaxed);
        let rate = (u128::from(n) * u128::from(BACKSTOP_WINDOW_NS) / u128::from(span)) as u64;
        let baseline = self.baseline.load(Ordering::Relaxed);
        let cooldown = match self.cooldown.load(Ordering::Relaxed) {
            0 => BACKSTOP_COOLDOWN_NS,
            c => c,
        };
        if drops == 0 {
            let b = if baseline == 0 {
                rate
            } else {
                baseline / 2 + rate / 2
            };
            self.baseline.store(b.max(1), Ordering::Relaxed);
        } else if rate.saturating_mul(16) < baseline.saturating_mul(15) {
            self.off_until
                .store(now.saturating_add(cooldown), Ordering::Relaxed);
            self.cooldown.store(
                cooldown.saturating_mul(4).min(BACKSTOP_MAX_COOLDOWN_NS),
                Ordering::Relaxed,
            );
            self.trips.fetch_add(1, Ordering::Relaxed);
        } else if since >= self.off_until.load(Ordering::Relaxed) {
            self.cooldown.store(BACKSTOP_COOLDOWN_NS, Ordering::Relaxed);
        }
    }
}

/// One side's present waits since its last line. Lock-free: every update is one relaxed atomic
/// add, so the app, executor and presenter threads never wait on each other here.
#[repr(align(128))]
pub struct Counters {
    wait_ns: [AtomicU64; CAUSES],
    waits: [AtomicU64; CAUSES],
    sync: [AtomicU64; SYNC_BUCKETS],
    dropped: AtomicU64,
    published: AtomicU64,
    publish_ns: AtomicU64,
    /// Start of the current line's window (0: none yet).
    since: AtomicU64,
}

impl Default for Counters {
    fn default() -> Self {
        Self::new()
    }
}

impl Counters {
    pub const fn new() -> Counters {
        Counters {
            wait_ns: [const { AtomicU64::new(0) }; CAUSES],
            waits: [const { AtomicU64::new(0) }; CAUSES],
            sync: [const { AtomicU64::new(0) }; SYNC_BUCKETS],
            dropped: AtomicU64::new(0),
            published: AtomicU64::new(0),
            publish_ns: AtomicU64::new(0),
            since: AtomicU64::new(0),
        }
    }

    /// A wait of `ns` for `cause` (a zero wait is not counted).
    pub fn wait(&self, cause: Cause, ns: u64) {
        if ns == 0 {
            return;
        }
        self.wait_ns[cause as usize].fetch_add(ns, Ordering::Relaxed);
        self.waits[cause as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// A Present with sync interval `sync`.
    pub fn present(&self, sync: u32) {
        let b = (sync as usize).min(SYNC_BUCKETS - 1);
        self.sync[b].fetch_add(1, Ordering::Relaxed);
    }

    /// A Present [`admit`] dropped.
    pub fn dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// A publication that took `latency_ns` from its Present's encoding to its release.
    pub fn published(&self, latency_ns: u64) {
        self.published.fetch_add(1, Ordering::Relaxed);
        self.publish_ns.fetch_add(latency_ns, Ordering::Relaxed);
    }

    /// The counts since the last line once [`LINE_NS`] passed (`now`: monotonic ns), zeroing
    /// them; None before that (the first call starts the window). One caller wins a window;
    /// counts racing the reset land in the next one.
    pub fn take(&self, now: u64) -> Option<Snapshot> {
        let since = self.since.load(Ordering::Relaxed);
        if since == 0 {
            let _ =
                self.since
                    .compare_exchange(0, now.max(1), Ordering::Relaxed, Ordering::Relaxed);
            return None;
        }
        if now.saturating_sub(since) < LINE_NS
            || self
                .since
                .compare_exchange(since, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return None;
        }
        let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
        Some(Snapshot {
            ns: now - since,
            wait_ns: self.wait_ns.each_ref().map(take),
            waits: self.waits.each_ref().map(take),
            sync: self.sync.each_ref().map(take),
            dropped: take(&self.dropped),
            published: take(&self.published),
            publish_ns: take(&self.publish_ns),
        })
    }
}

/// One line's worth of [`Counters`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Length of the window.
    pub ns: u64,
    pub wait_ns: [u64; CAUSES],
    pub waits: [u64; CAUSES],
    /// Presents by sync interval (index 4: 4 and more).
    pub sync: [u64; SYNC_BUCKETS],
    pub dropped: u64,
    pub published: u64,
    pub publish_ns: u64,
}

impl Snapshot {
    pub fn presents(&self) -> u64 {
        self.sync.iter().sum()
    }

    /// The cause with the most wait time (None: no waits).
    pub fn top(&self) -> Option<Cause> {
        Cause::ALL
            .into_iter()
            .filter(|c| self.wait_ns[*c as usize] > 0)
            .max_by_key(|c| self.wait_ns[*c as usize])
    }

    /// `present-wait: <who> 1.0s: presents 83.0/s (sync 0:83 1:0 2:0 3:0 4:0); ms/frame pace
    /// 0.00 queue 4.70 ...; dropped 0.0/s published 83.0/s publish 2.10ms; top queue`.
    pub fn line(&self, who: &str) -> String {
        let secs = (self.ns as f64 / 1e9).max(1e-9);
        let frames = self.presents().max(1) as f64;
        let mut s = String::new();
        let _ = write!(
            s,
            "present-wait: {who} {secs:.1}s: presents {:.1}/s (sync",
            self.presents() as f64 / secs
        );
        for (i, n) in self.sync.iter().enumerate() {
            let _ = write!(s, " {i}:{n}");
        }
        s.push_str("); ms/frame");
        for c in Cause::ALL {
            let _ = write!(
                s,
                " {} {:.2}",
                c.name(),
                self.wait_ns[c as usize] as f64 / 1e6 / frames
            );
        }
        let _ = write!(
            s,
            "; dropped {:.1}/s published {:.1}/s publish {:.2}ms; top {}",
            self.dropped as f64 / secs,
            self.published as f64 / secs,
            self.publish_ns as f64 / 1e6 / self.published.max(1) as f64,
            self.top().map_or("none", Cause::name)
        );
        s
    }
}

#[cfg(test)]
#[path = "presentwait_tests.rs"]
mod tests;

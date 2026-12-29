//! The cold-launch library compile counters, phase and line (PLA3, docs/designs/cold-compile.md):
//! the create-to-first-need lead buckets, the in-flight tracker, the cold phase's end rule and the
//! always-on `cold-compile:` line the executor prints next to its `lookahead:` line.
//!
//! Format and bookkeeping only (no clock, no thread, no I/O): times are microseconds the caller
//! reads from its own clock. The executor side is vmmate-gpu's (shader.rs, prewarm.rs).

use alloc::format;
use alloc::string::String;

/// Upper edges of the lead buckets in milliseconds: a lead below 10 ms goes in bucket 0, ..., one of
/// 1000 ms or more in the last.
pub const LEAD_EDGES_MS: [u64; 5] = [10, 50, 100, 250, 1000];

/// Lead buckets: one more than the edges.
pub const LEAD_BUCKETS: usize = LEAD_EDGES_MS.len() + 1;

/// The bucket of a lead of `us` microseconds.
pub fn lead_bucket(us: u64) -> usize {
    LEAD_EDGES_MS
        .iter()
        .position(|&ms| us < ms * 1000)
        .unwrap_or(LEAD_EDGES_MS.len())
}

/// The cold phase ends at a present once no shader was created for this long
/// (`VMMATE_COLD_QUIET_MS` changes it).
pub const QUIET_MS: u64 = 5000;

/// Bounds of `VMMATE_COLD_QUIET_MS`.
pub const QUIET_MS_RANGE: core::ops::RangeInclusive<u64> = 500..=60_000;

/// The cold phase ends at the latest this long after the first shader create.
pub const CAP_MS: u64 = 180_000;

/// `VMMATE_COLD_QUIET_MS`: unset is [`QUIET_MS`]; a decimal number of milliseconds in
/// [`QUIET_MS_RANGE`] is taken; anything else is None (the caller warns and keeps the default).
pub fn parse_quiet_ms(v: Option<&str>) -> Option<u64> {
    let Some(v) = v else {
        return Some(QUIET_MS);
    };
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse().ok().filter(|ms| QUIET_MS_RANGE.contains(ms))
}

/// The executor's cold phase: from its first shader create until the first present after which
/// no shader was created for the quiet period, or the cap. Library jobs queued in it run on
/// every worker but the first, past the P-core count, at the default class; after it on at most
/// the idle lane's threads at the workers' own class (docs/designs/cold-compile.md "The phase").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColdPhase {
    first_create_us: Option<u64>,
    last_create_us: u64,
    /// When it ended, in microseconds after the first create.
    ended_after_us: Option<u64>,
}

impl ColdPhase {
    /// A shader was created at `now_us`: true when this one ends the phase at its cap, so an
    /// executor that never presents leaves it too.
    pub fn create(&mut self, now_us: u64, cap_us: u64) -> bool {
        let first = *self.first_create_us.get_or_insert(now_us);
        self.last_create_us = now_us;
        self.end_if(now_us, first, now_us.saturating_sub(first) >= cap_us)
    }

    /// A present at `now_us`: true when this one ends the phase.
    pub fn present(&mut self, now_us: u64, quiet_us: u64, cap_us: u64) -> bool {
        let Some(first) = self.first_create_us else {
            return false;
        };
        let quiet = now_us.saturating_sub(self.last_create_us) >= quiet_us;
        let capped = now_us.saturating_sub(first) >= cap_us;
        self.end_if(now_us, first, quiet || capped)
    }

    /// Ends the phase at `now_us` when `end` and it has not ended yet: true when it ended now.
    fn end_if(&mut self, now_us: u64, first: u64, end: bool) -> bool {
        if !end || self.ended_after_us.is_some() {
            return false;
        }
        self.ended_after_us = Some(now_us.saturating_sub(first));
        true
    }

    /// A shader was created (the phase began).
    pub fn started(&self) -> bool {
        self.first_create_us.is_some()
    }

    /// The phase is over.
    pub fn ended(&self) -> bool {
        self.ended_after_us.is_some()
    }

    /// Microseconds from the first create to the phase's end (None while it lasts).
    pub fn ended_after_us(&self) -> Option<u64> {
        self.ended_after_us
    }
}

/// Library compiles in flight in one shader cache (one executor): the most at once and the time
/// with two or more.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inflight {
    n: u32,
    max: u32,
    /// When the count last rose to two (valid while `n >= 2`).
    since_us: u64,
    overlap_us: u64,
}

impl Inflight {
    /// A compile started at `now_us`.
    pub fn enter(&mut self, now_us: u64) {
        self.n = self.n.saturating_add(1);
        self.max = self.max.max(self.n);
        if self.n == 2 {
            self.since_us = now_us;
        }
    }

    /// A compile ended at `now_us`. An exit with nothing in flight is ignored.
    pub fn exit(&mut self, now_us: u64) {
        if self.n == 0 {
            return;
        }
        if self.n == 2 {
            self.overlap_us = self
                .overlap_us
                .saturating_add(now_us.saturating_sub(self.since_us));
        }
        self.n -= 1;
    }

    /// The most compiles in flight at once so far.
    pub fn max(&self) -> u32 {
        self.max
    }

    /// Microseconds with two or more compiles in flight, up to the last time the count fell below
    /// two (an overlap still open is added when it closes, so a reader needs no clock).
    pub fn overlap_us(&self) -> u64 {
        self.overlap_us
    }
}

/// One executor's totals since it started.
/// - `libs` .. `worker_lib_us`: every library compile, those on the executor (any thread that is
///   not a prewarm worker) and on the workers.
/// - `need_*`: the executor's first need of a shader's library found it built, waited for another
///   thread's compile of it, or compiled it itself; `wait_us` the time of the `need_wait` calls;
///   `lead` the time from the shader's create to that need by [`lead_bucket`].
/// - `inflight_max`, `overlap_us`: [`Inflight`].
/// - `lib_jobs`: library-lane jobs queued (`VMMATE_COLD_COMPILE=1`; compute shaders included),
///   `lib_in_phase` of them in the cold phase; each one ends `lib_built` (a worker compiled it),
///   `lib_skipped` (another thread had it), `lib_dropped` (the app released the shader, its
///   translation failed or timed out, or the prewarm was cancelled), or is still `lib_pending`
///   (queued or running): `lib_jobs = lib_built + lib_skipped + lib_dropped + lib_pending`, except
///   that a read can count a job that is ending at that moment twice (ended and still pending).
/// - `busy_lib`: urgent or lookahead jobs pushed while no worker was waiting in `pop` and
///   at least one ran a library job. An upper bound on the jobs that waited behind a library
///   compile: one taken by a worker busy on another job counts too, and a push that a woken worker
///   had not yet reacquired the lock for does not.
/// - `phase_ms`: when the cold phase ended, after the first create (0 while it lasts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub libs: u64,
    pub exec_libs: u64,
    pub exec_lib_us: u64,
    pub worker_libs: u64,
    pub worker_lib_us: u64,
    pub need_built: u64,
    pub need_wait: u64,
    pub need_self: u64,
    pub wait_us: u64,
    pub lead: [u64; LEAD_BUCKETS],
    pub inflight_max: u64,
    pub overlap_us: u64,
    pub lib_jobs: u64,
    pub lib_in_phase: u64,
    pub lib_built: u64,
    pub lib_skipped: u64,
    pub lib_dropped: u64,
    pub lib_pending: u64,
    pub busy_lib: u64,
    pub phase_us: u64,
}

/// The largest value printed: every line stays one write under PIPE_BUF (512 on macOS).
pub const MAX_PRINTED: u64 = 999_999_999;

/// The `cold-compile:` line (no newline). The key order is fixed: scripts read it by key.
pub fn line(t: &Totals, why: &str, on: bool) -> String {
    let n = |v: u64| v.min(MAX_PRINTED);
    let ms = |us: u64| n(us / 1000);
    let l = t.lead.map(n);
    format!(
        "vmmate-gpu: cold-compile: v1 why={why} libs={} exec_libs={} exec_lib_ms={} worker_libs={} \
         worker_lib_ms={} need_built={} need_wait={} need_self={} wait_ms={} lead={}/{}/{}/{}/{}/{} \
         inflight_max={} overlap_ms={} lib_jobs={} lib_in_phase={} lib_built={} lib_skipped={} \
         lib_dropped={} lib_pending={} busy_lib={} phase_ms={} mode={}",
        n(t.libs),
        n(t.exec_libs),
        ms(t.exec_lib_us),
        n(t.worker_libs),
        ms(t.worker_lib_us),
        n(t.need_built),
        n(t.need_wait),
        n(t.need_self),
        ms(t.wait_us),
        l[0],
        l[1],
        l[2],
        l[3],
        l[4],
        l[5],
        n(t.inflight_max),
        ms(t.overlap_us),
        n(t.lib_jobs),
        n(t.lib_in_phase),
        n(t.lib_built),
        n(t.lib_skipped),
        n(t.lib_dropped),
        n(t.lib_pending),
        n(t.busy_lib),
        ms(t.phase_us),
        if on { "on" } else { "off" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leads_fall_in_the_bucket_below_their_edge() {
        assert_eq!(lead_bucket(0), 0);
        assert_eq!(lead_bucket(9_999), 0);
        assert_eq!(lead_bucket(10_000), 1);
        assert_eq!(lead_bucket(49_999), 1);
        assert_eq!(lead_bucket(50_000), 2);
        assert_eq!(lead_bucket(99_999), 2);
        assert_eq!(lead_bucket(100_000), 3);
        assert_eq!(lead_bucket(250_000), 4);
        assert_eq!(lead_bucket(999_999), 4);
        assert_eq!(lead_bucket(1_000_000), 5);
        assert_eq!(lead_bucket(u64::MAX), 5);
    }

    #[test]
    fn the_quiet_knob_takes_milliseconds_in_range_only() {
        assert_eq!(parse_quiet_ms(None), Some(QUIET_MS));
        assert_eq!(parse_quiet_ms(Some("500")), Some(500));
        assert_eq!(parse_quiet_ms(Some("60000")), Some(60_000));
        for v in [
            "",
            "499",
            "60001",
            "5s",
            "-1",
            " 5000",
            "99999999999999999999",
        ] {
            assert_eq!(parse_quiet_ms(Some(v)), None, "{v:?}");
        }
    }

    const S: u64 = 1_000_000;

    #[test]
    fn the_phase_lasts_while_shaders_keep_coming_and_ends_at_a_quiet_present() {
        let mut p = ColdPhase::default();
        assert!(
            !p.present(0, 5 * S, 180 * S),
            "no create yet: no phase to end"
        );
        // a load: a create every 130 ms for 40 s, presents in between
        let mut t = S;
        while t < 41 * S {
            assert!(!p.create(t, 180 * S));
            assert!(!p.present(t + 60_000, 5 * S, 180 * S));
            t += 130_000;
        }
        assert!(!p.ended());
        // play: presents, no creates
        assert!(!p.present(t + 4 * S, 5 * S, 180 * S), "4 s quiet");
        assert!(p.present(t + 5 * S, 5 * S, 180 * S), "5 s quiet ends it");
        assert!(p.ended());
        assert_eq!(p.ended_after_us(), Some(t + 4 * S));
        assert!(!p.present(t + 6 * S, 5 * S, 180 * S), "once");
        assert!(!p.create(t + 7 * S, 180 * S));
        assert!(p.ended(), "a later create does not reopen it");
    }

    #[test]
    fn the_phase_ends_at_the_cap_while_shaders_keep_coming() {
        let mut p = ColdPhase::default();
        let mut t = 0;
        while t < 179 * S {
            assert!(!p.create(t, 180 * S));
            assert!(!p.present(t, 5 * S, 180 * S));
            t += S;
        }
        assert!(p.present(180 * S, 5 * S, 180 * S));
        assert_eq!(p.ended_after_us(), Some(180 * S));
    }

    #[test]
    fn an_executor_that_never_presents_leaves_the_phase_at_the_cap_on_a_create() {
        let mut p = ColdPhase::default();
        assert!(!p.create(S, 180 * S));
        assert!(!p.create(180 * S, 180 * S));
        assert!(p.create(181 * S, 180 * S), "the cap, with no present");
        assert_eq!(p.ended_after_us(), Some(180 * S));
        assert!(!p.create(182 * S, 180 * S), "once");
        assert!(!p.present(183 * S, 5 * S, 180 * S));
    }

    #[test]
    fn one_compile_at_a_time_never_overlaps() {
        let mut f = Inflight::default();
        for i in 0..5 {
            f.enter(i * 100);
            f.exit(i * 100 + 84);
        }
        assert_eq!((f.max(), f.overlap_us()), (1, 0));
    }

    #[test]
    fn overlap_is_the_time_with_two_or_more_in_flight() {
        let mut f = Inflight::default();
        f.enter(0);
        f.enter(10); // two from 10
        f.enter(20); // three: still one overlap interval
        f.exit(30);
        f.exit(50); // back to one at 50: 40 us
        assert_eq!((f.max(), f.overlap_us()), (3, 40));
        f.exit(55); // none in flight
        f.enter(70);
        f.enter(80); // two again from 80, still open: not counted yet
        assert_eq!(f.overlap_us(), 40);
        f.exit(110); // closed at 110: 30 us more
        f.exit(120);
        assert_eq!(f.overlap_us(), 70);
    }

    #[test]
    fn an_exit_without_an_enter_and_a_clock_going_back_are_ignored() {
        let mut f = Inflight::default();
        f.exit(5);
        assert_eq!((f.max(), f.overlap_us()), (0, 0));
        f.enter(100);
        f.enter(100);
        f.exit(90);
        assert_eq!(f.overlap_us(), 0);
    }

    #[test]
    fn the_line_has_every_key_in_order() {
        let t = Totals {
            libs: 305,
            exec_libs: 20,
            exec_lib_us: 1_680_000,
            worker_libs: 285,
            worker_lib_us: 25_000_000,
            need_built: 250,
            need_wait: 35,
            need_self: 20,
            wait_us: 900_400,
            lead: [10, 20, 30, 40, 50, 60],
            inflight_max: 7,
            overlap_us: 12_345_678,
            lib_jobs: 300,
            lib_in_phase: 290,
            lib_built: 270,
            lib_skipped: 20,
            lib_dropped: 6,
            lib_pending: 4,
            busy_lib: 3,
            phase_us: 44_000_900,
        };
        assert_eq!(
            line(&t, "tick", true),
            "vmmate-gpu: cold-compile: v1 why=tick libs=305 exec_libs=20 exec_lib_ms=1680 \
             worker_libs=285 worker_lib_ms=25000 need_built=250 need_wait=35 need_self=20 wait_ms=900 \
             lead=10/20/30/40/50/60 inflight_max=7 overlap_ms=12345 lib_jobs=300 lib_in_phase=290 \
             lib_built=270 lib_skipped=20 lib_dropped=6 lib_pending=4 busy_lib=3 phase_ms=44000 \
             mode=on"
        );
        assert!(line(&Totals::default(), "drop", false).ends_with(" phase_ms=0 mode=off"));
    }

    #[test]
    fn the_longest_line_stays_one_write() {
        let m = u64::MAX;
        let t = Totals {
            libs: m,
            exec_libs: m,
            exec_lib_us: m,
            worker_libs: m,
            worker_lib_us: m,
            need_built: m,
            need_wait: m,
            need_self: m,
            wait_us: m,
            lead: [m; LEAD_BUCKETS],
            inflight_max: m,
            overlap_us: m,
            lib_jobs: m,
            lib_in_phase: m,
            lib_built: m,
            lib_skipped: m,
            lib_dropped: m,
            lib_pending: m,
            busy_lib: m,
            phase_us: m,
        };
        let l = line(&t, "quiet", false);
        assert!(l.len() < 511, "{} bytes", l.len());
        assert!(l.contains(" libs=999999999 "));
    }
}

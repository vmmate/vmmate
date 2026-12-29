//! The executor's start-up phase and its `startup:` line (docs/designs/startup-compile.md).
//!
//! The phase runs from the executor's start until the first present after which no prewarm job
//! was queued or running for the quiet period (`VMMATE_STARTUP_QUIET_MS`, default 3 s), or until
//! [`CAP`] after the first created shader. With `VMMATE_STARTUP_COMPILE=1` the prewarm workers run
//! at the default QoS class during it (prewarm.rs `class_for`); for every executor its end prints
//! one `startup:` line, so both arms of an A/B carry it.

use crate::Stats;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Longest phase after the first created shader.
pub(crate) const CAP: Duration = Duration::from_secs(180);
/// Default quiet period (milliseconds).
const QUIET_MS: u64 = 3000;

/// The quiet period: `VMMATE_STARTUP_QUIET_MS` (500..=60000, a measurement knob), else 3 s.
pub(crate) fn quiet() -> Duration {
    static Q: OnceLock<Duration> = OnceLock::new();
    *Q.get_or_init(|| parse_quiet(vmmate_brand::var("VMMATE_STARTUP_QUIET_MS").ok().as_deref()))
}

fn parse_quiet(v: Option<&str>) -> Duration {
    let ms = match v.map(str::trim) {
        None => QUIET_MS,
        Some(s) => match s.parse::<u64>() {
            Ok(n) if (500..=60_000).contains(&n) => n,
            _ => {
                vmmate_gpucmd::diag::line(
                    "vmmate-gpu: ",
                    format_args!("VMMATE_STARTUP_QUIET_MS={s:?} is not 500..=60000: {QUIET_MS}"),
                );
                QUIET_MS
            }
        },
    };
    Duration::from_millis(ms)
}

/// Why the phase ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// A present after the quiet period.
    Quiet,
    /// [`CAP`] after the first created shader.
    Cap,
    /// The executor went first.
    Drop,
    /// Not an end: a present some time after the last `lookahead:` line (that line only,
    /// `Executor::lookahead_present`).
    Tick,
}

impl Why {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Why::Quiet => "quiet",
            Why::Cap => "cap",
            Why::Drop => "drop",
            Why::Tick => "tick",
        }
    }
}

/// One executor's phase.
pub(crate) struct Startup {
    born: Instant,
    first_shader: Option<Instant>,
    presents: u64,
    /// Since when the prewarm queues were found empty at every present (None: not empty at the last).
    quiet_since: Option<Instant>,
    ended: bool,
}

impl Startup {
    pub(crate) fn new(now: Instant) -> Startup {
        Startup {
            born: now,
            first_shader: None,
            presents: 0,
            quiet_since: None,
            ended: false,
        }
    }

    /// The app created a shader.
    pub(crate) fn shader(&mut self, now: Instant) {
        self.first_shader.get_or_insert(now);
    }

    /// A present; `idle`: no prewarm job queued or running. Some: this present ends the phase.
    pub(crate) fn present(&mut self, now: Instant, idle: bool, quiet: Duration) -> Option<Why> {
        if self.ended {
            return None;
        }
        self.presents += 1;
        if self
            .first_shader
            .is_some_and(|t| now.saturating_duration_since(t) >= CAP)
        {
            self.ended = true;
            return Some(Why::Cap);
        }
        // a splash screen presenting before the first shader is not the end of start-up
        if self.first_shader.is_none() || !idle {
            self.quiet_since = None;
            return None;
        }
        let since = *self.quiet_since.get_or_insert(now);
        if now.saturating_duration_since(since) < quiet {
            return None;
        }
        self.ended = true;
        Some(Why::Quiet)
    }

    pub(crate) fn ended(&self) -> bool {
        self.ended
    }

    /// The executor goes: true when the phase was still running and the executor created a
    /// shader (its line is due now; an executor that never drew prints nothing).
    pub(crate) fn end_at_drop(&mut self) -> bool {
        let due = !self.ended && self.first_shader.is_some();
        self.ended = true;
        due
    }

    /// The app created a shader.
    pub(crate) fn shaders(&self) -> bool {
        self.first_shader.is_some()
    }

    pub(crate) fn presents(&self) -> u64 {
        self.presents
    }

    /// Seconds since the executor started.
    pub(crate) fn elapsed(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.born).as_secs_f64()
    }
}

/// The create-time mode in effect: `startup` (`VMMATE_STARTUP_COMPILE=1`), `create`
/// (`VMMATE_PREWARM_CREATE=1` alone) or `off`.
pub(crate) fn mode() -> &'static str {
    if crate::prewarm::startup_enabled() {
        "startup"
    } else if crate::prewarm::create_enabled() {
        "create"
    } else {
        "off"
    }
}

/// The `startup:` line from the executor's counters at the phase's end (key order is fixed:
/// scripts and OBS1's stats line read it by key). SUC2's keys are on [`pipes_line`]. Whole (one
/// write, never split) while every count stays below 10^10 (`the_lines_never_split`).
pub(crate) fn line(s: &Stats, why: Why, t: f64, presents: u64, mode: &str) -> String {
    let ms = |us: u64| us / 1000;
    format!(
        "vmmate-gpu: startup: v1 why={} t={t:.1} presents={presents} libs={} libs_fast={} \
         exec_libs={} exec_lib_ms={} worker_libs={} worker_lib_ms={} compile_waits={} \
         compile_wait_ms={} prewarm_ready={} prewarm_waited={} create_jobs={} create_built={} \
         seed={} xlate={} xlate_cache_hits={} xlate_cache_misses={} workers={} nocopy_failed={} \
         mode={mode}",
        why.name(),
        s.lib_exec + s.lib_worker,
        s.lib_fast,
        s.lib_exec,
        ms(s.lib_exec_us),
        s.lib_worker,
        ms(s.lib_worker_us),
        s.compile_waits,
        ms(s.pipeline_build_us),
        s.prewarm_ready,
        s.prewarm_waited,
        s.prewarm_create_jobs,
        s.prewarm_create_built,
        s.prewarm_entries,
        s.shaders_compiled,
        s.xlate_cache_hits,
        s.xlate_cache_misses,
        s.prewarm_workers,
        s.memory_nocopy_failed,
    )
}

/// The `startup-pipes:` line, SUC2's keys (startup-pipelines.md), written right after [`line`]
/// with the same `why`; `pipes`: `VMMATE_STARTUP_PIPELINES=1`. Whole at any value.
pub(crate) fn pipes_line(s: &Stats, why: Why, pipes: bool) -> String {
    let ms = |us: u64| us / 1000;
    format!(
        "vmmate-gpu: startup-pipes: v1 why={} lib_wait_ms={} pipe_wait_ms={} first_ready={} \
         base_ready={} guesses={} guess_taken={} guess_wasted={} fallbacks={} taken_over={} \
         translate_timeouts={} first_bases={} pipes={}",
        why.name(),
        ms(s.pipe_lib_wait_us),
        ms(s.pipeline_build_us.saturating_sub(s.pipe_lib_wait_us)),
        s.prewarm_ready + s.pipe_base_ready,
        s.pipe_base_ready,
        s.guesses,
        s.guess_taken,
        s.guess_wasted,
        s.pipe_fallbacks,
        s.prewarm_taken_over,
        s.prewarm_translate_timeouts,
        s.pipe_first_bases,
        if pipes { "on" } else { "off" },
    )
}

/// Writes a [`line`], a [`pipes_line`] or the `lookahead:` line (`crate::lookahead::line`) with
/// vmmate-gpucmd's `diag::line`: one write of the whole line (each stays under 512 bytes), never a
/// panic or a wait.
pub(crate) fn print(l: &str) {
    const HEAD: &str = "vmmate-gpu: ";
    let body = l.strip_prefix(HEAD).unwrap_or(l);
    vmmate_gpucmd::diag::line(HEAD, format_args!("{body}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: Duration = Duration::from_secs(3);

    #[test]
    fn the_phase_ends_after_a_present_and_a_quiet_period() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Startup::new(t0);
        s.shader(at(10));
        assert_eq!(s.present(at(100), true, Q), None, "the quiet period starts");
        assert_eq!(
            s.present(at(2000), false, Q),
            None,
            "a queued job resets it"
        );
        assert_eq!(s.present(at(2500), true, Q), None);
        assert_eq!(s.present(at(5400), true, Q), None, "2.9 s quiet");
        assert_eq!(s.present(at(5500), true, Q), Some(Why::Quiet));
        assert!(s.ended());
        assert_eq!(s.present(at(9000), true, Q), None, "once");
        assert_eq!(s.presents(), 5);
        assert!(!s.end_at_drop(), "already printed");
    }

    #[test]
    fn presents_before_the_first_shader_never_end_the_phase() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut s = Startup::new(t0);
        for ms in (0..10_000).step_by(500) {
            assert_eq!(s.present(at(ms), true, Q), None, "splash at {ms} ms");
        }
        s.shader(at(10_000));
        assert_eq!(
            s.present(at(10_100), true, Q),
            None,
            "the quiet period starts now"
        );
        assert_eq!(s.present(at(13_000), true, Q), None);
        assert_eq!(s.present(at(13_100), true, Q), Some(Why::Quiet));
    }

    #[test]
    fn the_phase_never_ends_before_a_present_and_ends_at_the_cap() {
        let t0 = Instant::now();
        let mut s = Startup::new(t0);
        s.shader(t0);
        assert!(!s.ended(), "no present: still running however long");
        assert_eq!(
            s.present(t0 + CAP - Duration::from_millis(1), false, Q),
            None
        );
        assert_eq!(s.present(t0 + CAP, false, Q), Some(Why::Cap));
    }

    #[test]
    fn drop_prints_only_for_an_executor_that_created_shaders() {
        let t0 = Instant::now();
        let mut quiet = Startup::new(t0);
        assert!(!quiet.end_at_drop());
        let mut busy = Startup::new(t0);
        busy.shader(t0);
        assert!(busy.end_at_drop());
        assert!(!busy.end_at_drop());
    }

    #[test]
    fn the_quiet_knob_takes_500_to_60000_ms() {
        assert_eq!(parse_quiet(None), Duration::from_millis(3000));
        assert_eq!(parse_quiet(Some("500")), Duration::from_millis(500));
        assert_eq!(parse_quiet(Some(" 60000 ")), Duration::from_millis(60000));
        for bad in ["499", "60001", "x", "-1", ""] {
            assert_eq!(
                parse_quiet(Some(bad)),
                Duration::from_millis(3000),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_line_names_every_key_in_order() {
        let s = Stats {
            lib_exec: 3,
            lib_exec_us: 45_000,
            lib_worker: 7,
            lib_worker_us: 70_999,
            lib_fast: 2,
            compile_waits: 4,
            pipeline_build_us: 12_345,
            prewarm_create_jobs: 9,
            prewarm_create_built: 7,
            shaders_compiled: 10,
            xlate_cache_hits: 6,
            xlate_cache_misses: 4,
            prewarm_workers: 4,
            memory_nocopy_failed: 1,
            ..Stats::default()
        };
        assert_eq!(
            line(&s, Why::Quiet, 12.34, 120, "startup"),
            "vmmate-gpu: startup: v1 why=quiet t=12.3 presents=120 libs=10 libs_fast=2 exec_libs=3 \
             exec_lib_ms=45 worker_libs=7 worker_lib_ms=70 compile_waits=4 compile_wait_ms=12 \
             prewarm_ready=0 prewarm_waited=0 create_jobs=9 create_built=7 seed=0 xlate=10 \
             xlate_cache_hits=6 xlate_cache_misses=4 workers=4 nocopy_failed=1 mode=startup"
        );
    }

    #[test]
    fn the_pipes_line_names_its_keys_and_splits_the_build_time() {
        let s = Stats {
            pipeline_build_us: 9_600_000,
            pipe_lib_wait_us: 1_200_500,
            prewarm_ready: 30,
            pipe_base_ready: 12,
            guesses: 50,
            guess_taken: 30,
            guess_wasted: 15,
            pipe_fallbacks: 2,
            prewarm_taken_over: 3,
            prewarm_translate_timeouts: 1,
            pipe_first_bases: 40,
            ..Stats::default()
        };
        assert!(line(&s, Why::Cap, 1.0, 1, "startup").contains(" compile_wait_ms=9600 "));
        let l = pipes_line(&s, Why::Cap, true);
        assert_eq!(
            l,
            "vmmate-gpu: startup-pipes: v1 why=cap lib_wait_ms=1200 pipe_wait_ms=8399 \
             first_ready=42 base_ready=12 guesses=50 guess_taken=30 guess_wasted=15 fallbacks=2 \
             taken_over=3 translate_timeouts=1 first_bases=40 pipes=on"
        );
        let keys: Vec<&str> = l
            .split(' ')
            .skip(3)
            .filter_map(|kv| kv.split_once('=').map(|(k, _)| k))
            .collect();
        assert_eq!(keys.len(), 13, "why and SUC2's 12 keys: {keys:?}");
        let odd = Stats {
            pipeline_build_us: 10,
            pipe_lib_wait_us: 5_000,
            ..Stats::default()
        };
        assert!(
            pipes_line(&odd, Why::Drop, false).contains(" pipe_wait_ms=0 "),
            "never below zero"
        );
    }

    /// The worst cases stay whole (one write of at most vmmate-gpucmd's diag::MAX_LINE, newline
    /// included): `startup:` with every count and millisecond value at 10 digits (10^10 ms is
    /// 115 days), `startup-pipes:` at any value; the longest `why` and `mode`.
    #[test]
    fn the_lines_never_split() {
        const BIG: u64 = 9_999_999_999;
        let us = BIG * 1000 + 999;
        let s = Stats {
            lib_exec: BIG / 2,
            lib_worker: BIG / 2,
            lib_exec_us: us,
            lib_worker_us: us,
            lib_fast: BIG,
            compile_waits: BIG,
            pipeline_build_us: us,
            prewarm_ready: BIG,
            prewarm_waited: BIG,
            prewarm_create_jobs: BIG,
            prewarm_create_built: BIG,
            prewarm_entries: BIG,
            shaders_compiled: BIG,
            xlate_cache_hits: BIG,
            xlate_cache_misses: BIG,
            prewarm_workers: BIG,
            memory_nocopy_failed: BIG,
            ..Stats::default()
        };
        let main = line(&s, Why::Quiet, BIG as f64 + 0.9, BIG, "startup");
        assert!(main.contains(" libs=9999999998 "), "{main}");
        assert!(
            main.len() < vmmate_gpucmd::diag::MAX_LINE,
            "{}: {main}",
            main.len()
        );
        let p = Stats {
            pipeline_build_us: u64::MAX,
            pipe_lib_wait_us: 0,
            prewarm_ready: u64::MAX / 2,
            pipe_base_ready: u64::MAX / 2,
            guesses: u64::MAX,
            guess_taken: u64::MAX,
            guess_wasted: u64::MAX,
            pipe_fallbacks: u64::MAX,
            prewarm_taken_over: u64::MAX,
            prewarm_translate_timeouts: u64::MAX,
            pipe_first_bases: u64::MAX,
            ..Stats::default()
        };
        let pipes = pipes_line(&p, Why::Quiet, false);
        assert!(
            pipes.len() < vmmate_gpucmd::diag::MAX_LINE,
            "{}: {pipes}",
            pipes.len()
        );
    }
}

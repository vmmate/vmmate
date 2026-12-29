//! Present feedback (BET-PRESENT S1, C1; `VMMATE_PRESENT_FEEDBACK=1`): what the display did with each
//! image a layer feed presented. Metal calls a drawable's presented handler once with the host time
//! the drawable reached the screen, or 0 when it never did (a newer drawable replaced it); this
//! model turns those reports into displayed and dropped frames, present-to-display time
//! (MsUntilDisplayed), display-to-display intervals and an animation-error proxy (the app's
//! post-to-post delta against the display's shown-to-shown delta), as counter deltas for the
//! boundary stats and a summary line.
//!
//! Covered: layer feeds (winemac layers and PR1's presenter-hosted ones). The frame feed (Vulkan,
//! and D3D during frame generation) and D3D zero-copy presents report nothing, so zero displayed
//! and zero dropped means no feedback, not nothing shown. Generated images have no handler; the
//! feed records them ([`DisplayStats::on_generated`]) so the interval spanning one is not late.
//!
//! Handlers run on Metal's threads in no guaranteed order: a report older than the newest shown
//! one counts as displayed (with its present-to-display time) but takes no interval or animation
//! sample, so an out-of-order pair never yields a negative or doubled interval. All times are
//! nanoseconds of one host clock (`mach_absolute_time`, CACurrentMediaTime's).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Histogram bucket width (100 us) and bucket count (100 ms; longer samples land in the last).
const BUCKET_NS: u64 = 100_000;
const BUCKETS: usize = 1000;
/// Summary lines at most this often (ns of reports' host time).
pub const SUMMARY_EVERY_NS: u64 = 5_000_000_000;
/// Generated images remembered for the late check (frame generation shows at most one per real
/// image, so a few cover the reports still in flight).
const GENS: usize = 8;

/// `VMMATE_PRESENT_FEEDBACK`: on unless `0`.
pub fn switch(v: Option<&str>) -> bool {
    v.map(str::trim) != Some("0")
}

/// Counter deltas since the last [`DisplayStats::take`] (boundary-stats columns).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Delta {
    /// Presented drawables that reached the screen.
    pub displayed: u64,
    /// Presented drawables that never did.
    pub dropped: u64,
    /// Sum of post-to-display times of displayed drawables.
    pub p2d_ns: u64,
    /// Display intervals longer than 1.5 refresh periods (a refresh shown twice), plus one
    /// period per generated image shown between the two.
    pub late: u64,
    /// Sum of |post delta - display delta| over consecutive displayed drawables.
    pub anim_err_ns: u64,
}

/// A fixed-width histogram for percentiles.
#[derive(Clone, Debug)]
struct Hist {
    b: Vec<u32>,
    n: u64,
}

impl Hist {
    fn new() -> Hist {
        Hist {
            b: vec![0; BUCKETS],
            n: 0,
        }
    }

    fn add(&mut self, ns: u64) {
        let i = usize::try_from(ns / BUCKET_NS).map_or(BUCKETS - 1, |i| i.min(BUCKETS - 1));
        self.b[i] = self.b[i].saturating_add(1);
        self.n = self.n.saturating_add(1);
    }

    /// The upper edge of the bucket holding the `pct` percentile (ns); 0 with no samples.
    fn pct(&self, pct: u64) -> u64 {
        if self.n == 0 {
            return 0;
        }
        let want = self.n.saturating_mul(pct).div_ceil(100).max(1);
        let mut seen = 0u64;
        for (i, &c) in self.b.iter().enumerate() {
            seen = seen.saturating_add(u64::from(c));
            if seen >= want {
                return (i as u64 + 1) * BUCKET_NS;
            }
        }
        BUCKETS as u64 * BUCKET_NS
    }

    fn clear(&mut self) {
        self.b.fill(0);
        self.n = 0;
    }
}

/// One feed's display statistics.
#[derive(Clone, Debug)]
pub struct DisplayStats {
    refresh_ns: u64,
    delta: Delta,
    total: Delta,
    /// The newest shown drawable: (post time, shown time).
    last: Option<(u64, u64)>,
    /// Since the last summary.
    window: Delta,
    window_start: Option<u64>,
    intervals: Hist,
    p2d: Hist,
    /// The post times of the real images the newest generated ones were shown before.
    gens: [u64; GENS],
    gen_next: usize,
}

impl DisplayStats {
    /// Statistics for a display refreshing every `refresh_ns` (0: 60 Hz).
    pub fn new(refresh_ns: u64) -> DisplayStats {
        DisplayStats {
            refresh_ns: if refresh_ns == 0 {
                16_666_667
            } else {
                refresh_ns
            },
            delta: Delta::default(),
            total: Delta::default(),
            last: None,
            window: Delta::default(),
            window_start: None,
            intervals: Hist::new(),
            p2d: Hist::new(),
            gens: [0; GENS],
            gen_next: 0,
        }
    }

    /// A generated image (no presented handler) was shown just before the real image posted
    /// at `real_posted_ns`: the display interval that ends at that real image spans it.
    pub fn on_generated(&mut self, real_posted_ns: u64) {
        self.gens[self.gen_next] = real_posted_ns;
        self.gen_next = (self.gen_next + 1) % GENS;
    }

    /// One presented handler's report: the image was posted at `posted_ns` and shown at
    /// `shown_ns` (None: never shown).
    pub fn on_presented(&mut self, posted_ns: u64, shown_ns: Option<u64>) {
        let mut d = Delta::default();
        match shown_ns {
            None => d.dropped = 1,
            Some(shown) => {
                d.displayed = 1;
                let p2d = shown.saturating_sub(posted_ns);
                d.p2d_ns = p2d;
                self.p2d.add(p2d);
                match self.last {
                    Some((last_posted, last_shown)) if shown > last_shown => {
                        let interval = shown - last_shown;
                        self.intervals.add(interval);
                        let gens = self
                            .gens
                            .iter()
                            .filter(|&&g| g > last_posted && g <= posted_ns)
                            .count() as u64;
                        let due = self.refresh_ns.saturating_mul(3 + 2 * gens);
                        if interval.saturating_mul(2) > due {
                            d.late = 1;
                        }
                        d.anim_err_ns = interval.abs_diff(posted_ns.saturating_sub(last_posted));
                        self.last = Some((posted_ns, shown));
                    }
                    Some(_) => {}
                    None => self.last = Some((posted_ns, shown)),
                }
                self.window_start.get_or_insert(shown);
            }
        }
        for t in [&mut self.delta, &mut self.window, &mut self.total] {
            t.displayed = t.displayed.saturating_add(d.displayed);
            t.dropped = t.dropped.saturating_add(d.dropped);
            t.p2d_ns = t.p2d_ns.saturating_add(d.p2d_ns);
            t.late = t.late.saturating_add(d.late);
            t.anim_err_ns = t.anim_err_ns.saturating_add(d.anim_err_ns);
        }
    }

    /// The display's refresh period from now on (0: 60 Hz).
    pub fn set_refresh(&mut self, refresh_ns: u64) {
        self.refresh_ns = if refresh_ns == 0 {
            16_666_667
        } else {
            refresh_ns
        };
    }

    /// Every report so far.
    pub fn totals(&self) -> Delta {
        self.total
    }

    /// The counter deltas since the last call.
    pub fn take(&mut self) -> Delta {
        core::mem::take(&mut self.delta)
    }

    /// A summary line of the window since the last one, when `now_ns` is at least
    /// [`SUMMARY_EVERY_NS`] past its first shown drawable; the window starts over.
    pub fn summary(&mut self, now_ns: u64) -> Option<String> {
        self.summary_after(now_ns, SUMMARY_EVERY_NS)
    }

    /// The summary line of whatever the window holds (the feed stopping or going idle).
    pub fn final_summary(&mut self, now_ns: u64) -> Option<String> {
        self.summary_after(now_ns, 1)
    }

    fn summary_after(&mut self, now_ns: u64, min_span: u64) -> Option<String> {
        let start = self.window_start?;
        let span = now_ns.checked_sub(start)?;
        if span < min_span {
            return None;
        }
        let w = core::mem::take(&mut self.window);
        let ms = |ns: u64| ns as f64 / 1e6;
        let per_s = |n: u64| n as f64 * 1e9 / span as f64;
        let mean = |sum: u64, n: u64| sum.checked_div(n).map_or(0.0, ms);
        let line = alloc::format!(
            "present feedback: displayed {} ({:.1}/s) dropped {} ({:.1}/s) late {} p2d mean {:.2} ms p99 {:.1} ms interval p50 {:.1} ms p99 {:.1} ms anim err mean {:.2} ms over {:.1} s",
            w.displayed,
            per_s(w.displayed),
            w.dropped,
            per_s(w.dropped),
            w.late,
            mean(w.p2d_ns, w.displayed),
            ms(self.p2d.pct(99)),
            ms(self.intervals.pct(50)),
            ms(self.intervals.pct(99)),
            mean(w.anim_err_ns, self.intervals.n),
            span as f64 / 1e9,
        );
        self.intervals.clear();
        self.p2d.clear();
        self.window_start = None;
        Some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u64 = 16_666_667;

    #[test]
    fn steady_display_counts_frames_and_intervals() {
        let mut s = DisplayStats::new(R);
        for i in 0..10u64 {
            s.on_presented(i * R, Some(i * R + 2 * R));
        }
        let d = s.take();
        assert_eq!((d.displayed, d.dropped, d.late), (10, 0, 0));
        assert_eq!(d.p2d_ns, 10 * 2 * R);
        assert_eq!(d.anim_err_ns, 0);
        assert_eq!(s.take(), Delta::default(), "take resets");
        assert_eq!(s.totals().displayed, 10, "totals stay");
    }

    #[test]
    fn the_switch_is_on_unless_zero() {
        assert!(switch(None));
        assert!(switch(Some("1")));
        assert!(!switch(Some("0")));
        assert!(!switch(Some(" 0 ")));
    }

    #[test]
    fn a_120_hz_refresh_moves_the_late_threshold() {
        let mut s = DisplayStats::new(0);
        s.set_refresh(R / 2);
        s.on_presented(0, Some(R / 2));
        s.on_presented(R / 2, Some(R));
        s.on_presented(R, Some(2 * R));
        assert_eq!(s.take().late, 1, "a 16.7 ms interval is late at 120 Hz");
    }

    #[test]
    fn drops_and_a_repeated_refresh_are_counted() {
        let mut s = DisplayStats::new(R);
        s.on_presented(0, Some(R));
        s.on_presented(R / 2, None);
        // shown two refreshes after the previous one: one refresh repeated
        s.on_presented(R, Some(3 * R));
        let d = s.take();
        assert_eq!((d.displayed, d.dropped, d.late), (2, 1, 1));
        assert_eq!(d.anim_err_ns, 2 * R - R);
    }

    #[test]
    fn out_of_order_reports_take_no_interval() {
        let mut s = DisplayStats::new(R);
        s.on_presented(R, Some(2 * R));
        s.on_presented(0, Some(R));
        s.on_presented(2 * R, Some(3 * R));
        let d = s.take();
        assert_eq!((d.displayed, d.late, d.anim_err_ns), (3, 0, 0));
        assert_eq!(s.intervals.n, 1, "only the in-order pair");
    }

    #[test]
    fn a_shown_time_before_the_post_gives_zero_not_a_wrap() {
        let mut s = DisplayStats::new(R);
        s.on_presented(5 * R, Some(R));
        assert_eq!(s.take().p2d_ns, 0);
    }

    #[test]
    fn summary_waits_for_its_window_and_starts_over() {
        let mut s = DisplayStats::new(R);
        assert_eq!(s.summary(u64::MAX), None, "nothing shown yet");
        for i in 0..300u64 {
            s.on_presented(i * R, Some(i * R + R));
        }
        assert_eq!(s.summary(R + SUMMARY_EVERY_NS - 1), None);
        let line = s.summary(R + SUMMARY_EVERY_NS).expect("due");
        assert!(
            line.starts_with("present feedback: displayed 300 (60.0/s) dropped 0"),
            "{line}"
        );
        assert!(line.contains("interval p50 16.7 ms p99 16.7 ms"), "{line}");
        assert_eq!(s.summary(u64::MAX), None, "window starts over");
    }

    /// P1: bogus Metal times (a presented time near u64::MAX) saturate instead of overflowing
    /// inside the handler (a debug build would abort in the extern "C" block invoke).
    #[test]
    fn bogus_times_saturate() {
        let mut s = DisplayStats::new(R);
        s.on_presented(0, Some(R));
        s.on_presented(R, Some(u64::MAX));
        s.on_presented(2 * R, Some(u64::MAX - 1));
        s.on_presented(0, Some(u64::MAX));
        let d = s.take();
        assert_eq!((d.displayed, d.late), (4, 1));
        assert_eq!(d.p2d_ns, u64::MAX);
        assert!(s.summary(u64::MAX).is_some());
    }

    /// P2: with frame generation a real image's display interval spans the generated one (no
    /// presented handler), which is not a repeated refresh; a longer one still is.
    #[test]
    fn a_generated_image_between_is_not_a_late_frame() {
        let mut s = DisplayStats::new(R);
        s.on_presented(0, Some(R));
        s.on_generated(2 * R);
        s.on_presented(2 * R, Some(3 * R));
        assert_eq!(
            s.take().late,
            0,
            "two refreshes with one generated image between"
        );
        s.on_generated(4 * R);
        s.on_presented(4 * R, Some(6 * R));
        assert_eq!(
            s.take().late,
            1,
            "three refreshes with one generated image between"
        );
        s.on_presented(5 * R, Some(8 * R));
        assert_eq!(
            s.take().late,
            1,
            "a generated image outside the posts does not count"
        );
    }

    /// P4: the last window is summarised on stop even when it is shorter than the period.
    #[test]
    fn final_summary_takes_a_short_window() {
        let mut s = DisplayStats::new(R);
        assert_eq!(s.final_summary(u64::MAX), None, "nothing shown");
        s.on_presented(0, Some(R));
        s.on_presented(R, Some(2 * R));
        assert_eq!(s.summary(3 * R), None);
        let line = s.final_summary(3 * R).expect("a short window");
        assert!(line.starts_with("present feedback: displayed 2 "), "{line}");
        assert_eq!(s.final_summary(4 * R), None, "window starts over");
    }

    #[test]
    fn huge_samples_land_in_the_last_bucket() {
        let mut h = Hist::new();
        h.add(u64::MAX);
        assert_eq!(h.pct(99), BUCKETS as u64 * BUCKET_NS);
        assert_eq!(Hist::new().pct(50), 0);
    }
}

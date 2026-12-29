//! Headless frame cap (`VMMATE_HEADLESS_FRAME_CAP=1`, default off; docs/designs/headless-frame-cap.md).
//!
//! A zero-copy Present copies the image into its window's frame file on the GPU (two full-image
//! copies with the frame copy queue on) and publishes it through the presenter thread (two wake-ups).
//! Headless, no presenter reads the frame: only a screenshot or GDI drawing into the same frame
//! does, so a 400 or 1,200 FPS run pays that copy and publication hundreds of times a second for
//! nothing. With the switch on, while no presenter listens on the frames directory's doorbell
//! ([`crate::doorbell::has_reader`]), a frame takes at most one copy per refresh of the virtual
//! screen (`VMMATE_SCREEN`'s rate, default 60 Hz) for each window presenting into it; the other
//! Presents are deferred (`Target::Defer`): the executor keeps the texture and its thread copies it
//! one refresh later unless a newer Present of the window came first, so the newest image always
//! lands, also when the app stops presenting. The copy after a deferred Present is a whole image (a
//! dirty-region copy would assume the frame holds the deferred one). A presenter that appears is seen
//! at its next doorbell open (at most every 500 ms) and every Present copies again from then on.
//! Applied by the Direct3D sink only (gpu.rs `FrameSink::target`), to Presents with sync interval 0
//! drained on an executor thread ([`applies`]): OpenGL and Vulkan frame copies have no deferred path
//! and stay uncapped. A deferral is dropped when any command ran after it (the app may be drawing
//! into the same back buffer); the next Present then lands.

#![cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "the cap is applied by the GPU present path (gpu.rs) only"
    )
)]

use std::time::{Duration, Instant};

/// `VMMATE_HEADLESS_FRAME_CAP=1` (read once).
pub fn on() -> bool {
    #[cfg(test)]
    if let Some(on) = TEST_ON.with(std::cell::Cell::get) {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| switch_value(std::env::var("VMMATE_HEADLESS_FRAME_CAP").ok().as_deref()))
}

/// Whether a value of the switch turns it on: exactly "1" (default off until its A/B).
pub fn switch_value(v: Option<&str>) -> bool {
    v == Some("1")
}

#[cfg(test)]
thread_local! {
    static TEST_ON: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Whether the cap applies to a Present: the switch `on`, a Present with sync interval 0 (a
/// paced one already comes at most once per refresh), of a texture no other executor may write
/// (not `shared`: the deferral's write check counts this executor's commands only), and a drain
/// whose deferred Presents an executor thread's timer shows later (`timer`:
/// `VMMATE_GPU_KICK_ASYNC` not `0` and the drain on a session with an executor thread).
/// Otherwise every Present copies.
pub(crate) fn applies(on: bool, sync_interval: u32, shared: bool, timer: bool) -> bool {
    on && sync_interval == 0 && !shared && timer
}

/// The shortest time between two copies into an unread frame: one refresh of the virtual screen
/// (read once).
pub(crate) fn period() -> Duration {
    static P: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *P.get_or_init(|| Duration::from_secs(1) / crate::screen_refresh().max(1))
}

/// What a Present does with its frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Copy; `whole`: a Present was skipped since the last copy, so the copy cannot be partial.
    Copy { whole: bool },
    /// No copy: the frame keeps its last image.
    Skip,
}

/// Windows a frame keeps cap state for; past it, the window copied longest ago is forgotten
/// (its next Present copies).
const WINDOWS: usize = 8;

/// One frame's cap state, per window presenting into it: two swap chains in one root window
/// each get their copy per refresh.
#[derive(Default, Debug)]
pub(crate) struct FrameCap {
    windows: Vec<(u64, Slot)>,
}

#[derive(Default, Debug)]
struct Slot {
    last_copy: Option<Instant>,
    skipped: bool,
}

impl FrameCap {
    /// A Present of window `hwnd` at `now`: with a `reader` (a presenter) every one copies;
    /// without, at most one per `period` for each window.
    pub(crate) fn admit(
        &mut self,
        hwnd: u64,
        now: Instant,
        reader: bool,
        period: Duration,
    ) -> Decision {
        let i = match self.windows.iter().position(|(h, _)| *h == hwnd) {
            Some(i) => i,
            None => {
                if self.windows.len() >= WINDOWS
                    && let Some(oldest) = self
                        .windows
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, (_, s))| s.last_copy)
                        .map(|(i, _)| i)
                {
                    self.windows.swap_remove(oldest);
                }
                self.windows.push((hwnd, Slot::default()));
                self.windows.len() - 1
            }
        };
        let s = &mut self.windows[i].1;
        let recent = s
            .last_copy
            .and_then(|t| now.checked_duration_since(t))
            .is_some_and(|d| d < period);
        if !reader && recent {
            s.skipped = true;
            return Decision::Skip;
        }
        s.last_copy = Some(now);
        Decision::Copy {
            whole: std::mem::take(&mut s.skipped),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Duration = Duration::from_micros(16_667);
    const MS: Duration = Duration::from_millis(1);
    const PART: Decision = Decision::Copy { whole: false };
    const WHOLE: Decision = Decision::Copy { whole: true };
    const W: u64 = 0x1_0040;

    #[test]
    fn without_a_reader_one_copy_per_refresh() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        assert_eq!(c.admit(W, t, false, P), PART, "the first Present copies");
        // 400 FPS: 2.5 ms apart
        let skipped = (1..=6)
            .filter(|&i| {
                c.admit(W, t + i * 2500 * Duration::from_micros(1), false, P) == Decision::Skip
            })
            .count();
        assert_eq!(skipped, 6, "6 Presents inside one refresh");
        assert_eq!(
            c.admit(W, t + P, false, P),
            WHOLE,
            "one refresh later, a whole copy"
        );
        assert_eq!(c.admit(W, t + P + MS, false, P), Decision::Skip);
    }

    #[test]
    fn a_reader_uncaps_at_its_first_present() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        c.admit(W, t, false, P);
        assert_eq!(c.admit(W, t + MS, false, P), Decision::Skip);
        assert_eq!(
            c.admit(W, t + 2 * MS, true, P),
            WHOLE,
            "the presenter's first Present copies, whole after the skip"
        );
        for i in 3..10 {
            assert_eq!(
                c.admit(W, t + i * MS, true, P),
                PART,
                "every Present with a reader"
            );
        }
    }

    #[test]
    fn a_skip_makes_the_next_copy_whole_once() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        assert_eq!(c.admit(W, t, false, P), PART);
        assert_eq!(
            c.admit(W, t + 2 * P, false, P),
            PART,
            "no skip in between: partial allowed"
        );
        assert_eq!(c.admit(W, t + 2 * P + MS, false, P), Decision::Skip);
        assert_eq!(c.admit(W, t + 3 * P + MS, false, P), WHOLE);
        assert_eq!(
            c.admit(W, t + 4 * P + MS, false, P),
            PART,
            "only the first copy after a skip"
        );
    }

    #[test]
    fn slow_presents_are_never_skipped() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        for i in 0..20 {
            assert_eq!(
                c.admit(W, t + i * 20 * MS, false, P),
                PART,
                "50 FPS < 60 Hz"
            );
        }
    }

    #[test]
    fn two_windows_in_one_frame_each_get_their_copy() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        let w2 = W + 0x10;
        // two swap chains in one root window, 1,200 FPS each, interleaved over 20 frames (16.7 ms)
        let mut got = [0, 0];
        for i in 0..20u32 {
            let at = t + i * Duration::from_micros(833);
            got[0] += usize::from(c.admit(W, at, false, P) != Decision::Skip);
            got[1] += usize::from(
                c.admit(w2, at + Duration::from_micros(400), false, P) != Decision::Skip,
            );
        }
        assert_eq!(
            got,
            [1, 1],
            "one copy per refresh each: neither starves the other"
        );
        assert_eq!(c.admit(W, t + P, false, P), WHOLE);
        assert_eq!(c.admit(w2, t + P + MS, false, P), WHOLE);
    }

    #[test]
    fn a_forgotten_window_copies_at_its_next_present() {
        let mut c = FrameCap::default();
        let t = Instant::now();
        for h in 0..WINDOWS as u64 + 1 {
            assert_eq!(c.admit(h, t + MS * h as u32, false, P), PART);
        }
        assert_eq!(c.windows.len(), WINDOWS, "bounded");
        assert!(
            c.admit(0, t + 10 * MS, false, P) != Decision::Skip,
            "window 0 (copied longest ago) was forgotten: it copies"
        );
        assert_eq!(
            c.admit(WINDOWS as u64, t + 11 * MS, false, P),
            Decision::Skip
        );
    }

    #[test]
    fn paced_presents_and_drains_without_a_timer_always_copy() {
        assert!(
            applies(true, 0, false, true),
            "sync 0 on an executor thread"
        );
        for sync in 1..=4 {
            assert!(
                !applies(true, sync, false, true),
                "sync interval {sync}: never capped"
            );
        }
        assert!(
            !applies(true, 0, false, false),
            "no executor thread or VMMATE_GPU_KICK_ASYNC=0: nothing would show a deferral"
        );
        assert!(!applies(false, 0, false, true), "switch off");
    }

    #[test]
    fn shared_textures_always_copy() {
        assert!(
            !applies(true, 0, true, true),
            "another executor may write a shared texture while a deferral waits"
        );
    }

    #[test]
    fn switch_is_exactly_one() {
        assert!(switch_value(Some("1")));
        for v in [None, Some("0"), Some(""), Some("on"), Some("11")] {
            assert!(!switch_value(v), "{v:?}");
        }
        TEST_ON.with(|o| o.set(Some(true)));
        assert!(on());
        TEST_ON.with(|o| o.set(None));
    }
}

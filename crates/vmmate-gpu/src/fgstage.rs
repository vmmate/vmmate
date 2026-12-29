//! The paced present stage: what a feed thread ([`crate::feed`]) does with
//! each real image when performance mode interp is on. It keeps the previous real image's slot
//! (the feed holds it), asks the cadence (`fg::Cadence`, on the display's vblank grid from VS1
//! when it publishes one) whether a generated image goes first, picks the generator (`fg::choose`:
//! MetalFX's interpolator where this GPU and system have it and the switch asks for it, else the
//! flow), makes it with the newer image's depth when the executor found one (B4) and the static
//! HUD kept (B5), and says when each image is shown: a layer feed presents the generated image
//! at `gen_at` and the real one at `real_at` (`presentDrawable:atTime:`), or the real one a
//! minimum duration after the generated one when no vblank grid is known; a frame feed shows
//! them one output refresh apart.
//!
//! Mode (a) (a game's own frame generation, FSR 3.1 FG / DLSS-G) reuses the same stage: its
//! dispatch brings the game's motion, depth, camera and HUD-less image instead of ours, and the
//! cadence, the timed presents and the feed route stay as they are.

use crate::interp::{GenError, Generated, Interpolator, Made, Opts};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use vmmate_metal::{Device, Texture};
use vmmate_upscale::profile::{Perf, fg};

/// Generations in a row that made nothing before generation turns off for the feed.
const MAX_MISSES: u32 = 3;
/// What making an image is assumed to take before one was measured, and the slack added to the
/// measured time (the generated image must be ready before its vblank).
const LEAD_START_NS: u64 = 4_000_000;
const LEAD_SLACK_NS: u64 = 2_000_000;

/// A generated image and when it and the real image after it are shown.
pub(crate) struct Planned {
    pub(crate) mid: Arc<Texture>,
    pub(crate) made: Made,
    /// Continuous ns of the vblanks the generated and the real image go to (a vblank grid is
    /// known); None: the generated image at once, the real one [`Self::real_after`] later.
    pub(crate) at: Option<(u64, u64)>,
    pub(crate) real_after: Duration,
}

/// One feed's present stage (inert unless performance mode interp is on).
pub(crate) struct Stage {
    on: bool,
    perf: Perf,
    fg: fg::Fg,
    device: Device,
    cadence: fg::Cadence,
    interp: Option<Interpolator>,
    /// Generation is off for this feed (no generator, or it kept failing).
    failed: bool,
    /// A generation never completed: the previous image's slot stays held (the GPU may still
    /// read it), nothing more is generated.
    hung: bool,
    misses: u32,
    /// The previous real image: its slot, texture and post time.
    prev: Option<(usize, Arc<Texture>, Instant)>,
    /// Smoothed time to make an image, ns (the cadence's lead).
    lead_ns: u64,
}

/// The display's vblank grid (VS1, `VMMATE_VSYNC=real|observe`) and its top rate, or a grid of
/// `refresh_ns` anchored now (not on the display's phase: false).
fn grid(refresh_ns: u64, now: u64) -> (fg::Grid, u32, bool) {
    crate::vsync::demand();
    match crate::vsync::snapshot() {
        Some(v) => (
            fg::Grid {
                period_ns: v.period_fp >> vmmate_gpucmd::vsync::PERIOD_FRAC_BITS,
                last_ns: v.last_ns,
            },
            v.max_hz,
            true,
        ),
        None => (
            fg::Grid {
                period_ns: refresh_ns,
                last_ns: now,
            },
            0,
            false,
        ),
    }
}

/// A layer feed's refresh when no vblank grid is published: the screen's rate the controller
/// found (`VMMATE_SCREEN=WxH@hz`), else 60 Hz.
pub(crate) fn fallback_refresh_ns() -> u64 {
    match crate::vsync::screen_hz() {
        0 => 16_666_667,
        hz => 1_000_000_000 / u64::from(hz),
    }
}

impl Stage {
    pub(crate) fn new(device: &Device) -> Stage {
        let perf = Perf::current();
        Stage {
            on: perf.mode.generates(),
            perf,
            fg: fg::Fg::current(),
            device: device.clone(),
            cadence: fg::Cadence::new(),
            interp: None,
            failed: false,
            hung: false,
            misses: 0,
            prev: None,
            lead_ns: LEAD_START_NS,
        }
    }

    /// The previous real image is kept (generation on and not hung).
    pub(crate) fn keeps_prev(&self) -> bool {
        self.on && !self.hung
    }

    /// Whether a new previous image may be held (generation not off).
    pub(crate) fn generating(&self) -> bool {
        self.on && !self.failed
    }

    pub(crate) fn prev_slot(&self) -> Option<usize> {
        self.prev.as_ref().map(|p| p.0)
    }

    pub(crate) fn set_prev(&mut self, prev: Option<(usize, Arc<Texture>, Instant)>) {
        self.prev = prev;
    }

    /// The generated image to show before `cur` (posted at `at`; `depth`: its depth target
    /// and whether it is reversed, B4), if the cadence wants one. `refresh_ns`: the output's
    /// refresh when no vblank grid is published. A failure counts in `skipped`.
    pub(crate) fn before(
        &mut self,
        cur: &Arc<Texture>,
        depth: Option<(&Texture, bool)>,
        at: Instant,
        refresh_ns: u64,
        skipped: &AtomicU64,
    ) -> Option<Planned> {
        if !self.on || self.failed {
            return None;
        }
        let now = vmmate_metal::displaylink::continuous_now_ns();
        let post =
            now.saturating_sub(Instant::now().saturating_duration_since(at).as_nanos() as u64);
        let (g, max_hz, real) = grid(refresh_ns, now);
        let display = fg::Display {
            grid: g,
            panel: self.fg.panel,
            max_hz,
        };
        let s = self.cadence.on_real(
            post,
            now,
            display,
            self.perf.min_fps,
            self.lead_ns + LEAD_SLACK_NS,
        );
        let (_, prev, prev_at) = self.prev.as_ref()?;
        if (prev.width(), prev.height(), prev.format()) != (cur.width(), cur.height(), cur.format())
        {
            self.cadence.reset();
            return None;
        }
        let (s, base) = (s?, *prev_at);
        if self.interp.is_none() {
            eprintln!(
                "vmmate-gpu: perfmode interp: frame generation on ({} {})",
                self.perf.label(),
                self.fg.label()
            );
            match Interpolator::new(&self.device) {
                Ok(i) => self.interp = Some(i),
                Err(e) => {
                    eprintln!("vmmate-gpu: perfmode interp: no generator ({e})");
                    self.failed = true;
                    return None;
                }
            }
        }
        let interp = self.interp.as_mut()?;
        let metalfx = fg::choose(self.perf.interp, interp.fx_ok(), s.phase) == fg::Gen::MetalFx;
        if let Err(e) = interp.prepare(cur, metalfx) {
            eprintln!("vmmate-gpu: perfmode interp: generation off ({e})");
            self.failed = true;
            return None;
        }
        let delta = at.saturating_duration_since(base);
        // bounded by two refreshes: the real image waits for it
        let bound = Duration::from_nanos(g.period_ns.saturating_mul(2))
            .clamp(Duration::from_millis(8), Duration::from_millis(50));
        let opts = Opts {
            metalfx,
            depth: depth.filter(|_| self.fg.depth_auto),
            hud: self.fg.hud_keep,
        };
        let started = Instant::now();
        let e = match interp.generate(prev, cur, s.phase, delta, bound, &opts) {
            Ok(Generated::Image(mid, made)) => {
                self.misses = 0;
                let took = started.elapsed().as_nanos() as u64;
                self.lead_ns = (self.lead_ns * 3 + took) / 4;
                return Some(Planned {
                    mid,
                    made,
                    at: real.then_some((s.gen_at, s.real_at)),
                    real_after: Duration::from_nanos(s.real_at.saturating_sub(s.gen_at)),
                });
            }
            Ok(Generated::SceneCut) => {
                self.misses = 0;
                self.cadence.reset();
                return None;
            }
            Err(e) => e,
        };
        skipped.fetch_add(1, Ordering::Relaxed);
        crate::interp::count_gen_skipped();
        self.misses += 1;
        if matches!(e, GenError::Hung) {
            self.hung = true;
        }
        if self.hung || self.misses >= MAX_MISSES {
            self.failed = true;
            eprintln!(
                "vmmate-gpu: perfmode interp: generation off after {} misses ({e})",
                self.misses
            );
        } else if self.misses == 1 {
            eprintln!("vmmate-gpu: perfmode interp: an image was not generated ({e})");
        }
        None
    }
}

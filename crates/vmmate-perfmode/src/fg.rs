//! Frame generation's policy (performance mode interp): its switches,
//! when an image is generated and when the generated and the real image are shown (B2, B7), which
//! generator makes it (B3), which depth target goes with it (B4) and the app side's latency
//! limiter (B6). Pure: no clock, no GPU, no allocation per frame. The feed thread and the
//! executor (vmmate-gpu) and the app side (vmmate-d3d) call it, so one place owns each rule.
//!
//! Times are nanoseconds of one monotonic clock chosen by the caller (the feed thread uses
//! `mach_continuous_time`, the display link's clock; the app side its QPC clock).

use crate::Interp;

/// `VMMATE_PERFMODE_DEPTH`: `auto` (or `1`) gives MetalFX's interpolator the depth target
/// the executor saw most this frame (B4); unset, `0`, `flat`: a flat far plane.
pub const ENV_DEPTH: &str = "VMMATE_PERFMODE_DEPTH";
/// `VMMATE_PERFMODE_LATENCY`: `jit` (or `1`) holds one frame in flight and starts the app's
/// next frame just in time for its slot (B6); unset or `0`: off.
pub const ENV_LATENCY: &str = "VMMATE_PERFMODE_LATENCY";
/// `VMMATE_PERFMODE_CAP`: `half` (or `1`) caps a rendered rate between half the refresh and
/// the refresh to half the refresh on a fixed-rate panel, so every real image gets a generated
/// one (B7, opt-in, labelled); unset or `0`: off.
pub const ENV_CAP: &str = "VMMATE_PERFMODE_CAP";
/// `VMMATE_PERFMODE_HUD`: `keep` (or `1`) copies pixels that did not change between the two
/// real images from the newer one over the generated image (a static HUD stays sharp, B5);
/// unset or `0`: off.
pub const ENV_HUD: &str = "VMMATE_PERFMODE_HUD";
/// `VMMATE_PERFMODE_PANEL`: `vrr` for a ProMotion or Adaptive-Sync display (2x at any base
/// from the floor up to the top rate); unset, `0`, `fixed`: a fixed-rate panel (integer
/// cadence only). The executor cannot ask AppKit, so the controller says it.
pub const ENV_PANEL: &str = "VMMATE_PERFMODE_PANEL";

/// The display's kind of refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Panel {
    /// A fixed rate: an image stays up whole refreshes (every MacBook Air).
    #[default]
    Fixed,
    /// The display follows the presents (ProMotion, Adaptive-Sync) up to its top rate.
    Variable,
}

/// The frame generation switches (all off by default; read once, [`Fg::current`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Fg {
    pub depth_auto: bool,
    pub jit: bool,
    pub cap: bool,
    pub hud_keep: bool,
    pub panel: Panel,
}

fn word(get: &impl Fn(&str) -> Option<String>, key: &str) -> String {
    get(key).unwrap_or_default().trim().to_ascii_lowercase()
}

impl Fg {
    /// From the environment through `get`. Each switch is on only for its word or `1`; unset,
    /// `0` and any other word are off.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Fg {
        let on = |key: &str, w: &str| {
            let v = word(&get, key);
            v == "1" || v == w
        };
        Fg {
            depth_auto: on(ENV_DEPTH, "auto"),
            jit: on(ENV_LATENCY, "jit"),
            cap: on(ENV_CAP, "half"),
            hud_keep: on(ENV_HUD, "keep"),
            panel: if word(&get, ENV_PANEL) == "vrr" {
                Panel::Variable
            } else {
                Panel::Fixed
            },
        }
    }

    pub fn current() -> Fg {
        static F: std::sync::OnceLock<Fg> = std::sync::OnceLock::new();
        *F.get_or_init(|| Fg::from_lookup(|k| std::env::var(k).ok()))
    }

    /// The switches that change what is shown, for the run's label (empty when none is on).
    pub fn label(&self) -> String {
        let mut s = Vec::new();
        if self.depth_auto {
            s.push("depth=auto");
        }
        if self.jit {
            s.push("latency=jit");
        }
        if self.cap {
            s.push("cap=half");
        }
        if self.hud_keep {
            s.push("hud=keep");
        }
        if self.panel == Panel::Variable {
            s.push("panel=vrr");
        }
        s.join(" ")
    }
}

/// The display's vblank grid: every `period_ns` from `last_ns`, both ways.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub period_ns: u64,
    pub last_ns: u64,
}

impl Grid {
    /// The first vblank at or after `t` (`t` itself for a zero period).
    pub fn at_or_after(&self, t: u64) -> u64 {
        let p = self.period_ns;
        if p == 0 {
            return t;
        }
        if t <= self.last_ns {
            let back = (self.last_ns - t) / p;
            return self.last_ns - back * p;
        }
        let k = (t - self.last_ns).div_ceil(p);
        self.last_ns.saturating_add(k.saturating_mul(p))
    }
}

/// The display a cadence paces for: its vblank grid, kind and top rate (0: unknown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display {
    pub grid: Grid,
    pub panel: Panel,
    pub max_hz: u32,
}

/// When a generated image (at `phase` of the way from the previous real image to the new one)
/// and then the new real image are shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Schedule {
    pub phase: f32,
    pub gen_at: u64,
    pub real_at: u64,
}

/// A real image arriving later than this after the previous one (a pause, a load, a menu)
/// restarts the cadence: the two images are not neighbours in time.
pub const GAP_NS: u64 = 250_000_000;
/// A fixed-rate panel generates only while real images come this many refreshes apart: the
/// integer cadence 2 (30 on 60 Hz, 60 on 120 Hz). Between 1 and 2 nothing is generated (it would
/// judder) unless the app is capped ([`ENV_CAP`]).
pub const FIXED_BAND: (f64, f64) = (1.8, 2.3);
/// A variable-rate display shows the generated image half an interval before the real one, so
/// that half must last at least the display's shortest refresh (with 2 % slack).
const VRR_SLACK: f64 = 0.98;

/// When to generate (B2): one image at the midpoint (MetalFX makes only that) before each real
/// image, on the display's clock. On from the floor rate (Apple's guidance), off again only 10 %
/// below it, so a game capped at the floor keeps it.
#[derive(Clone, Debug, Default)]
pub struct Cadence {
    last: Option<u64>,
    interval: Option<f64>,
    active: bool,
    /// When the last scheduled real image is shown: the next generated image comes after it.
    last_real: Option<u64>,
}

impl Cadence {
    pub fn new() -> Cadence {
        Cadence::default()
    }

    /// Forget the history (a scene cut, a size change).
    pub fn reset(&mut self) {
        *self = Cadence::default();
    }

    /// The smoothed interval between real images, ns (None before the second one).
    pub fn interval_ns(&self) -> Option<u64> {
        self.interval.map(|i| i as u64)
    }

    /// A real image posted at `post_ns`, ready to show at `now` on `display`; `lead_ns`: how
    /// long making the generated image takes. Some when a generated image goes first, and when
    /// each is shown.
    pub fn on_real(
        &mut self,
        post_ns: u64,
        now: u64,
        display: Display,
        min_fps: u32,
        lead_ns: u64,
    ) -> Option<Schedule> {
        let Display {
            grid,
            panel,
            max_hz,
        } = display;
        let last = self.last.replace(post_ns);
        let dt = post_ns.saturating_sub(last?);
        if dt == 0 || grid.period_ns == 0 {
            return None;
        }
        if dt > GAP_NS {
            self.interval = None;
            self.active = false;
            return None;
        }
        let dt = dt as f64;
        let interval = self.interval.map_or(dt, |i| 0.75 * i + 0.25 * dt);
        self.interval = Some(interval);
        let floor = f64::from(min_fps.max(1));
        // half a frame of slack: a game capped at the floor measures a hair under it
        let fps = 1e9 / interval + 0.5;
        self.active = if self.active {
            fps >= floor * 0.9
        } else {
            fps >= floor
        };
        if !self.active {
            return None;
        }
        let period = grid.period_ns as f64;
        let start = now.saturating_add(lead_ns);
        match panel {
            Panel::Fixed => {
                let ratio = interval / period;
                if ratio < FIXED_BAND.0 || ratio > FIXED_BAND.1 {
                    return None;
                }
                let mut gen_at = grid.at_or_after(start);
                if let Some(r) = self.last_real {
                    gen_at = gen_at.max(r.saturating_add(grid.period_ns));
                }
                let real_at = gen_at.saturating_add(grid.period_ns);
                self.last_real = Some(real_at);
                Some(Schedule {
                    phase: 0.5,
                    gen_at,
                    real_at,
                })
            }
            Panel::Variable => {
                let shortest = if max_hz > 0 {
                    (1e9 / f64::from(max_hz)).min(period)
                } else {
                    period
                };
                let half = interval / 2.0;
                if half < shortest * VRR_SLACK {
                    return None;
                }
                let gen_at = self
                    .last_real
                    .map_or(start, |r| start.max(r.saturating_add(shortest as u64)));
                let real_at = gen_at.saturating_add(half as u64);
                self.last_real = Some(real_at);
                Some(Schedule {
                    phase: 0.5,
                    gen_at,
                    real_at,
                })
            }
        }
    }
}

/// The generator of one image (B3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gen {
    /// Block-matching motion and a warped blend (interp.rs; any Apple GPU, any phase).
    Flow,
    /// MetalFX's frame interpolator (macOS 26+, per GPU; the midpoint only).
    MetalFx,
}

/// MetalFX makes only the midpoint: it is chosen when the phase is this close to it.
pub const FX_PHASE: f32 = 0.05;

/// Which generator makes an image at `phase` (B3). `fx_ok`: MetalFX's interpolator exists on
/// this GPU and system (`+supportsDevice:`, FxCaps::frame_interpolation) and has not failed
/// here. `auto` stays the flow until the E1 measurement ranks the generators.
pub fn choose(setting: Interp, fx_ok: bool, phase: f32) -> Gen {
    match setting {
        Interp::MetalFx if fx_ok && (phase - 0.5).abs() <= FX_PHASE => Gen::MetalFx,
        _ => Gen::Flow,
    }
}

/// Depth targets tracked per frame (more are ignored: a frame's main depth is bound early).
const DEPTH_SEEN: usize = 8;

#[derive(Clone, Copy, Debug, Default)]
struct DepthSeen {
    id: u32,
    size: (u32, u32),
    draws: u32,
    clear: Option<f32>,
}

/// The depth target of the presented image (B4, ReShade's heuristic): among the depth targets
/// bound this frame, the one of the back buffer's size with the most draws, whose clear value
/// says the depth convention (0: reversed Z). One per executor; reset at each Present.
#[derive(Clone, Debug, Default)]
pub struct DepthPick {
    seen: [DepthSeen; DEPTH_SEEN],
    len: usize,
    current: Option<usize>,
}

/// The depth target chosen for a Present: the caller's id (a depth view) and whether near is
/// 1 and far 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DepthChoice {
    pub id: u32,
    pub reversed: bool,
}

impl DepthPick {
    pub fn new() -> DepthPick {
        DepthPick::default()
    }

    fn slot(&mut self, id: u32, size: (u32, u32)) -> Option<usize> {
        if id == 0 {
            return None;
        }
        if let Some(i) = self.seen[..self.len].iter().position(|s| s.id == id) {
            self.seen[i].size = size;
            return Some(i);
        }
        if self.len == DEPTH_SEEN {
            return None;
        }
        self.seen[self.len] = DepthSeen {
            id,
            size,
            ..DepthSeen::default()
        };
        self.len += 1;
        Some(self.len - 1)
    }

    /// Depth target `id` (0: none) of `size` is bound for the draws that follow.
    pub fn bind(&mut self, id: u32, size: (u32, u32)) {
        self.current = self.slot(id, size);
    }

    /// Depth target `id` of `size` is cleared to `depth`.
    pub fn clear(&mut self, id: u32, size: (u32, u32), depth: f32) {
        if let Some(i) = self.slot(id, size)
            && depth.is_finite()
        {
            self.seen[i].clear = Some(depth);
        }
    }

    /// A draw into the bound targets.
    pub fn draw(&mut self) {
        if let Some(i) = self.current {
            self.seen[i].draws = self.seen[i].draws.saturating_add(1);
        }
    }

    /// The frame ended with a Present of an image of `size`: its depth target, if one fits;
    /// the next frame starts empty (the binding stays: a game may not rebind it).
    pub fn take(&mut self, size: (u32, u32)) -> Option<DepthChoice> {
        let best = self.seen[..self.len]
            .iter()
            .filter(|s| s.size == size && s.draws > 0)
            .max_by_key(|s| s.draws)
            .and_then(|s| {
                s.clear.map(|c| DepthChoice {
                    id: s.id,
                    reversed: c < 0.5,
                })
            });
        let bound = self.current.map(|i| self.seen[i]);
        self.len = 0;
        self.current = None;
        if let Some(b) = bound {
            self.bind(b.id, b.size);
        }
        best
    }
}

/// The app side's limiter (B6 just-in-time start, B7 cadence cap) for one swap chain: measures
/// how long the app works on a frame (Present return to the next Present, without our sleeps).
#[derive(Clone, Debug, Default)]
pub struct Limiter {
    busy: Option<f64>,
    exit: Option<u64>,
    capped: bool,
    slept: u64,
}

/// The cap engages while the app's frame takes this many refreshes (it would show between 1 and
/// 2 refreshes per frame), and lets go below the lower or above the upper release bound.
const CAP_ON: (f64, f64) = (1.05, 1.9);
const CAP_OFF: (f64, f64) = (0.9, 2.1);

impl Limiter {
    pub fn new() -> Limiter {
        Limiter::default()
    }

    /// A Present entered at `now`: the frame since the last Present returned is one sample
    /// (risen to at once, fallen from slowly: missing a slot costs more than starting early).
    pub fn enter(&mut self, now: u64) {
        // one sample per frame: a retried Present (DO_NOT_WAIT) finds none
        let Some(exit) = self.exit.take() else {
            return;
        };
        let d = now.saturating_sub(exit);
        if d > GAP_NS {
            self.busy = None;
            return;
        }
        let d = d as f64;
        self.busy = Some(match self.busy {
            Some(b) if d < b => 0.9 * b + 0.1 * d,
            Some(b) => 0.5 * b + 0.5 * d,
            None => d,
        });
    }

    /// The app's work per frame, ns (None before two Presents).
    pub fn busy_ns(&self) -> Option<u64> {
        self.busy.map(|b| b as u64)
    }

    /// Nanoseconds slept so far (B6's counter, `fg_sleep_ms`).
    pub fn slept_ns(&self) -> u64 {
        self.slept
    }

    /// Whether the cap holds the app at half the refresh now.
    pub fn capped(&self) -> bool {
        self.capped
    }

    /// The sync interval this Present is paced with (B7): `sync` unless the cap is on, the panel
    /// fixed and the app's frame sits between one and two refreshes, then 2.
    pub fn sync(&mut self, fg: &Fg, sync: u32, period_ns: u64) -> u32 {
        if !fg.cap || fg.panel != Panel::Fixed || period_ns == 0 {
            self.capped = false;
            return sync;
        }
        let Some(b) = self.busy else {
            return if self.capped { sync.max(2) } else { sync };
        };
        let r = b / period_ns as f64;
        self.capped = if self.capped {
            (CAP_OFF.0..=CAP_OFF.1).contains(&r)
        } else {
            (CAP_ON.0..=CAP_ON.1).contains(&r)
        };
        if self.capped { sync.max(2) } else { sync }
    }

    /// B6: the instant the Present should return so that the next frame, due on screen at
    /// `next_due`, starts just in time (its measured work, plus 2 ms and 10 % slack, before it).
    /// None when it should return at once; never more than `max_sleep` after `now`.
    pub fn wake_at(&self, fg: &Fg, now: u64, next_due: u64, max_sleep: u64) -> Option<u64> {
        if !fg.jit {
            return None;
        }
        let b = self.busy?;
        let lead = (b * 1.1) as u64 + 2_000_000;
        let wake = next_due
            .checked_sub(lead)?
            .min(now.saturating_add(max_sleep));
        (wake > now).then_some(wake)
    }

    /// The Present returns at `now` after sleeping `slept` ns of it.
    pub fn exit(&mut self, now: u64, slept: u64) {
        self.slept = self.slept.saturating_add(slept);
        self.exit = Some(now);
    }
}

#[cfg(test)]
#[path = "fg_tests.rs"]
mod tests;

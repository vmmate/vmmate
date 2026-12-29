//! The animation model, free of COM: transition curves, storyboards (transitions per variable,
//! key frames, loops, holds), the time line a scheduled storyboard plays, conflicts between
//! storyboards, and the manager's update that moves variables and reports what changed.
//!
//! Model (from the Windows Animation Manager documentation):
//! - a transition becomes a curve when it starts: its initial value and velocity are the
//!   variable's at that moment (unless the app set them on the transition), and transitions
//!   such as SmoothStop or LinearFromSpeed only know their duration then;
//! - a storyboard's transitions of one variable follow each other (AddTransition) or start at
//!   key frames; a key frame is an offset from another key frame or the end of a transition;
//!   a transition between two key frames is stretched to fit;
//! - a storyboard is bound to a time line when scheduled; while it plays, its local time maps
//!   to the template's (loops between key frames repeat a section) and every variable takes
//!   its value from it; a variable a storyboard does not hold is released after its last
//!   transition;
//! - a new storyboard that animates a variable an earlier storyboard still animates conflicts
//!   with it: the earlier one is cancelled (not yet started), trimmed, concluded or compressed
//!   when the app's priority comparisons say so; otherwise the new one waits until the earlier
//!   one has released the variable, if that is within its longest acceptable delay, else it
//!   fails with insufficient priority.

use std::collections::HashMap;

pub type Hresult = i32;

pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;
pub const UI_E_SHUTDOWN_CALLED: Hresult = 0x802A_0002_u32 as i32;
pub const UI_E_VALUE_NOT_DETERMINED: Hresult = 0x802A_0006_u32 as i32;
pub const UI_E_AMBIGUOUS_MATCH: Hresult = 0x802A_000A_u32 as i32;
pub const UI_E_STORYBOARD_ACTIVE: Hresult = 0x802A_0101_u32 as i32;
pub const UI_E_STORYBOARD_NOT_PLAYING: Hresult = 0x802A_0102_u32 as i32;
pub const UI_E_START_KEYFRAME_AFTER_END: Hresult = 0x802A_0103_u32 as i32;
pub const UI_E_END_KEYFRAME_NOT_DETERMINED: Hresult = 0x802A_0104_u32 as i32;
pub const UI_E_LOOPS_OVERLAP: Hresult = 0x802A_0105_u32 as i32;
pub const UI_E_TRANSITION_ALREADY_USED: Hresult = 0x802A_0106_u32 as i32;
pub const UI_E_TRANSITION_NOT_IN_STORYBOARD: Hresult = 0x802A_0107_u32 as i32;
pub const UI_E_TIMER_CLIENT_ALREADY_CONNECTED: Hresult = 0x802A_010A_u32 as i32;
pub const UI_E_DIFFERENT_OWNER: Hresult = 0x802A_0009_u32 as i32;

/// UI_ANIMATION_SECONDS_EVENTUALLY: any finite delay is acceptable.
pub const SECONDS_EVENTUALLY: f64 = -1.0;
/// UI_ANIMATION_REPEAT_INDEFINITELY.
pub const REPEAT_INDEFINITELY: i32 = -1;

/// UI_ANIMATION_STORYBOARD_STATUS.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum BoardStatus {
    Building = 0,
    Scheduled = 1,
    Cancelled = 2,
    Playing = 3,
    Truncated = 4,
    Finished = 5,
    Ready = 6,
    InsufficientPriority = 7,
}

/// UI_ANIMATION_SCHEDULING_RESULT.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum SchedResult {
    UnexpectedFailure = 0,
    InsufficientPriority = 1,
    AlreadyScheduled = 2,
    Succeeded = 3,
    Deferred = 4,
}

/// UI_ANIMATION_ROUNDING_MODE.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Rounding {
    #[default]
    Nearest,
    Floor,
    Ceiling,
}

impl Rounding {
    pub fn from_raw(v: i32) -> Option<Rounding> {
        match v {
            0 => Some(Rounding::Nearest),
            1 => Some(Rounding::Floor),
            2 => Some(Rounding::Ceiling),
            _ => None,
        }
    }
}

/// UI_ANIMATION_MODE.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Disabled,
    SystemDefault,
    Enabled,
}

impl Mode {
    pub fn from_raw(v: i32) -> Option<Mode> {
        match v {
            0 => Some(Mode::Disabled),
            1 => Some(Mode::SystemDefault),
            2 => Some(Mode::Enabled),
            _ => None,
        }
    }
}

/// UI_ANIMATION_PRIORITY_EFFECT: what happens to the new storyboard if the comparison says no.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Effect {
    Failure = 0,
    Delay = 1,
}

/// The integer value of `v`.
pub fn round(v: f64, mode: Rounding) -> i32 {
    let r = match mode {
        Rounding::Nearest => v.round(),
        Rounding::Floor => v.floor(),
        Rounding::Ceiling => v.ceil(),
    };
    if r.is_nan() {
        0
    } else {
        r.clamp(i32::MIN as f64, i32::MAX as f64) as i32
    }
}

// ---------------------------------------------------------------------------------------
// Curves

/// A transition bound to its initial value and velocity: a function of the time since it
/// started, over `duration` seconds.
pub trait Curve: Send {
    fn duration(&self) -> f64;
    fn value(&self, t: f64) -> f64;
    fn velocity(&self, t: f64) -> f64;
    fn final_value(&self) -> f64 {
        self.value(self.duration())
    }
}

/// What a transition object holds before it starts.
pub trait Def: Send {
    /// The duration when it does not depend on the initial value and velocity.
    fn known_duration(&self) -> Option<f64>;
    /// The curve from `v0` at velocity `vel0`; `duration`: the transition sits between two key
    /// frames and should last that long (a curve of another duration is stretched).
    fn bind(&self, v0: f64, vel0: f64, duration: Option<f64>) -> Box<dyn Curve>;
}

/// The library transitions (IUIAnimationTransitionLibrary).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Spec {
    Instantaneous {
        to: f64,
    },
    Constant {
        d: f64,
    },
    Discrete {
        delay: f64,
        to: f64,
        hold: f64,
    },
    Linear {
        d: f64,
        to: f64,
    },
    LinearFromSpeed {
        speed: f64,
        to: f64,
    },
    SinusoidalFromVelocity {
        d: f64,
        period: f64,
    },
    SinusoidalFromRange {
        d: f64,
        min: f64,
        max: f64,
        period: f64,
        decreasing: bool,
    },
    AccelerateDecelerate {
        d: f64,
        to: f64,
        accel: f64,
        decel: f64,
    },
    Reversal {
        d: f64,
    },
    Cubic {
        d: f64,
        to: f64,
        vel: f64,
    },
    SmoothStop {
        max_d: f64,
        to: f64,
    },
    Parabolic {
        to: f64,
        vel: f64,
        accel: f64,
    },
}

fn dur_ok(d: f64) -> bool {
    d.is_finite() && d >= 0.0
}

impl Spec {
    /// Whether the parameters are valid (the library answers E_INVALIDARG otherwise).
    pub fn valid(&self) -> bool {
        let fin = |v: f64| v.is_finite();
        match *self {
            Spec::Instantaneous { to } => fin(to),
            Spec::Constant { d } => dur_ok(d),
            Spec::Discrete { delay, to, hold } => dur_ok(delay) && dur_ok(hold) && fin(to),
            Spec::Linear { d, to } => dur_ok(d) && fin(to),
            Spec::LinearFromSpeed { speed, to } => fin(speed) && speed > 0.0 && fin(to),
            Spec::SinusoidalFromVelocity { d, period } => dur_ok(d) && fin(period) && period > 0.0,
            Spec::SinusoidalFromRange {
                d,
                min,
                max,
                period,
                ..
            } => dur_ok(d) && fin(min) && fin(max) && min <= max && fin(period) && period > 0.0,
            Spec::AccelerateDecelerate {
                d,
                to,
                accel,
                decel,
            } => {
                dur_ok(d)
                    && fin(to)
                    && (0.0..=1.0).contains(&accel)
                    && (0.0..=1.0).contains(&decel)
                    && accel + decel <= 1.0
            }
            Spec::Reversal { d } => dur_ok(d),
            Spec::Cubic { d, to, vel } => dur_ok(d) && fin(to) && fin(vel),
            Spec::SmoothStop { max_d, to } => dur_ok(max_d) && fin(to),
            Spec::Parabolic { to, vel, accel } => fin(to) && fin(vel) && fin(accel),
        }
    }

    /// The same transition lasting `d` seconds, for those with a duration parameter.
    fn with_duration(&self, d: f64) -> Option<Spec> {
        Some(match *self {
            Spec::Constant { .. } => Spec::Constant { d },
            Spec::Discrete { delay, to, hold } => {
                let total = delay + hold;
                let k = if total > 0.0 { d / total } else { 0.0 };
                Spec::Discrete {
                    delay: if total > 0.0 { delay * k } else { 0.0 },
                    to,
                    hold: if total > 0.0 { hold * k } else { d },
                }
            }
            Spec::Linear { to, .. } => Spec::Linear { d, to },
            Spec::SinusoidalFromVelocity { period, .. } => {
                Spec::SinusoidalFromVelocity { d, period }
            }
            Spec::SinusoidalFromRange {
                min,
                max,
                period,
                decreasing,
                ..
            } => Spec::SinusoidalFromRange {
                d,
                min,
                max,
                period,
                decreasing,
            },
            Spec::AccelerateDecelerate {
                to, accel, decel, ..
            } => Spec::AccelerateDecelerate {
                d,
                to,
                accel,
                decel,
            },
            Spec::Reversal { .. } => Spec::Reversal { d },
            Spec::Cubic { to, vel, .. } => Spec::Cubic { d, to, vel },
            Spec::Instantaneous { .. }
            | Spec::LinearFromSpeed { .. }
            | Spec::SmoothStop { .. }
            | Spec::Parabolic { .. } => return None,
        })
    }

    /// The curve from `v0` at velocity `vel0`.
    pub fn curve(&self, v0: f64, vel0: f64) -> Bound {
        let konst = |v: f64, d: f64| Bound::poly(d, vec![Piece::new(0.0, [v, 0.0, 0.0, 0.0])]);
        let linear = |d: f64, to: f64| {
            if d > 0.0 {
                Bound::poly(d, vec![Piece::new(0.0, [v0, (to - v0) / d, 0.0, 0.0])])
            } else {
                konst(to, 0.0)
            }
        };
        let hermite = |d: f64, to: f64, vel1: f64| {
            if d <= 0.0 {
                return konst(to, 0.0);
            }
            let dv = to - v0;
            let c2 = (3.0 * dv - (2.0 * vel0 + vel1) * d) / (d * d);
            let c3 = (-2.0 * dv + (vel0 + vel1) * d) / (d * d * d);
            // lands exactly on `to` (the polynomial at d may be off by an ulp or two)
            let mut b = Bound::poly(d, vec![Piece::new(0.0, [v0, vel0, c2, c3])]);
            if let Bound::Poly { end, .. } = &mut b {
                *end = Some(to);
            }
            b
        };
        match *self {
            Spec::Instantaneous { to } => konst(to, 0.0),
            Spec::Constant { d } => konst(v0, d),
            Spec::Discrete { delay, to, hold } => Bound::poly(
                delay + hold,
                vec![
                    Piece::new(0.0, [v0, 0.0, 0.0, 0.0]),
                    Piece::new(delay, [to, 0.0, 0.0, 0.0]),
                ],
            ),
            Spec::Linear { d, to } => linear(d, to),
            Spec::LinearFromSpeed { speed, to } => linear((to - v0).abs() / speed, to),
            Spec::SinusoidalFromVelocity { d, period } => {
                let w = std::f64::consts::TAU / period;
                Bound::Sine {
                    d,
                    mid: v0,
                    amp: vel0 / w,
                    w,
                    phase: 0.0,
                }
            }
            Spec::SinusoidalFromRange {
                d,
                min,
                max,
                period,
                decreasing,
            } => {
                let mid = (min + max) / 2.0;
                let amp = (max - min) / 2.0;
                let s = if amp > 0.0 {
                    ((v0 - mid) / amp).clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                let mut phase = s.asin();
                if decreasing {
                    phase = std::f64::consts::PI - phase;
                }
                Bound::Sine {
                    d,
                    mid,
                    amp,
                    w: std::f64::consts::TAU / period,
                    phase,
                }
            }
            Spec::AccelerateDecelerate {
                d,
                to,
                accel,
                decel,
            } => {
                if d <= 0.0 {
                    return konst(to, 0.0);
                }
                let ta = accel * d;
                let tc = decel * d;
                let tm = d - ta - tc;
                let vmax = (to - v0) / (d - ta / 2.0 - tc / 2.0);
                let x1 = v0 + vmax * ta / 2.0;
                let x2 = x1 + vmax * tm;
                let mut p = vec![];
                if ta > 0.0 {
                    p.push(Piece::new(0.0, [v0, 0.0, vmax / (2.0 * ta), 0.0]));
                }
                p.push(Piece::new(ta, [x1, vmax, 0.0, 0.0]));
                if tc > 0.0 {
                    p.push(Piece::new(ta + tm, [x2, vmax, -vmax / (2.0 * tc), 0.0]));
                }
                let mut b = Bound::poly(d, p);
                if let Bound::Poly { end, .. } = &mut b {
                    *end = Some(to);
                }
                b
            }
            Spec::Reversal { d } => {
                if d <= 0.0 {
                    konst(v0, 0.0)
                } else {
                    Bound::poly(d, vec![Piece::new(0.0, [v0, vel0, -vel0 / d, 0.0])])
                }
            }
            Spec::Cubic { d, to, vel } => hermite(d, to, vel),
            Spec::SmoothStop { max_d, to } => {
                let dv = to - v0;
                if max_d <= 0.0 || (dv == 0.0 && vel0 == 0.0) {
                    return konst(to, 0.0);
                }
                if vel0 != 0.0 && dv / vel0 > 0.0 {
                    // decelerate at a constant rate from vel0 to rest, reaching `to`
                    let t = 2.0 * dv / vel0;
                    if t <= max_d {
                        let mut b = Bound::poly(
                            t,
                            vec![Piece::new(0.0, [v0, vel0, -vel0 / (2.0 * t), 0.0])],
                        );
                        if let Bound::Poly { end, .. } = &mut b {
                            *end = Some(to);
                        }
                        return b;
                    }
                }
                // No single parabolic arc stops at `to` within max_d (too slow, at rest or moving
                // away): the documented fallback is a cubic over the maximum duration, starting at
                // the current velocity and ending at rest (a quadratic ease-out from rest would
                // jump the velocity from 0 to 2*dv/max_d).
                hermite(max_d, to, 0.0)
            }
            Spec::Parabolic { to, vel, accel } => {
                // a parabola with acceleration `accel` that ends at `to` with velocity `vel`
                let dv = to - v0;
                let t = if accel == 0.0 {
                    if vel != 0.0 && dv / vel > 0.0 {
                        Some(dv / vel)
                    } else {
                        None
                    }
                } else {
                    let disc = vel * vel - 2.0 * accel * dv;
                    if disc < 0.0 {
                        None
                    } else {
                        let r = disc.sqrt();
                        [(vel - r) / accel, (vel + r) / accel]
                            .into_iter()
                            .filter(|t| *t > 0.0 && t.is_finite())
                            .min_by(f64::total_cmp)
                    }
                };
                match t {
                    Some(t) => {
                        let vs = vel - accel * t;
                        let mut b =
                            Bound::poly(t, vec![Piece::new(0.0, [v0, vs, accel / 2.0, 0.0])]);
                        if let Bound::Poly { end, .. } = &mut b {
                            *end = Some(to);
                        }
                        b
                    }
                    None => konst(to, 0.0),
                }
            }
        }
    }
}

impl Def for Spec {
    fn known_duration(&self) -> Option<f64> {
        match *self {
            Spec::Instantaneous { .. } => Some(0.0),
            Spec::Constant { d }
            | Spec::Linear { d, .. }
            | Spec::SinusoidalFromVelocity { d, .. }
            | Spec::SinusoidalFromRange { d, .. }
            | Spec::AccelerateDecelerate { d, .. }
            | Spec::Reversal { d }
            | Spec::Cubic { d, .. } => Some(d),
            Spec::Discrete { delay, hold, .. } => Some(delay + hold),
            Spec::LinearFromSpeed { .. } | Spec::SmoothStop { .. } | Spec::Parabolic { .. } => None,
        }
    }

    fn bind(&self, v0: f64, vel0: f64, duration: Option<f64>) -> Box<dyn Curve> {
        let spec = duration
            .and_then(|d| self.with_duration(d))
            .unwrap_or(*self);
        Box::new(spec.curve(v0, vel0))
    }
}

/// A polynomial piece: `c0 + c1 s + c2 s² + c3 s³`, `s` the time since `t0`.
#[derive(Clone, Copy, Debug)]
pub struct Piece {
    t0: f64,
    c: [f64; 4],
}

impl Piece {
    fn new(t0: f64, c: [f64; 4]) -> Piece {
        Piece { t0, c }
    }
}

/// A library transition's curve.
#[derive(Clone, Debug)]
pub enum Bound {
    /// Pieces in time order; `end` is the exact final value (rounding-free).
    Poly {
        d: f64,
        pieces: Vec<Piece>,
        end: Option<f64>,
    },
    Sine {
        d: f64,
        mid: f64,
        amp: f64,
        w: f64,
        phase: f64,
    },
}

impl Bound {
    fn poly(d: f64, pieces: Vec<Piece>) -> Bound {
        Bound::Poly {
            d,
            pieces,
            end: None,
        }
    }

    fn piece(pieces: &[Piece], t: f64) -> Option<&Piece> {
        pieces.iter().rev().find(|p| p.t0 <= t).or(pieces.first())
    }
}

impl Curve for Bound {
    fn duration(&self) -> f64 {
        match *self {
            Bound::Poly { d, .. } | Bound::Sine { d, .. } => d,
        }
    }

    fn value(&self, t: f64) -> f64 {
        match self {
            Bound::Poly { d, pieces, end } => {
                if let Some(e) = end
                    && t >= *d
                {
                    return *e;
                }
                let t = t.min(*d);
                Bound::piece(pieces, t).map_or(0.0, |p| {
                    let s = t - p.t0;
                    p.c[0] + s * (p.c[1] + s * (p.c[2] + s * p.c[3]))
                })
            }
            Bound::Sine {
                d,
                mid,
                amp,
                w,
                phase,
            } => mid + amp * (w * t.min(*d) + phase).sin(),
        }
    }

    fn velocity(&self, t: f64) -> f64 {
        match self {
            Bound::Poly { d, pieces, .. } => {
                let t = t.min(*d);
                Bound::piece(pieces, t).map_or(0.0, |p| {
                    let s = t - p.t0;
                    p.c[1] + s * (2.0 * p.c[2] + s * 3.0 * p.c[3])
                })
            }
            Bound::Sine {
                d, amp, w, phase, ..
            } => amp * w * (w * t.min(*d) + phase).cos(),
        }
    }
}

/// A curve stretched to `d` seconds (between key frames).
struct Scaled {
    c: Box<dyn Curve>,
    d: f64,
}

impl Curve for Scaled {
    fn duration(&self) -> f64 {
        self.d
    }
    fn value(&self, t: f64) -> f64 {
        let inner = self.c.duration();
        if inner <= 0.0 || self.d <= 0.0 {
            return self.c.final_value();
        }
        self.c.value(t * inner / self.d)
    }
    fn velocity(&self, t: f64) -> f64 {
        let inner = self.c.duration();
        if inner <= 0.0 || self.d <= 0.0 {
            return 0.0;
        }
        self.c.velocity(t * inner / self.d) * inner / self.d
    }
    fn final_value(&self) -> f64 {
        self.c.final_value()
    }
}

// ---------------------------------------------------------------------------------------
// Storyboards

/// A key frame: 0 is the storyboard's start, `i` (1-based) the i-th one added.
pub type Key = usize;
pub const KEY_START: Key = 0;

#[derive(Clone, Copy, Debug)]
enum KeyDef {
    Offset(Key, f64),
    /// The end of the transition (entry index).
    After(usize),
}

#[derive(Clone, Copy, Debug)]
enum StartAt {
    /// After the variable's previous transition in this storyboard (or at the start).
    Seq,
    Key(Key),
}

/// A transition being added to a storyboard.
pub struct NewTransition {
    pub var: u32,
    /// The transition object's identity (its address).
    pub tkey: usize,
    pub def: Box<dyn Def>,
    /// SetInitialValue / SetInitialVelocity on the transition.
    pub init_value: Option<f64>,
    pub init_velocity: Option<f64>,
}

struct Entry {
    var: u32,
    /// The transition object's identity (its address).
    tkey: usize,
    def: Box<dyn Def>,
    init_value: Option<f64>,
    init_velocity: Option<f64>,
    start: StartAt,
    end: Option<Key>,
}

/// A transition placed on the template time line.
struct Seg {
    start: f64,
    curve: Box<dyn Curve>,
}

impl Seg {
    fn end(&self) -> f64 {
        self.start + self.curve.duration()
    }
}

/// One variable's part of a scheduled storyboard.
struct Track {
    var: u32,
    v0: f64,
    segs: Vec<Seg>,
    /// Template time the variable is released (its last transition's end, or the storyboard's
    /// end when held).
    end_t: f64,
    /// Local time a later storyboard trimmed it at.
    cut: Option<f64>,
}

impl Track {
    /// (value, velocity) at template time `t`.
    fn eval_t(&self, t: f64) -> (f64, f64) {
        match self.segs.iter().rev().find(|s| s.start <= t) {
            None => (self.v0, 0.0),
            Some(s) => {
                let e = s.end();
                if t > e {
                    (s.curve.final_value(), 0.0)
                } else if t == e {
                    (s.curve.final_value(), s.curve.velocity(s.curve.duration()))
                } else {
                    (s.curve.value(t - s.start), s.curve.velocity(t - s.start))
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LoopT {
    a: f64,
    b: f64,
    /// Total plays of the section; None: indefinitely.
    plays: Option<u32>,
}

/// How a storyboard's local time runs against the manager's: `local = anchor_local +
/// (t - anchor_abs) * speed`; `jump`: it ended at `anchor_abs` (finished with no time left).
#[derive(Clone, Copy, Debug, PartialEq)]
struct TimeMap {
    anchor_abs: f64,
    anchor_local: f64,
    speed: f64,
    jump: bool,
}

impl TimeMap {
    fn local(&self, t: f64) -> f64 {
        if self.jump && t >= self.anchor_abs {
            f64::INFINITY
        } else {
            self.anchor_local + (t - self.anchor_abs) * self.speed
        }
    }

    fn abs(&self, l: f64) -> f64 {
        if self.jump {
            self.anchor_abs
        } else if l == f64::INFINITY {
            f64::INFINITY
        } else {
            self.anchor_abs + (l - self.anchor_local) / self.speed
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Timing {
    loops: Vec<LoopT>,
    map: TimeMap,
}

impl Timing {
    /// Template time of local time `l`.
    fn to_template(&self, l: f64) -> f64 {
        let mut offset = 0.0;
        for lp in &self.loops {
            let len = lp.b - lp.a;
            let a = lp.a + offset;
            if l < a {
                return l - offset;
            }
            match lp.plays {
                None => return lp.a + (l - a) % len,
                Some(n) => {
                    if l < a + n as f64 * len {
                        return lp.a + (l - a) % len;
                    }
                    offset += (n - 1) as f64 * len;
                }
            }
        }
        l - offset
    }

    /// Local time of the last time the template reaches `t` (infinite inside an endless loop).
    fn unroll_last(&self, t: f64) -> f64 {
        let mut offset = 0.0;
        for lp in &self.loops {
            let len = lp.b - lp.a;
            if t < lp.a {
                return t + offset;
            }
            let extra = match lp.plays {
                None => return f64::INFINITY,
                Some(n) => (n - 1) as f64 * len,
            };
            if t <= lp.b {
                return t + offset + extra;
            }
            offset += extra;
        }
        t + offset
    }

    /// Ends the loop running at local time `l` after its current pass, and the endless ones
    /// after it after one pass.
    fn conclude(&mut self, l: f64) {
        let mut offset = 0.0;
        for lp in &mut self.loops {
            let len = lp.b - lp.a;
            let a = lp.a + offset;
            if l < a {
                if lp.plays.is_none() {
                    lp.plays = Some(1);
                }
            } else {
                // l is infinite once a Finish left no time (TimeMap::jump): the cast saturates
                let pass = (((l - a) / len).floor().max(0.0) as u64).saturating_add(1);
                let pass = pass.min(u32::MAX as u64) as u32;
                match lp.plays {
                    None => lp.plays = Some(pass),
                    Some(n) if pass < n => lp.plays = Some(pass),
                    Some(_) => {}
                }
            }
            offset += (lp.plays.unwrap_or(1) - 1) as f64 * len;
        }
    }
}

/// A scheduled storyboard's time line.
struct Played {
    tracks: Vec<Track>,
    end_t: f64,
    timing: Timing,
}

impl Played {
    fn track_end_l(&self, tr: &Track, timing: &Timing) -> f64 {
        let e = timing.unroll_last(tr.end_t);
        tr.cut.map_or(e, |c| c.min(e))
    }

    fn end_l(&self, timing: &Timing) -> f64 {
        let all = timing.unroll_last(self.end_t);
        if self.tracks.iter().any(|t| t.cut.is_some()) {
            // a trimmed storyboard ends when its last variable is released
            self.tracks
                .iter()
                .map(|t| self.track_end_l(t, timing))
                .fold(0.0, f64::max)
        } else {
            all
        }
    }

    /// (value, velocity, still animating) of `tr` at local time `l`.
    fn eval(&self, tr: &Track, l: f64) -> (f64, f64, bool) {
        let end = self.track_end_l(tr, &self.timing);
        if l >= end {
            let t = if tr.cut.is_some_and(|c| c <= end) {
                self.timing.to_template(end)
            } else {
                tr.end_t
            };
            let (v, _) = tr.eval_t(t);
            return (v, 0.0, false);
        }
        let (v, vel) = tr.eval_t(self.timing.to_template(l.max(0.0)));
        (v, vel, true)
    }

    fn track(&self, var: u32) -> Option<&Track> {
        self.tracks.iter().find(|t| t.var == var)
    }

    /// (value, velocity) of `var` at manager time `t`.
    fn at(&self, var: u32, t: f64) -> Option<(f64, f64)> {
        let tr = self.track(var)?;
        let (v, vel, _) = self.eval(tr, self.timing.map.local(t));
        Some((v, vel))
    }

    /// Manager time `var` is released at (infinite inside an endless loop).
    fn var_end_abs(&self, var: u32, timing: &Timing) -> Option<f64> {
        let tr = self.track(var)?;
        Some(timing.map.abs(self.track_end_l(tr, timing)))
    }

    /// The value `var` ends with (None: never ends).
    fn final_of(&self, var: u32) -> Option<Option<f64>> {
        let tr = self.track(var)?;
        let end = self.track_end_l(tr, &self.timing);
        if end.is_infinite() {
            return Some(None);
        }
        Some(Some(self.eval(tr, end).0))
    }

    /// Conclude, then speed up so that what is left takes at most `deadline` seconds from `now`.
    fn finish_by(&mut self, now: f64, deadline: f64) {
        let l = self.timing.map.local(now).max(0.0);
        self.timing.conclude(l);
        let end = self.end_l(&self.timing);
        let left = end - l;
        if left <= 0.0 || self.timing.map.jump {
            return;
        }
        if deadline <= 0.0 {
            self.timing.map = TimeMap {
                anchor_abs: now,
                anchor_local: l,
                speed: 1.0,
                jump: true,
            };
        } else {
            let speed = left / deadline;
            if speed > self.timing.map.speed || self.timing.map.local(now) < 0.0 {
                self.timing.map = TimeMap {
                    anchor_abs: now,
                    anchor_local: l,
                    speed: speed.max(self.timing.map.speed),
                    jump: false,
                };
            }
        }
    }
}

struct LoopDef {
    a: Key,
    b: Key,
    count: i32,
}

/// A storyboard.
pub struct Board {
    pub status: BoardStatus,
    entries: Vec<Entry>,
    keys: Vec<KeyDef>,
    loops: Vec<LoopDef>,
    holds: Vec<u32>,
    delay: Option<f64>,
    play: Option<Played>,
    abs_start: f64,
}

impl Board {
    fn active(&self) -> bool {
        matches!(self.status, BoardStatus::Scheduled | BoardStatus::Playing)
    }

    fn vars(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.entries.iter().map(|e| e.var).collect();
        v.extend(self.holds.iter().copied());
        v.sort_unstable();
        v.dedup();
        v
    }

    fn key_ok(&self, k: Key) -> bool {
        k <= self.keys.len()
    }
}

/// A variable.
#[derive(Clone, Debug)]
pub struct Var {
    pub value: f64,
    pub prev: f64,
    pub lower: f64,
    pub upper: f64,
    pub rounding: Rounding,
    /// The storyboard animating it at the last update.
    pub board: Option<u32>,
}

impl Var {
    pub fn clamp(&self, v: f64) -> f64 {
        if v < self.lower {
            self.lower
        } else if v > self.upper {
            self.upper
        } else {
            v
        }
    }
    pub fn get(&self) -> f64 {
        self.clamp(self.value)
    }
    pub fn get_prev(&self) -> f64 {
        self.clamp(self.prev)
    }
}

/// What an operation changed, for the app's handlers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Status {
        board: u32,
        new: BoardStatus,
        old: BoardStatus,
    },
    Updated(u32),
    Value {
        var: u32,
        board: Option<u32>,
        new: f64,
        old: f64,
    },
    Int {
        var: u32,
        board: Option<u32>,
        new: i32,
        old: i32,
    },
    /// The manager went busy (true) or idle.
    Manager {
        busy: bool,
    },
}

/// What the app's priority comparisons decided about one conflicting storyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    None,
    Cancel,
    Trim,
    Conclude,
    Compress,
}

/// A storyboard the new one conflicts with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conflict {
    pub board: u32,
    /// It has started playing (it can no longer be cancelled).
    pub started: bool,
    /// What happens to the new one if no comparison gives it priority.
    pub effect: Effect,
}

/// The manager's state.
pub struct Engine {
    vars: HashMap<u32, Var>,
    boards: HashMap<u32, Board>,
    next: u32,
    /// Scheduled and playing storyboards, by start time.
    active: Vec<u32>,
    last: f64,
    pause: Option<Pause>,
    shift_pending: Option<f64>,
    mode: Mode,
    default_delay: f64,
    busy: bool,
    pub shutdown: bool,
}

#[derive(Clone, Copy, Debug)]
struct Pause {
    at: f64,
    seen: Option<f64>,
}

impl Default for Engine {
    fn default() -> Self {
        Engine {
            vars: HashMap::new(),
            boards: HashMap::new(),
            next: 1,
            active: vec![],
            last: 0.0,
            pause: None,
            shift_pending: None,
            mode: Mode::SystemDefault,
            default_delay: 0.0,
            busy: false,
            shutdown: false,
        }
    }
}

impl Engine {
    fn id(&mut self) -> u32 {
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        id
    }

    pub fn new_var(&mut self, initial: f64) -> u32 {
        let id = self.id();
        self.vars.insert(
            id,
            Var {
                value: initial,
                prev: initial,
                lower: f64::NEG_INFINITY,
                upper: f64::INFINITY,
                rounding: Rounding::Nearest,
                board: None,
            },
        );
        id
    }

    pub fn remove_var(&mut self, id: u32) {
        self.vars.remove(&id);
    }

    pub fn var(&self, id: u32) -> Option<&Var> {
        self.vars.get(&id)
    }

    pub fn var_mut(&mut self, id: u32) -> Option<&mut Var> {
        self.vars.get_mut(&id)
    }

    pub fn new_board(&mut self) -> u32 {
        let id = self.id();
        self.boards.insert(
            id,
            Board {
                status: BoardStatus::Building,
                entries: vec![],
                keys: vec![],
                loops: vec![],
                holds: vec![],
                delay: None,
                play: None,
                abs_start: 0.0,
            },
        );
        id
    }

    pub fn remove_board(&mut self, id: u32) {
        self.active.retain(|b| *b != id);
        self.boards.remove(&id);
    }

    pub fn board(&self, id: u32) -> Option<&Board> {
        self.boards.get(&id)
    }

    pub fn busy(&self) -> bool {
        self.busy
    }

    pub fn last_time(&self) -> f64 {
        self.last
    }

    pub fn active_boards(&self) -> &[u32] {
        &self.active
    }

    pub fn set_mode(&mut self, m: Mode) {
        self.mode = m;
    }

    pub fn set_default_delay(&mut self, d: f64) {
        self.default_delay = d;
    }

    fn building(&mut self, b: u32) -> Result<&mut Board, Hresult> {
        let board = self.boards.get_mut(&b).ok_or(E_INVALIDARG)?;
        if board.active() {
            return Err(UI_E_STORYBOARD_ACTIVE);
        }
        Ok(board)
    }

    fn add_entry(
        &mut self,
        b: u32,
        t: NewTransition,
        start: StartAt,
        end: Option<Key>,
    ) -> Result<(), Hresult> {
        if !self.vars.contains_key(&t.var) {
            return Err(E_INVALIDARG);
        }
        let board = self.building(b)?;
        if board.entries.iter().any(|e| e.tkey == t.tkey) {
            return Err(UI_E_TRANSITION_ALREADY_USED);
        }
        if let StartAt::Key(k) = start
            && !board.key_ok(k)
        {
            return Err(E_INVALIDARG);
        }
        if end.is_some_and(|k| !board.key_ok(k) || k == KEY_START) {
            return Err(E_INVALIDARG);
        }
        board.entries.push(Entry {
            var: t.var,
            tkey: t.tkey,
            def: t.def,
            init_value: t.init_value,
            init_velocity: t.init_velocity,
            start,
            end,
        });
        Ok(())
    }

    /// AddTransition: after the variable's previous transition in the storyboard.
    pub fn add_transition(&mut self, b: u32, t: NewTransition) -> Result<(), Hresult> {
        self.add_entry(b, t, StartAt::Seq, None)
    }

    /// AddTransitionAtKeyframe / AddTransitionBetweenKeyframes.
    pub fn add_transition_at(
        &mut self,
        b: u32,
        t: NewTransition,
        start: Key,
        end: Option<Key>,
    ) -> Result<(), Hresult> {
        if end.is_some_and(|e| e == start) {
            return Err(UI_E_START_KEYFRAME_AFTER_END);
        }
        self.add_entry(b, t, StartAt::Key(start), end)
    }

    pub fn add_key_offset(&mut self, b: u32, base: Key, offset: f64) -> Result<Key, Hresult> {
        if !offset.is_finite() || offset < 0.0 {
            return Err(E_INVALIDARG);
        }
        let board = self.building(b)?;
        if !board.key_ok(base) {
            return Err(E_INVALIDARG);
        }
        board.keys.push(KeyDef::Offset(base, offset));
        Ok(board.keys.len())
    }

    pub fn add_key_after(&mut self, b: u32, tkey: usize) -> Result<Key, Hresult> {
        let board = self.building(b)?;
        let i = board
            .entries
            .iter()
            .position(|e| e.tkey == tkey)
            .ok_or(UI_E_TRANSITION_NOT_IN_STORYBOARD)?;
        board.keys.push(KeyDef::After(i));
        Ok(board.keys.len())
    }

    pub fn repeat(&mut self, b: u32, a: Key, z: Key, count: i32) -> Result<(), Hresult> {
        if count < REPEAT_INDEFINITELY {
            return Err(E_INVALIDARG);
        }
        let board = self.building(b)?;
        if !board.key_ok(a) || !board.key_ok(z) {
            return Err(E_INVALIDARG);
        }
        if a == z {
            return Err(UI_E_START_KEYFRAME_AFTER_END);
        }
        if count != 0 {
            board.loops.push(LoopDef { a, b: z, count });
        }
        Ok(())
    }

    pub fn hold(&mut self, b: u32, var: u32) -> Result<(), Hresult> {
        if !self.vars.contains_key(&var) {
            return Err(E_INVALIDARG);
        }
        let board = self.building(b)?;
        if !board.holds.contains(&var) {
            board.holds.push(var);
        }
        Ok(())
    }

    pub fn set_delay(&mut self, b: u32, d: f64) -> Result<(), Hresult> {
        if !(d.is_finite() && (d >= 0.0 || d == SECONDS_EVENTUALLY)) {
            return Err(E_INVALIDARG);
        }
        self.boards.get_mut(&b).ok_or(E_INVALIDARG)?.delay = Some(d);
        Ok(())
    }

    /// Whether `tkey` is a transition of storyboard `b` (for the transition's GetDuration).
    pub fn has_transition(&self, b: u32, tkey: usize) -> bool {
        self.boards
            .get(&b)
            .is_some_and(|bd| bd.entries.iter().any(|e| e.tkey == tkey))
    }

    /// (value, velocity) the variable will have at manager time `t` from the storyboards
    /// already scheduled (`except` left out).
    fn predict(&self, var: u32, t: f64, except: u32) -> (f64, f64) {
        let mut best: Option<(f64, (f64, f64))> = None;
        for id in &self.active {
            if *id == except {
                continue;
            }
            let Some(bd) = self.boards.get(id) else {
                continue;
            };
            let Some(p) = &bd.play else { continue };
            if bd.abs_start > t {
                continue;
            }
            if let Some(vv) = p.at(var, t)
                && best.is_none_or(|(s, _)| bd.abs_start >= s)
            {
                best = Some((bd.abs_start, vv));
            }
        }
        best.map_or_else(
            || (self.vars.get(&var).map_or(0.0, |v| v.value), 0.0),
            |(_, vv)| vv,
        )
    }

    /// The template time line of storyboard `b` started at manager time `start`.
    fn bind(&self, b: u32, start: f64) -> Result<Played, Hresult> {
        let board = self.boards.get(&b).ok_or(E_INVALIDARG)?;
        let n = board.entries.len();
        let mut key_t: Vec<Option<f64>> = vec![None; board.keys.len() + 1];
        key_t[0] = Some(0.0);
        let mut segs: Vec<Option<Seg>> = (0..n).map(|_| None).collect();
        let mut bound_order: Vec<usize> = vec![];
        loop {
            // key frames that can be placed now
            let mut changed = true;
            while changed {
                changed = false;
                for (i, k) in board.keys.iter().enumerate() {
                    if key_t[i + 1].is_some() {
                        continue;
                    }
                    let t = match *k {
                        KeyDef::Offset(base, off) => key_t[base].map(|t| t + off),
                        KeyDef::After(e) => segs[e].as_ref().map(Seg::end),
                    };
                    if t.is_some() {
                        key_t[i + 1] = t;
                        changed = true;
                    }
                }
            }
            // the earliest transition whose start (and end key frame) is known
            let mut pick: Option<(usize, f64)> = None;
            for (i, e) in board.entries.iter().enumerate() {
                if segs[i].is_some() {
                    continue;
                }
                let s = match e.start {
                    StartAt::Key(k) => key_t[k],
                    StartAt::Seq => match board.entries[..i].iter().rposition(|p| p.var == e.var) {
                        None => Some(0.0),
                        Some(p) => segs[p].as_ref().map(Seg::end),
                    },
                };
                let Some(s) = s else { continue };
                if e.end.is_some_and(|k| key_t[k].is_none()) {
                    continue;
                }
                if pick.is_none_or(|(_, ps)| s < ps) {
                    pick = Some((i, s));
                }
            }
            let Some((i, s)) = pick else { break };
            let e = &board.entries[i];
            // the variable's value and velocity when it starts
            let before = bound_order
                .iter()
                .rev()
                .filter_map(|j| {
                    let seg = segs[*j].as_ref()?;
                    (board.entries[*j].var == e.var && seg.start <= s).then_some(seg)
                })
                .max_by(|a, b| a.start.total_cmp(&b.start));
            let (v0, vel0) = match before {
                Some(seg) => {
                    let end = seg.end();
                    if s > end {
                        (seg.curve.final_value(), 0.0)
                    } else if s == end {
                        (
                            seg.curve.final_value(),
                            seg.curve.velocity(seg.curve.duration()),
                        )
                    } else {
                        (
                            seg.curve.value(s - seg.start),
                            seg.curve.velocity(s - seg.start),
                        )
                    }
                }
                None => self.predict(e.var, start, b),
            };
            let v0 = e.init_value.unwrap_or(v0);
            let vel0 = e.init_velocity.unwrap_or(vel0);
            let curve = match e.end {
                Some(k) => {
                    let gap = key_t[k].unwrap_or(s) - s;
                    if gap < 0.0 {
                        return Err(UI_E_START_KEYFRAME_AFTER_END);
                    }
                    let c = e.def.bind(v0, vel0, Some(gap));
                    if (c.duration() - gap).abs() > 1e-12 {
                        Box::new(Scaled { c, d: gap }) as Box<dyn Curve>
                    } else {
                        c
                    }
                }
                None => e.def.bind(v0, vel0, None),
            };
            segs[i] = Some(Seg { start: s, curve });
            bound_order.push(i);
        }
        if segs.iter().any(Option::is_none) {
            return Err(UI_E_END_KEYFRAME_NOT_DETERMINED);
        }
        let segs: Vec<Seg> = segs.into_iter().flatten().collect();
        // loops
        let mut loops = vec![];
        for lp in &board.loops {
            let (Some(a), Some(z)) = (key_t[lp.a], key_t[lp.b]) else {
                return Err(UI_E_END_KEYFRAME_NOT_DETERMINED);
            };
            if z < a {
                return Err(UI_E_START_KEYFRAME_AFTER_END);
            }
            if z > a {
                loops.push(LoopT {
                    a,
                    b: z,
                    plays: (lp.count != REPEAT_INDEFINITELY).then(|| lp.count as u32 + 1),
                });
            }
        }
        loops.sort_by(|x, y| x.a.total_cmp(&y.a));
        if loops.windows(2).any(|w| w[1].a < w[0].b) {
            return Err(UI_E_LOOPS_OVERLAP);
        }
        let end_t = segs
            .iter()
            .map(Seg::end)
            .chain(loops.iter().map(|l| l.b))
            .fold(0.0, f64::max);
        let mut tracks: Vec<Track> = vec![];
        for (e, seg) in board.entries.iter().zip(segs) {
            let i = match tracks.iter().position(|t| t.var == e.var) {
                Some(i) => i,
                None => {
                    tracks.push(Track {
                        var: e.var,
                        v0: 0.0,
                        segs: vec![],
                        end_t: 0.0,
                        cut: None,
                    });
                    tracks.len() - 1
                }
            };
            tracks[i].segs.push(seg);
        }
        for v in &board.holds {
            if !tracks.iter().any(|t| t.var == *v) {
                tracks.push(Track {
                    var: *v,
                    v0: 0.0,
                    segs: vec![],
                    end_t: 0.0,
                    cut: None,
                });
            }
        }
        for t in &mut tracks {
            t.segs.sort_by(|a, b| a.start.total_cmp(&b.start));
            t.v0 = self.predict(t.var, start, b).0;
            t.end_t = if board.holds.contains(&t.var) {
                end_t
            } else {
                t.segs.iter().map(Seg::end).fold(0.0, f64::max)
            };
        }
        Ok(Played {
            tracks,
            end_t,
            timing: Timing {
                loops,
                map: TimeMap {
                    anchor_abs: start,
                    anchor_local: 0.0,
                    speed: 1.0,
                    jump: false,
                },
            },
        })
    }

    /// The scheduled storyboards that animate a variable of `b` past `now`.
    pub fn conflicts(&self, b: u32, now: f64) -> Vec<Conflict> {
        let now = now.max(self.last);
        let Some(board) = self.boards.get(&b) else {
            return vec![];
        };
        let delay = board.delay.unwrap_or(self.default_delay);
        let vars = board.vars();
        let mut out = vec![];
        for id in &self.active {
            if *id == b {
                continue;
            }
            let Some(e) = self.boards.get(id) else {
                continue;
            };
            let Some(p) = &e.play else { continue };
            let end = vars
                .iter()
                .filter_map(|v| p.var_end_abs(*v, &p.timing))
                .fold(f64::NEG_INFINITY, f64::max);
            if end > now {
                out.push(Conflict {
                    board: *id,
                    started: e.status == BoardStatus::Playing || now >= e.abs_start,
                    effect: if acceptable(end - now, delay) {
                        Effect::Delay
                    } else {
                        Effect::Failure
                    },
                });
            }
        }
        out
    }

    /// Schedule `b` at `now` with the comparisons' `decisions` about its conflicts.
    pub fn schedule(
        &mut self,
        b: u32,
        now: f64,
        decisions: &[(u32, Decision)],
    ) -> Result<(SchedResult, Vec<Event>), Hresult> {
        if self.shutdown {
            return Err(UI_E_SHUTDOWN_CALLED);
        }
        // NaN would pass max() and stall the time line; infinities would end it.
        if !now.is_finite() {
            return Err(E_INVALIDARG);
        }
        let now = now.max(self.last);
        let board = self.boards.get(&b).ok_or(E_INVALIDARG)?;
        if board.active() {
            return Ok((SchedResult::AlreadyScheduled, vec![]));
        }
        let delay = board.delay.unwrap_or(self.default_delay);
        let vars = board.vars();
        let conflicts = self.conflicts(b, now);
        // when the new storyboard can start, decisions applied
        let mut start = now;
        for c in &conflicts {
            let d = decisions
                .iter()
                .find(|(id, _)| *id == c.board)
                .map_or(Decision::None, |(_, d)| *d);
            let e = &self.boards[&c.board];
            let Some(p) = &e.play else { continue };
            let mut timing = p.timing.clone();
            let end = match d {
                Decision::Cancel if !c.started => now,
                Decision::Trim => now,
                Decision::Conclude | Decision::Compress | Decision::Cancel | Decision::None => {
                    if d != Decision::None {
                        timing.conclude(timing.map.local(now).max(0.0));
                    }
                    let end = vars
                        .iter()
                        .filter_map(|v| p.var_end_abs(*v, &timing))
                        .fold(now, f64::max);
                    if d == Decision::Compress && delay >= 0.0 {
                        end.min(now + delay)
                    } else {
                        end
                    }
                }
            };
            start = start.max(end);
        }
        let mut events = vec![];
        if start > now && !acceptable(start - now, delay) {
            let bd = self.boards.get_mut(&b).ok_or(E_INVALIDARG)?;
            let old = bd.status;
            bd.status = BoardStatus::InsufficientPriority;
            if old != BoardStatus::InsufficientPriority {
                events.push(Event::Status {
                    board: b,
                    new: BoardStatus::InsufficientPriority,
                    old,
                });
            }
            return Ok((SchedResult::InsufficientPriority, events));
        }
        // A storyboard that cannot be laid out fails before the decisions touch the others
        // (module-fuzz: a Cancel decision ended its storyboard, then the layout failed, so the
        // cancellation was never reported and the manager stayed busy with nothing scheduled).
        let pre = self.bind(b, start)?;
        // apply the decisions
        for c in &conflicts {
            let d = decisions
                .iter()
                .find(|(id, _)| *id == c.board)
                .map_or(Decision::None, |(_, d)| *d);
            match d {
                Decision::None => {}
                Decision::Cancel if !c.started => {
                    self.end_board(c.board, BoardStatus::Cancelled, &mut events);
                }
                Decision::Trim => {
                    if let Some(p) = self.boards.get_mut(&c.board).and_then(|e| e.play.as_mut()) {
                        let l = p.timing.map.local(now);
                        for t in &mut p.tracks {
                            if vars.contains(&t.var) {
                                t.cut = Some(t.cut.map_or(l, |c| c.min(l)));
                            }
                        }
                    }
                }
                Decision::Cancel | Decision::Conclude => {
                    if let Some(p) = self.boards.get_mut(&c.board).and_then(|e| e.play.as_mut()) {
                        let l = p.timing.map.local(now).max(0.0);
                        p.timing.conclude(l);
                    }
                }
                Decision::Compress => {
                    if let Some(p) = self.boards.get_mut(&c.board).and_then(|e| e.play.as_mut()) {
                        p.finish_by(now, delay.max(0.0));
                    }
                }
            }
        }
        // again with the decisions applied (the start values predicted from the storyboards they
        // changed); should those start values make the layout fail, the first one stands
        let mut play = self.bind(b, start).unwrap_or(pre);
        if self.mode == Mode::Disabled {
            play.finish_by(start, 0.0);
        }
        let bd = self.boards.get_mut(&b).ok_or(E_INVALIDARG)?;
        let old = bd.status;
        bd.status = BoardStatus::Scheduled;
        bd.abs_start = start;
        bd.play = Some(play);
        events.push(Event::Status {
            board: b,
            new: BoardStatus::Scheduled,
            old,
        });
        let pos = self
            .active
            .iter()
            .position(|id| self.boards.get(id).is_some_and(|x| x.abs_start > start))
            .unwrap_or(self.active.len());
        self.active.insert(pos, b);
        self.set_busy(&mut events);
        Ok((
            if start > now {
                SchedResult::Deferred
            } else {
                SchedResult::Succeeded
            },
            events,
        ))
    }

    fn set_busy(&mut self, events: &mut Vec<Event>) {
        let busy = !self.active.is_empty();
        if busy != self.busy {
            self.busy = busy;
            events.push(Event::Manager { busy });
        }
    }

    /// Takes `b` off the schedule with status `st`.
    fn end_board(&mut self, b: u32, st: BoardStatus, events: &mut Vec<Event>) {
        self.active.retain(|x| *x != b);
        if let Some(bd) = self.boards.get_mut(&b) {
            let old = bd.status;
            bd.status = st;
            bd.play = None;
            if old != st {
                events.push(Event::Status {
                    board: b,
                    new: st,
                    old,
                });
            }
        }
        for v in self.vars.values_mut() {
            if v.board == Some(b) {
                v.board = None;
            }
        }
    }

    fn active_play(&mut self, b: u32) -> Result<&mut Played, Hresult> {
        let bd = self.boards.get_mut(&b).ok_or(E_INVALIDARG)?;
        if !bd.active() {
            return Err(UI_E_STORYBOARD_NOT_PLAYING);
        }
        bd.play.as_mut().ok_or(UI_E_STORYBOARD_NOT_PLAYING)
    }

    pub fn conclude(&mut self, b: u32) -> Result<(), Hresult> {
        let now = self.last;
        let p = self.active_play(b)?;
        let l = p.timing.map.local(now).max(0.0);
        p.timing.conclude(l);
        Ok(())
    }

    pub fn finish(&mut self, b: u32, deadline: f64) -> Result<(), Hresult> {
        if !deadline.is_finite() || deadline < 0.0 {
            return Err(E_INVALIDARG);
        }
        let now = self.last;
        self.active_play(b)?.finish_by(now, deadline);
        Ok(())
    }

    pub fn abandon(&mut self, b: u32) -> Vec<Event> {
        let mut events = vec![];
        let Some(bd) = self.boards.get(&b) else {
            return events;
        };
        if bd.active() {
            let st = if bd.status == BoardStatus::Playing {
                BoardStatus::Truncated
            } else {
                BoardStatus::Cancelled
            };
            self.end_board(b, st, &mut events);
            self.set_busy(&mut events);
        }
        events
    }

    pub fn finish_all(&mut self, deadline: f64) -> Result<(), Hresult> {
        if !deadline.is_finite() || deadline < 0.0 {
            return Err(E_INVALIDARG);
        }
        let now = self.last;
        for id in self.active.clone() {
            if let Some(p) = self.boards.get_mut(&id).and_then(|b| b.play.as_mut()) {
                p.finish_by(now, deadline);
            }
        }
        Ok(())
    }

    pub fn abandon_all(&mut self) -> Vec<Event> {
        let mut events = vec![];
        for id in self.active.clone() {
            events.extend(self.abandon(id));
        }
        events
    }

    pub fn pause(&mut self) {
        if self.pause.is_none() {
            self.pause = Some(Pause {
                at: self.last,
                seen: None,
            });
        }
    }

    pub fn resume(&mut self) {
        if let Some(p) = self.pause.take() {
            self.shift_pending = Some(p.seen.unwrap_or(p.at) - p.at);
        }
    }

    pub fn paused(&self) -> bool {
        self.pause.is_some()
    }

    /// Seconds since `b` started (it is playing).
    pub fn elapsed(&self, b: u32) -> Result<f64, Hresult> {
        let bd = self.boards.get(&b).ok_or(E_INVALIDARG)?;
        match (&bd.play, bd.status) {
            (Some(_), BoardStatus::Playing) => Ok((self.last - bd.abs_start).max(0.0)),
            _ => Err(UI_E_STORYBOARD_NOT_PLAYING),
        }
    }

    /// The value the variable ends with once the scheduled storyboards are done.
    pub fn final_value(&self, var: u32) -> Result<f64, Hresult> {
        let v = self.vars.get(&var).ok_or(E_INVALIDARG)?;
        let mut best: Option<(f64, Option<f64>)> = None;
        for id in &self.active {
            let Some(bd) = self.boards.get(id) else {
                continue;
            };
            let Some(p) = &bd.play else { continue };
            if let Some(f) = p.final_of(var)
                && best.is_none_or(|(s, _)| bd.abs_start >= s)
            {
                best = Some((bd.abs_start, f));
            }
        }
        match best {
            None => Ok(v.get()),
            Some((_, Some(f))) => Ok(v.clamp(f)),
            Some((_, None)) => Err(UI_E_VALUE_NOT_DETERMINED),
        }
    }

    /// Moves every variable to manager time `now`: (some variable changed, events).
    pub fn update(&mut self, now: f64) -> Result<(bool, Vec<Event>), Hresult> {
        if self.shutdown {
            return Err(UI_E_SHUTDOWN_CALLED);
        }
        if !now.is_finite() {
            return Err(E_INVALIDARG);
        }
        let now = now.max(self.last);
        if let Some(p) = &mut self.pause {
            p.seen = Some(now);
            self.last = now;
            return Ok((false, vec![]));
        }
        if let Some(shift) = self.shift_pending.take()
            && shift > 0.0
        {
            for id in &self.active {
                if let Some(bd) = self.boards.get_mut(id) {
                    bd.abs_start += shift;
                    if let Some(p) = &mut bd.play {
                        p.timing.map.anchor_abs += shift;
                    }
                }
            }
        }
        let before: Vec<(u32, f64, i32)> = self
            .vars
            .iter()
            .map(|(id, v)| (*id, v.get(), round(v.get(), v.rounding)))
            .collect();
        for v in self.vars.values_mut() {
            v.prev = v.value;
        }
        let mut started = vec![];
        let mut updated = vec![];
        let mut ended = vec![];
        let mut writes: Vec<(u32, u32, f64, bool)> = vec![];
        for id in &self.active {
            let Some(bd) = self.boards.get_mut(id) else {
                continue;
            };
            if bd.status == BoardStatus::Scheduled && now >= bd.abs_start {
                bd.status = BoardStatus::Playing;
                started.push(Event::Status {
                    board: *id,
                    new: BoardStatus::Playing,
                    old: BoardStatus::Scheduled,
                });
            }
            if bd.status != BoardStatus::Playing {
                continue;
            }
            let Some(p) = &bd.play else { continue };
            let l = p.timing.map.local(now);
            for tr in &p.tracks {
                let (v, _, live) = p.eval(tr, l);
                writes.push((tr.var, *id, v, live));
            }
            updated.push(Event::Updated(*id));
            if l >= p.end_l(&p.timing) {
                let st = if p.tracks.iter().any(|t| t.cut.is_some()) {
                    BoardStatus::Truncated
                } else {
                    BoardStatus::Finished
                };
                ended.push((*id, st));
            }
        }
        // in start order: a later storyboard's value wins
        let mut writer: HashMap<u32, u32> = HashMap::new();
        for (var, board, v, live) in writes {
            if let Some(x) = self.vars.get_mut(&var) {
                x.value = v;
                x.board = live.then_some(board);
                writer.insert(var, board);
            }
        }
        let mut events = started;
        let mut changed = false;
        let mut ids: Vec<&(u32, f64, i32)> = before.iter().collect();
        ids.sort_by_key(|x| x.0);
        for (id, old, old_i) in ids {
            let Some(v) = self.vars.get(id) else { continue };
            let new = v.get();
            let by = writer.get(id).copied().or(v.board);
            if new != *old {
                changed = true;
                events.push(Event::Value {
                    var: *id,
                    board: by,
                    new,
                    old: *old,
                });
                let ni = round(new, v.rounding);
                if ni != *old_i {
                    events.push(Event::Int {
                        var: *id,
                        board: by,
                        new: ni,
                        old: *old_i,
                    });
                }
            }
        }
        events.extend(updated);
        for (id, st) in ended {
            self.end_board(id, st, &mut events);
        }
        self.set_busy(&mut events);
        self.last = now;
        Ok((changed, events))
    }

    /// Shutdown: every storyboard abandoned; later calls fail with UI_E_SHUTDOWN_CALLED.
    pub fn shut_down(&mut self) -> Vec<Event> {
        let ev = self.abandon_all();
        self.shutdown = true;
        ev
    }
}

fn acceptable(wait: f64, delay: f64) -> bool {
    if delay == SECONDS_EVENTUALLY {
        wait.is_finite()
    } else {
        wait <= delay + 1e-9
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn tr(var: u32, tkey: usize, s: Spec) -> NewTransition {
        NewTransition {
            var,
            tkey,
            def: Box::new(s),
            init_value: None,
            init_velocity: None,
        }
    }

    #[test]
    fn library_curves_hit_their_ends() {
        let cases = [
            (Spec::Linear { d: 2.0, to: 10.0 }, 0.0, 0.0, 2.0, 10.0),
            (
                Spec::LinearFromSpeed {
                    speed: 5.0,
                    to: 10.0,
                },
                0.0,
                0.0,
                2.0,
                10.0,
            ),
            (Spec::Instantaneous { to: 3.0 }, 0.0, 0.0, 0.0, 3.0),
            (Spec::Constant { d: 1.0 }, 4.0, 0.0, 1.0, 4.0),
            (
                Spec::Discrete {
                    delay: 1.0,
                    to: 7.0,
                    hold: 0.5,
                },
                2.0,
                0.0,
                1.5,
                7.0,
            ),
            (
                Spec::AccelerateDecelerate {
                    d: 1.0,
                    to: 100.0,
                    accel: 0.3,
                    decel: 0.3,
                },
                0.0,
                0.0,
                1.0,
                100.0,
            ),
            (Spec::Reversal { d: 2.0 }, 5.0, 3.0, 2.0, 5.0),
            (
                Spec::Cubic {
                    d: 1.0,
                    to: 8.0,
                    vel: 2.0,
                },
                0.0,
                1.0,
                1.0,
                8.0,
            ),
            (
                Spec::SmoothStop {
                    max_d: 2.0,
                    to: 10.0,
                },
                0.0,
                0.0,
                2.0,
                10.0,
            ),
            // vel0 20 over distance 10: stops in 2*10/20 = 1 s
            (
                Spec::SmoothStop {
                    max_d: 2.0,
                    to: 10.0,
                },
                0.0,
                20.0,
                1.0,
                10.0,
            ),
            // too slow to stop in time: cubic over the maximum
            (
                Spec::SmoothStop {
                    max_d: 2.0,
                    to: 10.0,
                },
                0.0,
                1.0,
                2.0,
                10.0,
            ),
            (
                Spec::Parabolic {
                    to: 10.0,
                    vel: 0.0,
                    accel: -5.0,
                },
                0.0,
                0.0,
                2.0,
                10.0,
            ),
        ];
        for (spec, v0, vel0, d, to) in cases {
            assert!(spec.valid(), "{spec:?}");
            let c = spec.curve(v0, vel0);
            assert!(
                close(c.duration(), d),
                "{spec:?}: duration {}",
                c.duration()
            );
            assert!(
                close(c.final_value(), to),
                "{spec:?}: final {}",
                c.final_value()
            );
            assert!(
                close(c.value(0.0), if d == 0.0 { to } else { v0 }),
                "{spec:?}: start"
            );
        }
    }

    #[test]
    fn velocities_are_continuous_where_documented() {
        // SmoothStop from a matching velocity: starts at it, ends at rest
        let c = Spec::SmoothStop {
            max_d: 2.0,
            to: 10.0,
        }
        .curve(0.0, 20.0);
        assert!(close(c.velocity(0.0), 20.0));
        assert!(close(c.velocity(c.duration()), 0.0));
        let c = Spec::SmoothStop {
            max_d: 2.0,
            to: 10.0,
        }
        .curve(0.0, 1.0);
        assert!(close(c.velocity(0.0), 1.0));
        assert!(close(c.velocity(2.0), 0.0));
        // SmoothStop from rest (e.g. a 0.1 s transition): no parabola stops there, so
        // the documented cubic, i.e. smoothstep v0 + dv*(3s^2 - 2s^3), rest to rest
        let c = Spec::SmoothStop {
            max_d: 2.0,
            to: 10.0,
        }
        .curve(2.0, 0.0);
        assert!(close(c.duration(), 2.0));
        assert!(close(c.velocity(0.0), 0.0), "{}", c.velocity(0.0));
        assert!(close(c.velocity(2.0), 0.0));
        assert!(close(c.value(0.5), 2.0 + 8.0 * 0.15625), "{}", c.value(0.5));
        assert!(close(c.value(1.0), 6.0), "{}", c.value(1.0));
        assert!(close(c.value(1.5), 2.0 + 8.0 * 0.84375), "{}", c.value(1.5));
        assert!(
            close(c.velocity(1.0), 1.5 * 8.0 / 2.0),
            "{}",
            c.velocity(1.0)
        );
        // moving away from the target: keeps its velocity at the start, turns, stops at `to`
        let c = Spec::SmoothStop {
            max_d: 1.0,
            to: 1.0,
        }
        .curve(0.0, -3.0);
        assert!(close(c.duration(), 1.0));
        assert!(close(c.velocity(0.0), -3.0), "{}", c.velocity(0.0));
        assert!(close(c.velocity(1.0), 0.0));
        assert_eq!(c.final_value(), 1.0, "exactly the final value");
        assert!(close(c.value(1.0), 1.0));
        // accelerate-decelerate: rest to rest, the middle at constant speed
        let c = Spec::AccelerateDecelerate {
            d: 1.0,
            to: 100.0,
            accel: 0.2,
            decel: 0.2,
        }
        .curve(0.0, 0.0);
        assert!(close(c.velocity(0.0), 0.0));
        assert!(close(c.velocity(1.0), 0.0));
        assert!(close(c.velocity(0.4), c.velocity(0.6)));
        assert!(close(c.value(0.5), 50.0));
        // reversal: velocity flips, back to the start
        let c = Spec::Reversal { d: 2.0 }.curve(1.0, 4.0);
        assert!(close(c.velocity(2.0), -4.0));
        // cubic matches both end velocities
        let c = Spec::Cubic {
            d: 1.0,
            to: 8.0,
            vel: 2.0,
        }
        .curve(0.0, 1.0);
        assert!(close(c.velocity(0.0), 1.0) && close(c.velocity(1.0), 2.0));
        // parabolic ends at its final velocity
        let c = Spec::Parabolic {
            to: 10.0,
            vel: 0.0,
            accel: -5.0,
        }
        .curve(0.0, 0.0);
        assert!(close(c.velocity(c.duration()), 0.0));
    }

    #[test]
    fn sinusoids() {
        let c = Spec::SinusoidalFromRange {
            d: 4.0,
            min: 0.0,
            max: 10.0,
            period: 2.0,
            decreasing: false,
        }
        .curve(5.0, 0.0);
        assert!(close(c.value(0.0), 5.0));
        assert!(close(c.value(0.5), 10.0));
        assert!(close(c.value(1.5), 0.0));
        assert!(c.velocity(0.0) > 0.0);
        let c = Spec::SinusoidalFromRange {
            d: 4.0,
            min: 0.0,
            max: 10.0,
            period: 2.0,
            decreasing: true,
        }
        .curve(5.0, 0.0);
        assert!(c.velocity(0.0) < 0.0);
        let c = Spec::SinusoidalFromVelocity {
            d: 1.0,
            period: 1.0,
        }
        .curve(2.0, 3.0);
        assert!(close(c.value(0.0), 2.0) && close(c.velocity(0.0), 3.0));
    }

    #[test]
    fn invalid_parameters() {
        assert!(!Spec::Linear { d: -1.0, to: 0.0 }.valid());
        assert!(
            !Spec::LinearFromSpeed {
                speed: 0.0,
                to: 1.0
            }
            .valid()
        );
        assert!(
            !Spec::AccelerateDecelerate {
                d: 1.0,
                to: 1.0,
                accel: 0.7,
                decel: 0.5
            }
            .valid()
        );
        assert!(
            !Spec::SinusoidalFromVelocity {
                d: 1.0,
                period: 0.0
            }
            .valid()
        );
        assert!(!Spec::Instantaneous { to: f64::NAN }.valid());
    }

    #[test]
    fn rounding_modes() {
        assert_eq!(round(2.5, Rounding::Nearest), 3);
        assert_eq!(round(-2.5, Rounding::Nearest), -3);
        assert_eq!(round(2.7, Rounding::Floor), 2);
        assert_eq!(round(2.1, Rounding::Ceiling), 3);
        assert_eq!(round(1e20, Rounding::Nearest), i32::MAX);
        assert_eq!(round(f64::NAN, Rounding::Nearest), 0);
    }

    /// A manager with one variable at `v`.
    fn one(v: f64) -> (Engine, u32) {
        let mut e = Engine::default();
        let x = e.new_var(v);
        (e, x)
    }

    fn sched(e: &mut Engine, b: u32, now: f64) -> SchedResult {
        e.schedule(b, now, &[]).unwrap().0
    }

    #[test]
    fn a_storyboard_plays_and_finishes() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 1, Spec::Linear { d: 1.0, to: 10.0 }))
            .unwrap();
        let (r, ev) = e.schedule(b, 5.0, &[]).unwrap();
        assert_eq!(r, SchedResult::Succeeded);
        assert!(ev.contains(&Event::Manager { busy: true }));
        assert!(e.busy());
        assert_eq!(e.final_value(x).unwrap(), 10.0);
        let (ch, ev) = e.update(5.5).unwrap();
        assert!(ch);
        assert!(close(e.var(x).unwrap().get(), 5.0));
        assert!(ev.contains(&Event::Status {
            board: b,
            new: BoardStatus::Playing,
            old: BoardStatus::Scheduled
        }));
        assert!(ev.contains(&Event::Updated(b)));
        assert_eq!(e.var(x).unwrap().board, Some(b));
        assert_eq!(e.elapsed(b).unwrap(), 0.5);
        let (_, ev) = e.update(7.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 10.0);
        assert!(close(e.var(x).unwrap().get_prev(), 5.0));
        assert!(ev.contains(&Event::Status {
            board: b,
            new: BoardStatus::Finished,
            old: BoardStatus::Playing
        }));
        assert!(ev.contains(&Event::Manager { busy: false }));
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::Int {
                new: 10,
                old: 5,
                ..
            }
        )));
        assert!(
            ev.contains(&Event::Value {
                var: x,
                board: Some(b),
                new: 10.0,
                old: 5.0
            }),
            "the last frame names its storyboard"
        );
        assert!(!e.busy());
        assert_eq!(e.var(x).unwrap().board, None);
        // nothing left: no change
        let (ch, ev) = e.update(8.0).unwrap();
        assert!(!ch && ev.is_empty());
        // it can be scheduled again
        assert_eq!(sched(&mut e, b, 8.0), SchedResult::Succeeded);
        assert!(e.conflicts(b, 8.0).is_empty(), "never with itself");
        assert_eq!(
            e.schedule(b, 8.0, &[]).unwrap().0,
            SchedResult::AlreadyScheduled
        );
    }

    #[test]
    fn sequential_transitions_chain_value_and_velocity() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 1, Spec::Linear { d: 1.0, to: 10.0 }))
            .unwrap();
        // smooth stop after a linear at 10/s: the 10/s carries over, so it stops in 2*5/10 = 1 s
        e.add_transition(
            b,
            tr(
                x,
                2,
                Spec::SmoothStop {
                    max_d: 5.0,
                    to: 15.0,
                },
            ),
        )
        .unwrap();
        let k = e.add_key_after(b, 2).unwrap();
        let y = e.new_var(100.0);
        e.add_transition_at(b, tr(y, 3, Spec::Instantaneous { to: 1.0 }), k, None)
            .unwrap();
        sched(&mut e, b, 0.0);
        e.update(1.5).unwrap();
        let v = e.var(x).unwrap().get();
        assert!(v > 10.0 && v < 15.0, "{v}");
        assert_eq!(e.var(y).unwrap().get(), 100.0, "y waits for the key frame");
        e.update(2.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 15.0);
        assert_eq!(e.var(y).unwrap().get(), 1.0);
        assert!(!e.busy());
    }

    #[test]
    fn transitions_between_key_frames_stretch() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        let k1 = e.add_key_offset(b, KEY_START, 1.0).unwrap();
        let k2 = e.add_key_offset(b, k1, 2.0).unwrap();
        // speed 100 would take 0.1 s: stretched to 2 s
        e.add_transition_at(
            b,
            tr(
                x,
                1,
                Spec::LinearFromSpeed {
                    speed: 100.0,
                    to: 10.0,
                },
            ),
            k1,
            Some(k2),
        )
        .unwrap();
        sched(&mut e, b, 0.0);
        e.update(1.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 0.0);
        e.update(2.0).unwrap();
        assert!(close(e.var(x).unwrap().get(), 5.0));
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 10.0);
        assert!(!e.busy());
        // bad key frames
        let b2 = e.new_board();
        assert_eq!(
            e.add_transition_at(b2, tr(x, 9, Spec::Constant { d: 1.0 }), 7, None),
            Err(E_INVALIDARG)
        );
        assert_eq!(
            e.add_key_after(b2, 42),
            Err(UI_E_TRANSITION_NOT_IN_STORYBOARD)
        );
    }

    #[test]
    fn end_key_frame_before_start_fails() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        let k1 = e.add_key_offset(b, KEY_START, 2.0).unwrap();
        let k2 = e.add_key_offset(b, KEY_START, 1.0).unwrap();
        e.add_transition_at(b, tr(x, 1, Spec::Linear { d: 1.0, to: 1.0 }), k1, Some(k2))
            .unwrap();
        assert_eq!(
            e.schedule(b, 0.0, &[]).map(|r| r.0),
            Err(UI_E_START_KEYFRAME_AFTER_END)
        );
        assert!(!e.busy());
    }

    #[test]
    fn loops_repeat_and_conclude() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 1, Spec::Linear { d: 1.0, to: 10.0 }))
            .unwrap();
        let k = e.add_key_after(b, 1).unwrap();
        e.repeat(b, KEY_START, k, 2).unwrap();
        sched(&mut e, b, 0.0);
        assert_eq!(e.final_value(x).unwrap(), 10.0);
        e.update(1.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 5.0), "second pass");
        e.update(2.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 5.0), "third pass");
        assert!(e.busy());
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 10.0);
        assert!(!e.busy());

        // endless, then concluded: ends after the current pass
        let b = e.new_board();
        e.add_transition(b, tr(x, 2, Spec::Linear { d: 1.0, to: 20.0 }))
            .unwrap();
        let k = e.add_key_after(b, 2).unwrap();
        e.repeat(b, KEY_START, k, REPEAT_INDEFINITELY).unwrap();
        sched(&mut e, b, 10.0);
        assert_eq!(e.final_value(x), Err(UI_E_VALUE_NOT_DETERMINED));
        e.update(15.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 15.0));
        assert!(e.busy());
        e.conclude(b).unwrap();
        e.update(15.9).unwrap();
        assert!(e.busy());
        e.update(16.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 20.0);
        assert!(!e.busy());
        assert_eq!(e.conclude(b), Err(UI_E_STORYBOARD_NOT_PLAYING));
    }

    /// module-fuzz uianim_engine: Finish with no time left makes the storyboard's local time
    /// infinite; a Conclude after it counted the loop's passes as u64::MAX + 1 (debug: overflow
    /// panic; release: 0 plays, a section offset of u32::MAX loop lengths).
    #[test]
    fn conclude_after_finish_now_keeps_the_loops() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        let k = e.add_key_offset(b, KEY_START, 1.0).unwrap();
        e.add_transition_at(
            b,
            tr(x, 1, Spec::Linear { d: 1.0, to: 4.0 }),
            KEY_START,
            Some(k),
        )
        .unwrap();
        e.repeat(b, KEY_START, k, REPEAT_INDEFINITELY).unwrap();
        sched(&mut e, b, 0.0);
        e.update(0.5).unwrap();
        e.finish(b, 0.0).unwrap();
        e.conclude(b).unwrap();
        e.update(0.5).unwrap();
        assert_eq!(e.board(b).unwrap().status, BoardStatus::Finished);
        assert_eq!(e.var(x).unwrap().get(), 4.0);
    }

    /// module-fuzz uianim_engine: a Schedule that fails on its own layout leaves the storyboards
    /// it conflicts with alone (a Cancel decision used to end one first: never reported, and the
    /// manager stayed busy with nothing scheduled).
    #[test]
    fn failed_schedule_applies_no_decision() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 10.0, to: 1.0 }))
            .unwrap();
        sched(&mut e, a, 5.0);
        let b = e.new_board();
        let k1 = e.add_key_offset(b, KEY_START, 1.0).unwrap();
        let k2 = e.add_key_offset(b, KEY_START, 2.0).unwrap();
        e.add_transition_at(b, tr(x, 2, Spec::Linear { d: 1.0, to: 0.0 }), k2, Some(k1))
            .unwrap();
        assert!(!e.conflicts(b, 1.0)[0].started);
        assert_eq!(
            e.schedule(b, 1.0, &[(a, Decision::Cancel)]).err(),
            Some(UI_E_START_KEYFRAME_AFTER_END)
        );
        assert_eq!(e.board(a).unwrap().status, BoardStatus::Scheduled);
        assert_eq!(e.active_boards(), &[a]);
        assert!(e.busy());
    }

    #[test]
    fn overlapping_loops_fail() {
        let (mut e, x) = one(0.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 1, Spec::Linear { d: 3.0, to: 1.0 }))
            .unwrap();
        let k1 = e.add_key_offset(b, KEY_START, 1.0).unwrap();
        let k2 = e.add_key_offset(b, KEY_START, 2.0).unwrap();
        e.repeat(b, KEY_START, k2, 1).unwrap();
        e.repeat(b, k1, k2, 1).unwrap();
        assert_eq!(
            e.schedule(b, 0.0, &[]).map(|r| r.0),
            Err(UI_E_LOOPS_OVERLAP)
        );
    }

    #[test]
    fn conflicts_defer_or_fail_by_delay() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        // default delay 0: insufficient priority
        let b = e.new_board();
        e.add_transition(b, tr(x, 2, Spec::Linear { d: 1.0, to: 0.0 }))
            .unwrap();
        let c = e.conflicts(b, 1.0);
        assert_eq!(
            c,
            vec![Conflict {
                board: a,
                started: true,
                effect: Effect::Failure
            }]
        );
        let (r, ev) = e.schedule(b, 1.0, &[]).unwrap();
        assert_eq!(r, SchedResult::InsufficientPriority);
        assert_eq!(
            e.board(b).unwrap().status,
            BoardStatus::InsufficientPriority
        );
        assert_eq!(ev.len(), 1);
        // module-fuzz uianim_engine: a second refusal changes nothing, so it reports no
        // status change (it reported InsufficientPriority -> InsufficientPriority)
        let (r, ev) = e.schedule(b, 1.0, &[]).unwrap();
        assert_eq!(r, SchedResult::InsufficientPriority);
        assert!(ev.is_empty(), "{ev:?}");
        // a longer acceptable delay: deferred to a's end, starting from 10
        e.set_delay(b, 1.5).unwrap();
        assert_eq!(e.conflicts(b, 1.0)[0].effect, Effect::Delay);
        assert_eq!(sched(&mut e, b, 1.0), SchedResult::Deferred);
        assert_eq!(e.final_value(x).unwrap(), 0.0);
        e.update(2.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 10.0);
        e.update(2.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 5.0));
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 0.0);
        assert!(!e.busy());
        // EVENTUALLY: any finite wait
        e.set_default_delay(SECONDS_EVENTUALLY);
        let a = e.new_board();
        e.add_transition(a, tr(x, 3, Spec::Linear { d: 100.0, to: 1.0 }))
            .unwrap();
        sched(&mut e, a, 3.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 4, Spec::Linear { d: 1.0, to: 1.0 }))
            .unwrap();
        assert_eq!(sched(&mut e, b, 3.0), SchedResult::Deferred);
    }

    #[test]
    fn trim_takes_over_from_the_current_value() {
        let (mut e, x) = one(0.0);
        let y = e.new_var(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        e.add_transition(a, tr(y, 2, Spec::Linear { d: 4.0, to: 4.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        let b = e.new_board();
        e.add_transition(b, tr(x, 3, Spec::Linear { d: 1.0, to: 0.0 }))
            .unwrap();
        let (r, _) = e.schedule(b, 1.0, &[(a, Decision::Trim)]).unwrap();
        assert_eq!(r, SchedResult::Succeeded);
        e.update(1.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 2.5), "from 5 to 0 over 1 s");
        assert!(close(e.var(y).unwrap().get(), 1.5), "y still a's");
        e.update(2.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 0.0);
        let (_, ev) = e.update(4.0).unwrap();
        assert!(ev.contains(&Event::Status {
            board: a,
            new: BoardStatus::Truncated,
            old: BoardStatus::Playing
        }));
        assert_eq!(e.var(y).unwrap().get(), 4.0);
    }

    #[test]
    fn cancel_a_storyboard_not_started() {
        let (mut e, x) = one(0.0);
        e.set_default_delay(10.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        let b = e.new_board();
        e.add_transition(b, tr(x, 2, Spec::Linear { d: 2.0, to: 20.0 }))
            .unwrap();
        sched(&mut e, b, 0.0); // deferred to 2
        let c = e.new_board();
        e.add_transition(c, tr(x, 3, Spec::Linear { d: 1.0, to: 5.0 }))
            .unwrap();
        let cs = e.conflicts(c, 0.0);
        assert_eq!(cs.len(), 2);
        assert!(cs[0].started && !cs[1].started);
        let (r, ev) = e
            .schedule(c, 0.0, &[(a, Decision::Trim), (b, Decision::Cancel)])
            .unwrap();
        assert_eq!(r, SchedResult::Succeeded);
        assert!(ev.contains(&Event::Status {
            board: b,
            new: BoardStatus::Cancelled,
            old: BoardStatus::Scheduled
        }));
        e.update(1.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 5.0);
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 5.0);
        assert!(!e.busy());
    }

    #[test]
    fn compress_and_finish_speed_up() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 10.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        let b = e.new_board();
        e.add_transition(b, tr(x, 2, Spec::Linear { d: 1.0, to: 0.0 }))
            .unwrap();
        e.set_delay(b, 1.0).unwrap();
        let (r, _) = e.schedule(b, 1.0, &[(a, Decision::Compress)]).unwrap();
        assert_eq!(r, SchedResult::Deferred);
        e.update(1.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 5.5), "9 left in 1 s");
        e.update(2.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 10.0);
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 0.0);
        // Finish(0): at the end on the next update
        let c = e.new_board();
        e.add_transition(c, tr(x, 3, Spec::Linear { d: 10.0, to: 7.0 }))
            .unwrap();
        sched(&mut e, c, 3.0);
        e.update(4.0).unwrap();
        e.finish(c, 0.0).unwrap();
        e.update(4.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 7.0);
        assert!(!e.busy());
    }

    #[test]
    fn abandon_keeps_values() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        let ev = e.abandon(a);
        assert!(ev.contains(&Event::Status {
            board: a,
            new: BoardStatus::Truncated,
            old: BoardStatus::Playing
        }));
        assert!(ev.contains(&Event::Manager { busy: false }));
        e.update(5.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 5.0);
        assert_eq!(e.final_value(x).unwrap(), 5.0);
    }

    #[test]
    fn pause_holds_time() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        e.pause();
        let (ch, _) = e.update(5.0).unwrap();
        assert!(!ch);
        assert_eq!(e.var(x).unwrap().get(), 5.0);
        e.resume();
        e.update(5.5).unwrap();
        assert!(
            close(e.var(x).unwrap().get(), 7.5),
            "{}",
            e.var(x).unwrap().get()
        );
    }

    #[test]
    fn bounds_hold_and_modes() {
        let (mut e, x) = one(0.0);
        e.var_mut(x).unwrap().upper = 4.0;
        let y = e.new_var(1.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 1.0, to: 10.0 }))
            .unwrap();
        e.hold(a, y).unwrap();
        let k = e.add_key_offset(a, KEY_START, 3.0).unwrap();
        let z = e.new_var(0.0);
        e.add_transition_at(a, tr(z, 2, Spec::Instantaneous { to: 1.0 }), k, None)
            .unwrap();
        sched(&mut e, a, 0.0);
        assert_eq!(e.final_value(x).unwrap(), 4.0);
        e.update(1.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 4.0);
        assert_eq!(
            e.var(x).unwrap().board,
            None,
            "released after its transition"
        );
        assert_eq!(e.var(y).unwrap().board, Some(a), "held");
        e.update(3.0).unwrap();
        assert!(!e.busy());
        // edits of an active storyboard fail; disabled mode jumps to the end
        e.set_mode(Mode::Disabled);
        let b = e.new_board();
        e.add_transition(b, tr(x, 3, Spec::Linear { d: 100.0, to: 0.0 }))
            .unwrap();
        sched(&mut e, b, 3.0);
        assert_eq!(e.hold(b, y), Err(UI_E_STORYBOARD_ACTIVE));
        e.update(3.0).unwrap();
        assert_eq!(e.var(x).unwrap().get(), 0.0);
        assert!(!e.busy());
    }

    #[test]
    fn time_never_runs_back_and_shutdown() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        let (ch, _) = e.update(0.5).unwrap();
        assert!(!ch);
        assert_eq!(e.var(x).unwrap().get(), 5.0);
        let ev = e.shut_down();
        assert!(ev.contains(&Event::Manager { busy: false }));
        assert_eq!(e.update(2.0).map(|r| r.0), Err(UI_E_SHUTDOWN_CALLED));
        assert_eq!(
            e.schedule(a, 2.0, &[]).map(|r| r.0),
            Err(UI_E_SHUTDOWN_CALLED)
        );
    }

    #[test]
    fn non_finite_time_is_rejected() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        e.add_transition(a, tr(x, 1, Spec::Linear { d: 2.0, to: 10.0 }))
            .unwrap();
        for t in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(e.schedule(a, t, &[]).map(|r| r.0), Err(E_INVALIDARG));
            assert_eq!(e.update(t).map(|r| r.0), Err(E_INVALIDARG));
        }
        sched(&mut e, a, 0.0);
        e.update(1.0).unwrap();
        assert_eq!(e.update(f64::NAN).map(|r| r.0), Err(E_INVALIDARG));
        assert_eq!(e.last_time(), 1.0);
        assert_eq!(e.var(x).unwrap().get(), 5.0);
    }

    #[test]
    fn initial_value_override_and_reuse() {
        let (mut e, x) = one(0.0);
        let a = e.new_board();
        let mut t = tr(x, 1, Spec::Linear { d: 1.0, to: 10.0 });
        t.init_value = Some(6.0);
        e.add_transition(a, t).unwrap();
        assert_eq!(
            e.add_transition(a, tr(x, 1, Spec::Constant { d: 1.0 })),
            Err(UI_E_TRANSITION_ALREADY_USED)
        );
        sched(&mut e, a, 0.0);
        e.update(0.5).unwrap();
        assert!(close(e.var(x).unwrap().get(), 8.0));
    }

    #[test]
    fn time_map_and_loops() {
        let t = Timing {
            loops: vec![LoopT {
                a: 1.0,
                b: 2.0,
                plays: Some(3),
            }],
            map: TimeMap {
                anchor_abs: 0.0,
                anchor_local: 0.0,
                speed: 1.0,
                jump: false,
            },
        };
        assert_eq!(t.to_template(0.5), 0.5);
        assert_eq!(t.to_template(2.5), 1.5);
        assert_eq!(t.to_template(3.5), 1.5);
        assert_eq!(t.to_template(4.5), 2.5);
        assert_eq!(t.unroll_last(1.5), 3.5);
        assert_eq!(t.unroll_last(3.0), 5.0);
        assert_eq!(t.unroll_last(0.5), 0.5);
        let mut c = t.clone();
        c.conclude(2.5);
        assert_eq!(c.loops[0].plays, Some(2));
    }
}

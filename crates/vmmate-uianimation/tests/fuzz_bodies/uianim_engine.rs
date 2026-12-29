// The uianim_engine fuzz entry point, shared by fuzz_targets/uianim_engine.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds). The bytes are a sequence of the
// calls an application makes through the COM objects (crates/vmmate-uianimation/src/com.rs), with
// the COM layer's own argument checks applied first: variables with bounds and rounding,
// library transitions from any doubles (the library refuses invalid ones, Spec::valid) and
// interpolator transitions (finite durations and values, as com.rs's Custom filters them),
// storyboards with key frames, loops and holds, scheduling with the app's priority decisions,
// updates at any times, conclude, finish, abandon, pause, shutdown. A storyboard goes away only
// when it is not scheduled, and a variable only when no storyboard holds it (the COM objects'
// references).
use vmmate_uianimation::logic::*;

struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn f64(&mut self) -> Option<f64> {
        const PICK: [f64; 24] = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            2.5,
            -2.5,
            0.25,
            100.0,
            1e-12,
            1e-300,
            1e300,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            2147483647.5,
            -2147483648.5,
            4e9,
            0.1,
            3.0,
            1e18,
        ];
        let b = self.u8()?;
        if b < 0xf0 {
            return Some(PICK[usize::from(b) % PICK.len()]);
        }
        let s = self.0.get(..8)?;
        let v = f64::from_le_bytes(s.try_into().ok()?);
        self.0 = &self.0[8..];
        Some(v)
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> Option<T> {
        if v.is_empty() {
            return None;
        }
        Some(v[usize::from(self.u8()?) % v.len()])
    }
}

/// An app's IUIAnimationInterpolator behind the factory, as com.rs's Custom sees it: a
/// duration and values that are finite (or replaced: Custom filters the rest out).
struct Interp {
    d: Option<f64>,
    a: f64,
    b: f64,
    fin: Option<f64>,
}

struct InterpCurve {
    d: f64,
    a: f64,
    b: f64,
    fin: f64,
}

impl Def for Interp {
    fn known_duration(&self) -> Option<f64> {
        self.d.filter(|d| d.is_finite())
    }
    fn bind(&self, v0: f64, _vel0: f64, duration: Option<f64>) -> Box<dyn Curve> {
        let d = duration
            .or(self.d)
            .filter(|d| d.is_finite() && *d >= 0.0)
            .unwrap_or(0.0);
        let mut c = InterpCurve {
            d,
            a: self.a,
            b: v0 + self.b,
            fin: v0,
        };
        c.fin = self
            .fin
            .filter(|f| f.is_finite())
            .unwrap_or_else(|| c.value(d));
        Box::new(c)
    }
}

impl InterpCurve {
    fn at(&self, t: f64) -> Option<f64> {
        let v = self.b + self.a * t;
        v.is_finite().then_some(v)
    }
}

impl Curve for InterpCurve {
    fn duration(&self) -> f64 {
        self.d
    }
    fn value(&self, t: f64) -> f64 {
        if t >= self.d {
            return self.fin;
        }
        self.at(t.max(0.0)).unwrap_or(self.fin)
    }
    fn velocity(&self, _t: f64) -> f64 {
        if self.a.is_finite() { self.a } else { 0.0 }
    }
    fn final_value(&self) -> f64 {
        self.fin
    }
}

fn spec(b: &mut Bytes) -> Option<Spec> {
    let k = b.u8()? % 12;
    Some(match k {
        0 => Spec::Instantaneous { to: b.f64()? },
        1 => Spec::Constant { d: b.f64()? },
        2 => Spec::Discrete {
            delay: b.f64()?,
            to: b.f64()?,
            hold: b.f64()?,
        },
        3 => Spec::Linear {
            d: b.f64()?,
            to: b.f64()?,
        },
        4 => Spec::LinearFromSpeed {
            speed: b.f64()?,
            to: b.f64()?,
        },
        5 => Spec::SinusoidalFromVelocity {
            d: b.f64()?,
            period: b.f64()?,
        },
        6 => Spec::SinusoidalFromRange {
            d: b.f64()?,
            min: b.f64()?,
            max: b.f64()?,
            period: b.f64()?,
            decreasing: b.u8()? & 1 != 0,
        },
        7 => Spec::AccelerateDecelerate {
            d: b.f64()?,
            to: b.f64()?,
            accel: b.f64()?,
            decel: b.f64()?,
        },
        8 => Spec::Reversal { d: b.f64()? },
        9 => Spec::Cubic {
            d: b.f64()?,
            to: b.f64()?,
            vel: b.f64()?,
        },
        10 => Spec::SmoothStop {
            max_d: b.f64()?,
            to: b.f64()?,
        },
        _ => Spec::Parabolic {
            to: b.f64()?,
            vel: b.f64()?,
            accel: b.f64()?,
        },
    })
}

/// round() against the rounding modes worked out from floor and the fraction (halves away from
/// zero for Nearest, like f64::round), clamped to the i32 range; NaN gives 0.
fn check_round(v: f64) {
    for (mode, raw) in [
        (Rounding::Nearest, 0),
        (Rounding::Floor, 1),
        (Rounding::Ceiling, 2),
    ] {
        assert_eq!(Rounding::from_raw(raw), Some(mode));
        let want = if v.is_nan() {
            0.0
        } else {
            let f = v.floor();
            let x = match mode {
                Rounding::Floor => f,
                Rounding::Ceiling => {
                    if f == v {
                        f
                    } else {
                        f + 1.0
                    }
                }
                Rounding::Nearest => {
                    let frac = v - f;
                    if frac > 0.5 || (frac == 0.5 && v > 0.0) {
                        f + 1.0
                    } else {
                        f
                    }
                }
            };
            x.clamp(f64::from(i32::MIN), f64::from(i32::MAX))
        };
        assert_eq!(f64::from(round(v, mode)), want, "{mode:?} rounding of {v}");
    }
}

#[derive(Default)]
struct Model {
    vars: Vec<u32>,
    boards: Vec<u32>,
    /// variables each live storyboard holds a reference to
    uses: Vec<(u32, u32)>,
    tkeys: Vec<(u32, usize)>,
    next_tkey: usize,
}

fn check(e: &Engine, m: &Model) {
    for id in &m.vars {
        let v = e.var(*id).expect("a live variable vanished");
        for x in [v.get(), v.get_prev()] {
            if !x.is_nan() {
                assert!(
                    v.lower <= x && x <= v.upper,
                    "value {x} outside [{}, {}]",
                    v.lower,
                    v.upper
                );
            }
            check_round(x);
        }
    }
    for id in e.active_boards() {
        let b = e.board(*id).expect("an active storyboard does not exist");
        assert!(
            matches!(b.status, BoardStatus::Scheduled | BoardStatus::Playing),
            "active with status {:?}",
            b.status
        );
    }
    for id in &m.boards {
        let b = e.board(*id).expect("a live storyboard vanished");
        if matches!(b.status, BoardStatus::Scheduled | BoardStatus::Playing) {
            assert!(
                e.active_boards().contains(id),
                "{:?} but not active",
                b.status
            );
        }
    }
    assert_eq!(e.busy(), !e.active_boards().is_empty(), "busy out of step");
}

fn check_events(e: &Engine, ev: &[Event]) {
    for x in ev {
        match *x {
            Event::Status { new, old, .. } => {
                assert_ne!(new, old, "a status event without a change")
            }
            Event::Value { var, .. } | Event::Int { var, .. } => {
                assert!(
                    e.var(var).is_some(),
                    "an event for a variable that does not exist"
                )
            }
            _ => {}
        }
    }
}

pub fn run(data: &[u8]) {
    let mut b = Bytes(data);
    let mut e = Engine::default();
    let mut m = Model::default();
    let mut now = 0f64;
    for _ in 0..256 {
        let Some(op) = b.u8() else { break };
        let board = b.pick(&m.boards);
        let var = b.pick(&m.vars);
        match op % 24 {
            0 => {
                let Some(v) = b.f64() else { break };
                m.vars.push(e.new_var(v));
            }
            1 => {
                if let Some(v) = var
                    && !m.uses.iter().any(|(_, x)| *x == v)
                {
                    e.remove_var(v);
                    m.vars.retain(|x| *x != v);
                }
            }
            2 | 3 => {
                // SetLowerBound / SetUpperBound with com.rs's checks
                let (Some(v), Some(x)) = (var, b.f64()) else {
                    continue;
                };
                let w = e.var_mut(v).unwrap();
                if x.is_nan() {
                    continue;
                }
                if op % 24 == 2 && x <= w.upper {
                    w.lower = x;
                } else if op % 24 == 3 && x >= w.lower {
                    w.upper = x;
                }
            }
            4 => {
                let (Some(v), Some(r)) = (var, b.u8()) else {
                    continue;
                };
                if let Some(r) = Rounding::from_raw(i32::from(r % 4)) {
                    e.var_mut(v).unwrap().rounding = r;
                }
            }
            5 => m.boards.push(e.new_board()),
            6..=8 => {
                let (Some(bd), Some(v)) = (board, var) else {
                    continue;
                };
                let def: Box<dyn Def> = if op % 24 == 8 {
                    let (Some(d), Some(a), Some(c), Some(f)) = (b.f64(), b.f64(), b.f64(), b.f64())
                    else {
                        break;
                    };
                    Box::new(Interp {
                        d: Some(d).filter(|d| d.is_finite() && *d >= 0.0),
                        a,
                        b: c,
                        fin: Some(f),
                    })
                } else {
                    let Some(s) = spec(&mut b) else { break };
                    if !s.valid() {
                        continue;
                    }
                    Box::new(s)
                };
                let reuse = b.u8().unwrap_or(0);
                let tkey = if reuse & 0x80 != 0 && !m.tkeys.is_empty() {
                    m.tkeys[usize::from(reuse) % m.tkeys.len()].1
                } else {
                    m.next_tkey += 1;
                    m.next_tkey
                };
                let iv = (reuse & 1 != 0)
                    .then(|| b.f64())
                    .flatten()
                    .filter(|x| x.is_finite());
                let ivel = (reuse & 2 != 0)
                    .then(|| b.f64())
                    .flatten()
                    .filter(|x| x.is_finite());
                let t = NewTransition {
                    var: v,
                    tkey,
                    def,
                    init_value: iv,
                    init_velocity: ivel,
                };
                let r = if reuse & 4 != 0 {
                    let start = usize::from(b.u8().unwrap_or(0) % 8);
                    let end = b.u8().unwrap_or(0);
                    let end = (end & 8 != 0).then_some(usize::from(end % 8));
                    e.add_transition_at(bd, t, start, end)
                } else {
                    e.add_transition(bd, t)
                };
                if r.is_ok() {
                    m.uses.push((bd, v));
                    m.tkeys.push((bd, tkey));
                }
            }
            9 => {
                let (Some(bd), Some(base), Some(off)) = (board, b.u8(), b.f64()) else {
                    continue;
                };
                let _ = e.add_key_offset(bd, usize::from(base % 8), off);
            }
            10 => {
                let (Some(bd), Some(t)) = (board, b.pick(&m.tkeys)) else {
                    continue;
                };
                let _ = e.add_key_after(bd, t.1);
            }
            11 => {
                let (Some(bd), Some(a), Some(z), Some(c)) = (board, b.u8(), b.u8(), b.u8()) else {
                    continue;
                };
                let count = match c % 4 {
                    0 => REPEAT_INDEFINITELY,
                    1 => i32::from(c >> 2),
                    2 => i32::MAX,
                    _ => -2 - i32::from(c >> 2),
                };
                let _ = e.repeat(bd, usize::from(a % 8), usize::from(z % 8), count);
            }
            12 => {
                let (Some(bd), Some(v)) = (board, var) else {
                    continue;
                };
                if e.hold(bd, v).is_ok() {
                    m.uses.push((bd, v));
                }
            }
            13 => {
                let (Some(bd), Some(d)) = (board, b.f64()) else {
                    continue;
                };
                let _ = e.set_delay(bd, d);
            }
            14 => {
                // Schedule: the app's comparisons decide each conflict
                let Some(bd) = board else { continue };
                let Some(dt) = b.f64() else { break };
                let at = now
                    + if dt.is_finite() {
                        dt.abs().min(1e6)
                    } else {
                        0.0
                    };
                let conflicts = e.conflicts(bd, at);
                let mut decisions = vec![];
                for c in &conflicts {
                    assert!(e.active_boards().contains(&c.board));
                    let d = [
                        Decision::None,
                        Decision::Cancel,
                        Decision::Trim,
                        Decision::Conclude,
                        Decision::Compress,
                    ][usize::from(b.u8().unwrap_or(0)) % 5];
                    decisions.push((c.board, d));
                }
                let was_active = e.active_boards().contains(&bd);
                match e.schedule(bd, at, &decisions) {
                    Ok((res, ev)) => {
                        check_events(&e, &ev);
                        let st = e.board(bd).unwrap().status;
                        match res {
                            SchedResult::AlreadyScheduled => assert!(was_active),
                            SchedResult::Succeeded | SchedResult::Deferred => {
                                assert_eq!(st, BoardStatus::Scheduled);
                                assert!(e.active_boards().contains(&bd));
                            }
                            SchedResult::InsufficientPriority => {
                                assert_eq!(st, BoardStatus::InsufficientPriority)
                            }
                            SchedResult::UnexpectedFailure => panic!("unexpected failure"),
                        }
                    }
                    Err(_) => assert!(!e.active_boards().contains(&bd) || was_active),
                }
            }
            15 => {
                let Some(dt) = b.f64() else { break };
                let t = if dt.is_finite() && dt.abs() < 1e7 {
                    now + dt
                } else {
                    dt
                };
                let last = e.last_time();
                match e.update(t) {
                    Ok((_, ev)) => {
                        assert!(t.is_finite());
                        check_events(&e, &ev);
                        assert_eq!(e.last_time(), t.max(last));
                        now = e.last_time();
                    }
                    Err(hr) => assert!(
                        !t.is_finite() || e.shutdown,
                        "update({t}) failed with {hr:#x}"
                    ),
                }
            }
            16 => {
                let Some(bd) = board else { continue };
                let _ = e.conclude(bd);
            }
            17 => {
                let (Some(bd), Some(d)) = (board, b.f64()) else {
                    continue;
                };
                let _ = e.finish(bd, d);
            }
            18 => {
                let Some(bd) = board else { continue };
                let was = e.active_boards().contains(&bd);
                let ev = e.abandon(bd);
                check_events(&e, &ev);
                assert!(!e.active_boards().contains(&bd));
                if was {
                    let st = e.board(bd).unwrap().status;
                    assert!(matches!(
                        st,
                        BoardStatus::Cancelled | BoardStatus::Truncated
                    ));
                }
            }
            19 => {
                let Some(d) = b.f64() else { break };
                if b.u8().unwrap_or(0) & 1 == 0 {
                    let _ = e.finish_all(d);
                } else {
                    let ev = e.abandon_all();
                    check_events(&e, &ev);
                    assert!(e.active_boards().is_empty());
                }
            }
            20 => {
                if e.paused() {
                    e.resume();
                    assert!(!e.paused());
                } else {
                    e.pause();
                    assert!(e.paused());
                }
            }
            21 => {
                if let Some(bd) = board
                    && let Ok(t) = e.elapsed(bd)
                {
                    assert!(t >= 0.0 || t.is_nan());
                }
                if let Some(v) = var
                    && let Ok(f) = e.final_value(v)
                {
                    let x = e.var(v).unwrap();
                    if !f.is_nan() {
                        assert!(
                            x.lower <= f && f <= x.upper,
                            "final value {f} outside the bounds"
                        );
                    }
                }
            }
            22 => {
                // the storyboard object released: only when the manager holds no reference
                let Some(bd) = board else { continue };
                if !e.active_boards().contains(&bd) {
                    e.remove_board(bd);
                    m.boards.retain(|x| *x != bd);
                    m.uses.retain(|(x, _)| *x != bd);
                    m.tkeys.retain(|(x, _)| *x != bd);
                }
            }
            _ => match b.u8().unwrap_or(0) % 4 {
                0 => {
                    let ev = e.shut_down();
                    check_events(&e, &ev);
                    assert!(e.active_boards().is_empty() && e.shutdown);
                }
                1 => {
                    if let Some(md) = Mode::from_raw(i32::from(b.u8().unwrap_or(0) % 4)) {
                        e.set_mode(md);
                    }
                }
                2 => {
                    let Some(d) = b.f64() else { break };
                    if d.is_finite() && (d >= 0.0 || d == SECONDS_EVENTUALLY) {
                        e.set_default_delay(d);
                    }
                }
                _ => {
                    // a library curve straight from any doubles: no panic at any time
                    let (Some(s), Some(v0), Some(vel0), Some(t)) =
                        (spec(&mut b), b.f64(), b.f64(), b.f64())
                    else {
                        break;
                    };
                    let c = s.curve(v0, vel0);
                    for x in [0.0, t, c.duration(), c.duration() * 0.5, f64::INFINITY] {
                        let _ = (c.value(x), c.velocity(x));
                    }
                    let _ = (s.known_duration(), c.final_value());
                }
            },
        }
        check(&e, &m);
    }
}

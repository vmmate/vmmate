//! Does the client work after its start: the launchers suite's frame classifier
//! (scripts/launchers.py classify, the same thresholds) and a judge fed one observation per
//! tick: its window (title, size, what its frame shows), whether it still runs, and its crashes.

use crate::store::{Spec, StartKind};
use serde::{Deserialize, Serialize};

/// What a window's pixels show.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Frame {
    Rendered,
    Black,
    White,
    Blank,
    /// The window's frame and toolbars draw, its middle (a web view) is one colour.
    ContentBlack,
    ContentWhite,
    ContentBlank,
}

impl Frame {
    pub fn word(self) -> &'static str {
        match self {
            Frame::Rendered => "renders",
            Frame::Black | Frame::ContentBlack => "black",
            Frame::White | Frame::ContentWhite => "white",
            Frame::Blank | Frame::ContentBlank => "empty",
        }
    }
}

fn lum(r: u8, g: u8, b: u8) -> u32 {
    (299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b)) / 1000
}

fn key(p: &[u8]) -> u16 {
    (u16::from(p[0] >> 4) << 8) | (u16::from(p[1] >> 4) << 4) | u16::from(p[2] >> 4)
}

/// The share of the most common colour among `keys` (4 bits per channel).
fn dominant(keys: &[u16]) -> f64 {
    if keys.is_empty() {
        return 1.0;
    }
    let mut counts = vec![0u32; 4096];
    for k in keys {
        counts[usize::from(*k)] += 1;
    }
    f64::from(counts.iter().copied().max().unwrap_or(0)) / keys.len() as f64
}

/// What an RGB frame (3 bytes per pixel, rows top to bottom) shows: launchers.py's classify.
/// None when the buffer is smaller than its size says.
pub fn classify(w: u32, h: u32, rgb: &[u8]) -> Option<Frame> {
    let (w, h) = (w as usize, h as usize);
    let n = w.checked_mul(h)?;
    if n == 0 || rgb.len() < n.checked_mul(3)? {
        return None;
    }
    let step = (n / 16384).max(1);
    let mut keys = Vec::with_capacity(n / step + 1);
    let mut total_lum: u64 = 0;
    for i in (0..n).step_by(step) {
        let p = &rgb[i * 3..i * 3 + 3];
        keys.push(key(p));
        total_lum += u64::from(lum(p[0], p[1], p[2]));
    }
    let (mut edges, mut tot_e) = (0u32, 0u32);
    for y in (0..h).step_by((h / 64).max(1)) {
        let row = &rgb[y * w * 3..(y + 1) * w * 3];
        for x in (0..w.saturating_sub(1)).step_by((w / 256).max(1)) {
            tot_e += 1;
            if row[x * 3..x * 3 + 3] != row[x * 3 + 3..x * 3 + 6] {
                edges += 1;
            }
        }
    }
    let dom = dominant(&keys);
    let mean = total_lum as f64 / keys.len() as f64;
    let det = if tot_e == 0 {
        0.0
    } else {
        f64::from(edges) / f64::from(tot_e)
    };
    let shade = |m: f64, black, white, blank| {
        if m < 40.0 {
            black
        } else if m > 215.0 {
            white
        } else {
            blank
        }
    };
    if dom >= 0.985 || (dom >= 0.95 && det < 0.002) {
        return Some(shade(mean, Frame::Black, Frame::White, Frame::Blank));
    }
    // a drawn frame around an empty middle (main-window sizes only: a splash may be plain inside)
    if w >= 600 && h >= 400 {
        let mut ck = vec![];
        let mut cl: u64 = 0;
        for y in (h / 4..3 * h / 4).step_by((h / 64).max(1)) {
            for x in (w / 5..4 * w / 5).step_by((w / 128).max(1)) {
                let p = &rgb[(y * w + x) * 3..(y * w + x) * 3 + 3];
                ck.push(key(p));
                cl += u64::from(lum(p[0], p[1], p[2]));
            }
        }
        if !ck.is_empty() && dominant(&ck) >= 0.995 {
            let m = cl as f64 / ck.len() as f64;
            return Some(shade(
                m,
                Frame::ContentBlack,
                Frame::ContentWhite,
                Frame::ContentBlank,
            ));
        }
    }
    Some(Frame::Rendered)
}

/// One window of the environment at a tick.
#[derive(Clone, Debug, Default)]
pub struct WindowObs {
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub visible: bool,
    /// What its frame shows, when the controller could capture it.
    pub frame: Option<Frame>,
}

/// One tick's look at the environment.
#[derive(Clone, Debug, Default)]
pub struct Obs {
    /// Milliseconds since the check began.
    pub at_ms: u64,
    /// The launched client (or what it handed off to) still runs.
    pub running: bool,
    pub windows: Vec<WindowObs>,
    /// Crash reports of the client's own programs (its exes) since the start; a game's or a
    /// helper's crash is not the client's.
    pub crashes: u32,
}

/// Why the client does not work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Broken {
    /// No main or sign-in window in time; `exited`: the client was gone before that.
    NoWindow {
        waited_s: u64,
        exited: bool,
    },
    CrashLoop {
        crashes: u32,
    },
    /// Its window stayed one colour (a black CEF window).
    Blank {
        frame: Frame,
        title: String,
        for_s: u64,
    },
}

impl Broken {
    /// The words after "and now": what the person sees.
    pub fn says(&self) -> String {
        match self {
            Broken::NoWindow { exited: true, .. } => "closes before its window opens".into(),
            Broken::NoWindow { .. } => "its window does not open".into(),
            Broken::CrashLoop { .. } => "keeps crashing".into(),
            Broken::Blank { frame, .. } => format!("its window stays {}", frame.word()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Healthy {
        title: String,
        after_s: u64,
    },
    Broken(Broken),
    /// The start cannot be judged (a game's window in front, a start that shows no window):
    /// nothing is recorded and nothing is rolled back.
    NoVerdict {
        reason: String,
    },
}

/// Crash reports in one check that make it a crash loop.
pub const CRASH_LOOP: u32 = 3;
/// A matching window this long one colour is broken (CEF draws its first page in seconds; the
/// launchers suite settles 20 s and shoots twice 10 s apart).
pub const BLANK_S: u64 = 45;
/// Rendered looks in a row that make it healthy.
pub const GOOD_LOOKS: u32 = 2;
/// The client gone, no window anywhere, this long: it closed.
pub const GONE_S: u64 = 20;
/// Milliseconds between looks.
pub const TICK_MS: u64 = 3000;

/// The judge of one start. It looks only at the client's own windows (by title and size). A
/// game's window anywhere in the check, a game start or a silent start make a one-colour window
/// and a missing window no verdict: a game's loading screen and a client
/// kept in the tray are not a broken update. A silent start that never shows the client's
/// window is no verdict either, never healthy: "works" needs a rendered window. Only a crash loop of the client's own exes stays
/// broken in every kind of start.
#[derive(Clone, Debug)]
pub struct Judge {
    spec: &'static Spec,
    kind: StartKind,
    good: u32,
    blank_since: Option<u64>,
    gone_since: Option<u64>,
    /// A large window that is not the client's showed during the check (a game ran).
    game_seen: bool,
    verdict: Option<Verdict>,
}

impl Judge {
    pub fn new(spec: &'static Spec, kind: StartKind) -> Self {
        Judge {
            spec,
            kind,
            good: 0,
            blank_since: None,
            gone_since: None,
            game_seen: kind == StartKind::Game,
            verdict: None,
        }
    }

    pub fn verdict(&self) -> Option<&Verdict> {
        self.verdict.as_ref()
    }

    fn large(&self, w: &WindowObs) -> bool {
        let (mw, mh) = self.spec.min_size;
        w.visible && w.width >= mw && w.height >= mh
    }

    /// Whether a window is one the judge looks at (its frame is the one to capture): the
    /// client's own, never a game's.
    pub fn counts(&self, w: &WindowObs) -> bool {
        self.large(w) && self.spec.shows(&w.title)
    }

    /// Whether a one-colour or missing window can be a broken client in this start.
    fn strict(&self) -> bool {
        self.kind == StartKind::Client && !self.game_seen
    }

    fn decide(&mut self, v: Verdict) -> Option<&Verdict> {
        self.verdict = Some(v);
        self.verdict.as_ref()
    }

    /// Takes one look; the verdict once there is one (then the same verdict for every later look).
    pub fn observe(&mut self, o: &Obs) -> Option<&Verdict> {
        if self.verdict.is_some() {
            return self.verdict.as_ref();
        }
        let at_s = o.at_ms / 1000;
        if o.crashes >= CRASH_LOOP {
            return self.decide(Verdict::Broken(Broken::CrashLoop { crashes: o.crashes }));
        }
        if o.windows
            .iter()
            .any(|w| self.large(w) && !self.spec.shows(&w.title))
        {
            self.game_seen = true;
        }
        let best = o
            .windows
            .iter()
            .filter(|w| self.counts(w))
            .max_by_key(|w| u64::from(w.width) * u64::from(w.height));
        if let Some(w) = best {
            self.gone_since = None;
            match w.frame {
                None | Some(Frame::Rendered) => {
                    self.good += 1;
                    self.blank_since = None;
                }
                Some(f) => {
                    self.good = 0;
                    if !self.strict() {
                        self.blank_since = None;
                    } else {
                        let since = *self.blank_since.get_or_insert(o.at_ms);
                        if o.at_ms - since >= BLANK_S * 1000 {
                            return self.decide(Verdict::Broken(Broken::Blank {
                                frame: f,
                                title: w.title.clone(),
                                for_s: (o.at_ms - since) / 1000,
                            }));
                        }
                    }
                }
            }
            if self.good >= GOOD_LOOKS {
                let title = w.title.clone();
                return self.decide(Verdict::Healthy {
                    title,
                    after_s: at_s,
                });
            }
            return None;
        }
        self.good = 0;
        self.blank_since = None;
        if !o.running && !o.windows.iter().any(|w| w.visible) {
            let since = *self.gone_since.get_or_insert(o.at_ms);
            if o.at_ms - since >= GONE_S * 1000 {
                return if self.strict() {
                    self.decide(Verdict::Broken(Broken::NoWindow {
                        waited_s: at_s,
                        exited: true,
                    }))
                } else {
                    self.decide(Verdict::NoVerdict {
                        reason: "the client closed without a window of its own".into(),
                    })
                };
            }
        } else {
            self.gone_since = None;
        }
        if at_s >= self.spec.ready_s {
            return match self.kind {
                _ if self.strict() => self.decide(Verdict::Broken(Broken::NoWindow {
                    waited_s: at_s,
                    exited: false,
                })),
                _ => self.decide(Verdict::NoVerdict {
                    reason: "a game's window was in front, or the start shows none".into(),
                }),
            };
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Store, spec};

    fn solid(w: u32, h: u32, c: [u8; 3]) -> Vec<u8> {
        (0..w * h).flat_map(|_| c).collect()
    }

    /// A UI-like frame: bands of colours and text-like noise.
    fn busy(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let n = (x.wrapping_mul(31) ^ y.wrapping_mul(17)) % 251;
                v.extend([(n as u8), ((x % 97) as u8) * 2, ((y % 89) as u8) * 2]);
            }
        }
        v
    }

    /// A frame drawn around a black middle (Steam's store page, content_black).
    fn framed(w: u32, h: u32) -> Vec<u8> {
        let mut v = busy(w, h);
        for y in h / 6..5 * h / 6 {
            for x in w / 8..7 * w / 8 {
                let i = ((y * w + x) * 3) as usize;
                v[i..i + 3].copy_from_slice(&[2, 2, 2]);
            }
        }
        v
    }

    #[test]
    fn the_classifier_agrees_with_launchers_py() {
        assert_eq!(
            classify(64, 48, &solid(64, 48, [0, 0, 0])),
            Some(Frame::Black)
        );
        assert_eq!(
            classify(64, 48, &solid(64, 48, [255, 255, 255])),
            Some(Frame::White)
        );
        assert_eq!(
            classify(64, 48, &solid(64, 48, [45, 45, 45])),
            Some(Frame::Blank)
        );
        assert_eq!(classify(800, 600, &busy(800, 600)), Some(Frame::Rendered));
        assert_eq!(
            classify(800, 600, &framed(800, 600)),
            Some(Frame::ContentBlack)
        );
        // small windows are never content_*: a splash may be plain inside
        assert_eq!(classify(300, 200, &framed(300, 200)), Some(Frame::Rendered));
        // Epic's dark UI with text is not black
        let mut dark = solid(800, 600, [18, 18, 18]);
        for y in 0..600u32 {
            for x in 0..800u32 {
                if (x * 7 + y * 3) % 11 == 0 {
                    let i = ((y * 800 + x) * 3) as usize;
                    dark[i..i + 3].copy_from_slice(&[230, 230, 230]);
                }
            }
        }
        assert_eq!(classify(800, 600, &dark), Some(Frame::Rendered));
        assert_eq!(classify(10, 10, &[0; 10]), None);
        assert_eq!(classify(0, 10, &[]), None);
        assert_eq!(classify(u32::MAX, u32::MAX, &[]), None);
    }

    fn win(title: &str, w: u32, h: u32, f: Option<Frame>) -> WindowObs {
        WindowObs {
            title: title.into(),
            width: w,
            height: h,
            visible: true,
            frame: f,
        }
    }

    fn obs(at_s: u64, running: bool, windows: Vec<WindowObs>) -> Obs {
        Obs {
            at_ms: at_s * 1000,
            running,
            windows,
            crashes: 0,
        }
    }

    #[test]
    fn a_rendered_main_window_twice_is_healthy_and_the_updater_window_does_not_count() {
        let mut j = Judge::new(spec(Store::Steam), StartKind::Client);
        // Steam's small update window, then its sign-in window
        assert!(
            j.observe(&obs(
                3,
                true,
                vec![win("Steam", 380, 120, Some(Frame::Rendered))]
            ))
            .is_none()
        );
        assert!(
            j.observe(&obs(
                6,
                true,
                vec![win("Sign in to Steam", 705, 440, Some(Frame::Rendered))]
            ))
            .is_none()
        );
        let v = j.observe(&obs(
            9,
            true,
            vec![win("Sign in to Steam", 705, 440, Some(Frame::Rendered))],
        ));
        assert_eq!(
            v,
            Some(&Verdict::Healthy {
                title: "Sign in to Steam".into(),
                after_s: 9
            })
        );
        // decided: later looks change nothing
        assert!(matches!(
            j.observe(&obs(12, false, vec![])),
            Some(Verdict::Healthy { .. })
        ));
    }

    #[test]
    fn a_black_cef_window_for_45_s_is_broken() {
        let mut j = Judge::new(spec(Store::Steam), StartKind::Client);
        for t in (3..48).step_by(3) {
            assert!(
                j.observe(&obs(
                    t,
                    true,
                    vec![win("Steam", 1280, 800, Some(Frame::ContentBlack))]
                ))
                .is_none(),
                "at {t}"
            );
        }
        let v = j.observe(&obs(
            48,
            true,
            vec![win("Steam", 1280, 800, Some(Frame::ContentBlack))],
        ));
        match v {
            Some(Verdict::Broken(b @ Broken::Blank { for_s, .. })) => {
                assert_eq!(*for_s, 45);
                assert_eq!(b.says(), "its window stays black");
            }
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn a_window_that_recovers_from_black_is_healthy() {
        let mut j = Judge::new(spec(Store::Epic), StartKind::Client);
        let t = "Epic Games Launcher";
        assert!(
            j.observe(&obs(3, true, vec![win(t, 1000, 600, Some(Frame::Black))]))
                .is_none()
        );
        assert!(
            j.observe(&obs(30, true, vec![win(t, 1000, 600, Some(Frame::Black))]))
                .is_none()
        );
        assert!(
            j.observe(&obs(
                33,
                true,
                vec![win(t, 1000, 600, Some(Frame::Rendered))]
            ))
            .is_none()
        );
        assert!(matches!(
            j.observe(&obs(
                36,
                true,
                vec![win(t, 1000, 600, Some(Frame::Rendered))]
            )),
            Some(Verdict::Healthy { .. })
        ));
    }

    #[test]
    fn no_window_in_time_closed_early_and_crash_loops() {
        let mut j = Judge::new(spec(Store::Battlenet), StartKind::Client);
        assert!(j.observe(&obs(100, true, vec![])).is_none());
        assert_eq!(
            j.observe(&obs(180, true, vec![])),
            Some(&Verdict::Broken(Broken::NoWindow {
                waited_s: 180,
                exited: false
            }))
        );
        let mut j = Judge::new(spec(Store::Battlenet), StartKind::Client);
        assert!(j.observe(&obs(5, false, vec![])).is_none());
        // a restart (Steam's exit 42) comes back within the grace
        assert!(j.observe(&obs(15, true, vec![])).is_none());
        assert!(j.observe(&obs(20, false, vec![])).is_none());
        let v = j.observe(&obs(40, false, vec![])).cloned();
        assert_eq!(
            v,
            Some(Verdict::Broken(Broken::NoWindow {
                waited_s: 40,
                exited: true
            }))
        );
        let mut j = Judge::new(spec(Store::Gog), StartKind::Client);
        let mut o = obs(9, true, vec![]);
        o.crashes = 3;
        assert_eq!(
            j.observe(&o),
            Some(&Verdict::Broken(Broken::CrashLoop { crashes: 3 }))
        );
    }

    #[test]
    fn games_and_silent_starts_are_never_broken_by_a_window() {
        // A game's black loading screen in a game start is not the client's
        let mut j = Judge::new(spec(Store::Steam), StartKind::Game);
        for t in (3..300).step_by(3) {
            assert!(
                j.observe(&obs(
                    t,
                    true,
                    vec![win("Spacewar", 1280, 720, Some(Frame::Black))]
                ))
                .is_none(),
                "at {t}"
            );
        }
        assert!(matches!(
            j.observe(&obs(
                300,
                true,
                vec![win("Spacewar", 1280, 720, Some(Frame::Black))]
            )),
            Some(Verdict::NoVerdict { .. })
        ));
        // ... and the client's own window rendering still says it works
        let mut j = Judge::new(spec(Store::Steam), StartKind::Game);
        j.observe(&obs(
            3,
            true,
            vec![win("Steam", 1280, 800, Some(Frame::Rendered))],
        ));
        assert!(matches!(
            j.observe(&obs(6, true, vec![win("Steam", 1280, 800, None)])),
            Some(Verdict::Healthy { .. })
        ));
        // a client start where the person opens a game: Steam's window behind it stays dark
        let mut j = Judge::new(spec(Store::Steam), StartKind::Client);
        let both = || {
            vec![
                win("Steam", 1280, 800, Some(Frame::ContentBlack)),
                win("Portal 2", 1920, 1080, None),
            ]
        };
        for t in (3..=120).step_by(3) {
            assert!(j.observe(&obs(t, true, both())).is_none(), "at {t}");
        }
        // a silent start: no window at all and no crash is no verdict, never healthy
        let mut j = Judge::new(spec(Store::Steam), StartKind::Silent);
        assert!(j.observe(&obs(100, true, vec![])).is_none());
        assert!(matches!(
            j.observe(&obs(300, true, vec![])),
            Some(Verdict::NoVerdict { .. })
        ));
        // ... and healthy only on the client's rendered window, as any start
        let mut j = Judge::new(spec(Store::Steam), StartKind::Silent);
        j.observe(&obs(
            3,
            true,
            vec![win("Steam", 1280, 800, Some(Frame::Rendered))],
        ));
        assert!(matches!(
            j.observe(&obs(
                6,
                true,
                vec![win("Steam", 1280, 800, Some(Frame::Rendered))]
            )),
            Some(Verdict::Healthy { .. })
        ));
        // ... unless the client's own exes crash
        let mut j = Judge::new(spec(Store::Steam), StartKind::Silent);
        let mut o = obs(30, true, vec![]);
        o.crashes = CRASH_LOOP;
        assert!(matches!(
            j.observe(&o),
            Some(Verdict::Broken(Broken::CrashLoop { .. }))
        ));
        // a game's window never counts as the client's in a client start
        let mut j = Judge::new(spec(Store::Steam), StartKind::Client);
        assert!(
            j.observe(&obs(3, true, vec![win("Spacewar", 1280, 720, None)]))
                .is_none()
        );
        assert!(
            j.observe(&obs(6, true, vec![win("Spacewar", 1280, 720, None)]))
                .is_none()
        );
        // hidden windows never count
        let mut j = Judge::new(spec(Store::Steam), StartKind::Client);
        let mut w = win("Steam", 1280, 800, Some(Frame::Rendered));
        w.visible = false;
        assert!(j.observe(&obs(3, true, vec![w.clone()])).is_none());
        assert!(j.observe(&obs(6, true, vec![w])).is_none());
    }
}

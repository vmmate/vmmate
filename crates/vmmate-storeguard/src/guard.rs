//! The guard's decisions, one client in one environment: when to take the snapshot, what a
//! verdict after a start means (a self-update that broke the client, or not), and what a rollback
//! and a pin leave on record. Pure: the controller reads the files, takes the snapshot and acts.

use crate::fingerprint::Fingerprint;
use crate::health::{Broken, Verdict};
use crate::store::{PinKind, Spec, Store};
use serde::{Deserialize, Serialize};

/// `VMMATE_STORE_GUARD`: unset, empty, `0` or `off`: off. `1`, `on` or `ask`: snapshot, judge,
/// and ask the person before a rollback. `auto` is `ask` too until the health check's false
/// positives are proven fixed on the Mac; only [AUTO_UNPROVEN] rolls back at
/// once and tells the person, for that Mac check.
pub const SWITCH: &str = "VMMATE_STORE_GUARD";
/// The switch value that turns on automatic rollback before it is proven on the Mac.
pub const AUTO_UNPROVEN: &str = "auto-unproven";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Off,
    Ask,
    Auto,
}

impl Mode {
    /// The switch's value; anything else is off (a typo never rolls anything back).
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("1" | "ask" | "on" | "auto") => Mode::Ask,
            Some(AUTO_UNPROVEN) => Mode::Auto,
            _ => Mode::Off,
        }
    }
}

/// State version written now.
pub const STATE_V: u32 = 1;
/// A pin lasts this long: long enough for a vmmate with the fix, short enough that Steam's
/// servers still accept the pinned client.
pub const PIN_DAYS: u64 = 14;
/// Rollbacks of one bad version in a day after which the guard stops (the client insists).
pub const MAX_ROLLBACKS_A_DAY: usize = 3;
const BAD_KEEP: usize = 8;
const EVENTS_KEEP: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapRef {
    pub id: String,
    /// The client the snapshot holds.
    pub fp: Fingerprint,
    pub at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub kind: PinKind,
    pub at: u64,
    pub until: u64,
    /// The version kept.
    pub version: String,
}

/// A client version that broke.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bad {
    pub fp: Fingerprint,
    pub at: u64,
    pub why: Broken,
    /// When it was rolled back (the person agreed, or auto).
    #[serde(default)]
    pub rollbacks: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub at: u64,
    pub what: String,
}

/// What the guard keeps for one client in one environment.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub v: u32,
    #[serde(default)]
    pub store: Option<Store>,
    /// The client's root, drive_c-relative components.
    #[serde(default)]
    pub root: Vec<String>,
    /// The newest client seen working.
    #[serde(default)]
    pub good: Option<Fingerprint>,
    #[serde(default)]
    pub good_at: u64,
    /// The rollback point: a snapshot that holds `good`.
    #[serde(default)]
    pub snapshot: Option<SnapRef>,
    #[serde(default)]
    pub pin: Option<Pin>,
    #[serde(default)]
    pub bad: Vec<Bad>,
    /// The broken version the person chose to keep: not asked about again.
    #[serde(default)]
    pub declined: Option<Fingerprint>,
    #[serde(default)]
    pub events: Vec<Event>,
    /// A rollback cut short: finished before anything else (restore::finish).
    #[serde(default)]
    pub journal: Option<crate::restore::Journal>,
}

impl State {
    pub fn new(store: Store, root: &[String]) -> Self {
        State {
            v: STATE_V,
            store: Some(store),
            root: root.to_vec(),
            ..State::default()
        }
    }

    pub fn note(&mut self, at: u64, what: impl Into<String>) {
        self.events.push(Event {
            at,
            what: what.into(),
        });
        let n = self.events.len();
        if n > EVENTS_KEEP {
            self.events.drain(..n - EVENTS_KEEP);
        }
    }

    fn bad_mut(&mut self, fp: &Fingerprint) -> Option<&mut Bad> {
        self.bad.iter_mut().find(|b| b.fp.same(fp))
    }
}

/// What to do before a guarded start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Start {
    /// Take a snapshot with this reason first.
    pub snapshot: Option<String>,
    /// The pin expired: remove it, so the client may update (and be judged).
    pub unpin: bool,
}

/// Before a start: `now` is the client's fingerprint, `snapshot_exists` whether the recorded
/// snapshot is still there (rotation may have removed it).
pub fn plan_start(
    st: &State,
    spec: &Spec,
    now: &Fingerprint,
    snapshot_exists: bool,
    t: u64,
) -> Start {
    let unpin = st.pin.as_ref().is_some_and(|p| p.until <= t);
    let held = st
        .snapshot
        .as_ref()
        .is_some_and(|s| snapshot_exists && s.fp.same(now));
    let good = st.good.as_ref().is_some_and(|g| g.same(now));
    let snapshot = (!now.is_empty() && good && !held).then(|| {
        format!(
            "store guard: {} {} before its next self-update",
            spec.name,
            now.label()
        )
    });
    Start { snapshot, unpin }
}

/// The snapshot was taken.
pub fn snapshot_taken(st: &mut State, id: &str, fp: &Fingerprint, t: u64) {
    st.snapshot = Some(SnapRef {
        id: id.to_string(),
        fp: fp.clone(),
        at: t,
    });
    st.note(t, format!("snapshot {id} holds {}", fp.label()));
}

/// Why the guard does not roll back a broken client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unprotected {
    /// The client was never seen working here.
    NoGood,
    /// It is the version that worked before: not an update (the guard does not touch it).
    NotAnUpdate,
    /// No snapshot of the working version (rotated away, or the update came before one).
    NoSnapshot,
    /// The person chose to keep this version.
    Declined,
    /// Rolled back MAX_ROLLBACKS_A_DAY times today: the client insists on updating.
    GaveUp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Works. `updated_from`: it updated itself since the last good start (and that is fine).
    Fine {
        updated_from: Option<String>,
    },
    /// Broke after a self-update: roll back to `snapshot` (at once when `auto`, else ask).
    Rollback {
        auto: bool,
        snapshot: String,
        bad: String,
        good: String,
        why: Broken,
    },
    Unprotected {
        reason: Unprotected,
        why: Broken,
    },
    /// The check could not tell (a game in front, a silent start): nothing recorded.
    NoVerdict,
}

/// After a start's verdict; `now` is the client's fingerprint once the verdict came.
pub fn on_verdict(
    st: &mut State,
    mode: Mode,
    now: &Fingerprint,
    verdict: &Verdict,
    snapshot_exists: bool,
    t: u64,
) -> Decision {
    let why = match verdict {
        Verdict::NoVerdict { .. } => return Decision::NoVerdict,
        Verdict::Healthy { title, .. } => {
            // "works" without a window seen is no evidence: it never makes a version good, so
            // it never moves the rollback point
            if title.is_empty() && !st.good.as_ref().is_some_and(|g| g.same(now)) {
                return Decision::NoVerdict;
            }
            if now.is_empty() {
                return Decision::Fine { updated_from: None };
            }
            let updated_from = st
                .good
                .as_ref()
                .filter(|g| !g.same(now))
                .map(Fingerprint::label);
            if let Some(f) = &updated_from {
                st.note(
                    t,
                    format!("updated itself from {f} to {}: works", now.label()),
                );
            }
            if st.good.is_none() {
                st.note(t, format!("{} works", now.label()));
            }
            st.good = Some(now.clone());
            st.good_at = t;
            st.bad.retain(|b| !b.fp.same(now));
            if st.declined.as_ref().is_some_and(|d| d.same(now)) {
                st.declined = None;
            }
            return Decision::Fine { updated_from };
        }
        Verdict::Broken(b) => b.clone(),
    };
    let unprotected = |st: &mut State, reason: Unprotected| {
        st.note(t, format!("broken ({}): {reason:?}", why.says()));
        Decision::Unprotected {
            reason,
            why: why.clone(),
        }
    };
    let Some(good) = st.good.clone() else {
        return unprotected(st, Unprotected::NoGood);
    };
    if now.is_empty() || now.same(&good) {
        return unprotected(st, Unprotected::NotAnUpdate);
    }
    let Some(snap) = st
        .snapshot
        .clone()
        .filter(|s| snapshot_exists && s.fp.same(&good))
    else {
        return unprotected(st, Unprotected::NoSnapshot);
    };
    if st.declined.as_ref().is_some_and(|d| d.same(now)) {
        return unprotected(st, Unprotected::Declined);
    }
    let agreed_before = match st.bad_mut(now) {
        Some(b) => {
            let today = b
                .rollbacks
                .iter()
                .filter(|r| t.saturating_sub(**r) < 86_400)
                .count();
            if today >= MAX_ROLLBACKS_A_DAY {
                return unprotected(st, Unprotected::GaveUp);
            }
            b.why = why.clone();
            !b.rollbacks.is_empty()
        }
        None => {
            st.bad.push(Bad {
                fp: now.clone(),
                at: t,
                why: why.clone(),
                rollbacks: vec![],
            });
            let n = st.bad.len();
            if n > BAD_KEEP {
                st.bad.drain(..n - BAD_KEEP);
            }
            false
        }
    };
    st.note(
        t,
        format!(
            "{} broke after updating from {} ({})",
            now.label(),
            good.label(),
            why.says()
        ),
    );
    // a window that stays one colour may be a dark page, so that verdict is always asked about;
    // a version the person already had rolled back goes back without asking again
    let blank = matches!(why, Broken::Blank { .. });
    Decision::Rollback {
        auto: !blank && (mode == Mode::Auto || agreed_before),
        snapshot: snap.id,
        bad: now.label(),
        good: good.label(),
        why,
    }
}

/// The rollback is done: `bad` is the fingerprint that was replaced. The pin to write, if the
/// client has one; it is recorded only once written ([pinned]).
pub fn rolled_back(st: &mut State, spec: &Spec, bad: &Fingerprint, t: u64) -> Option<Pin> {
    if let Some(b) = st.bad_mut(bad) {
        b.rollbacks.push(t);
        let n = b.rollbacks.len();
        if n > MAX_ROLLBACKS_A_DAY * 2 {
            b.rollbacks.drain(..n - MAX_ROLLBACKS_A_DAY * 2);
        }
    }
    st.journal = None;
    let good = st.good.as_ref().map(Fingerprint::label).unwrap_or_default();
    st.note(t, format!("rolled back from {} to {good}", bad.label()));
    if spec.pin == PinKind::None {
        return None;
    }
    Some(Pin {
        kind: spec.pin,
        at: t,
        until: t + PIN_DAYS * 86_400,
        version: good,
    })
}

/// The pin was written (or vmmate's was already there): recorded, so it expires and is removed.
pub fn pinned(st: &mut State, pin: Pin) {
    st.note(
        pin.at,
        format!("pinned on {} until {}", pin.version, pin.until),
    );
    st.pin = Some(pin);
}

/// The person kept the broken version.
pub fn declined(st: &mut State, now: &Fingerprint, t: u64) {
    st.declined = Some(now.clone());
    st.note(t, format!("kept {} (the person chose)", now.label()));
}

/// The pin was removed (expired, or the person or an agent asked).
pub fn unpinned(st: &mut State, t: u64) {
    if st.pin.take().is_some() {
        st.note(t, "pin removed: the client may update again");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::Fact;
    use crate::store::spec;

    fn fp(v: &str) -> Fingerprint {
        Fingerprint {
            version: Some(v.into()),
            files: vec![Fact {
                path: "steam.exe".into(),
                size: v.len() as u64,
                hash: format!("h{v}"),
            }],
        }
    }

    fn healthy() -> Verdict {
        Verdict::Healthy {
            title: "Steam".into(),
            after_s: 6,
        }
    }

    fn black() -> Verdict {
        Verdict::Broken(Broken::NoWindow {
            waited_s: 300,
            exited: false,
        })
    }

    #[test]
    fn mode_parse() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some("")), Mode::Off);
        assert_eq!(Mode::parse(Some("0")), Mode::Off);
        assert_eq!(Mode::parse(Some("yes please")), Mode::Off);
        assert_eq!(Mode::parse(Some("1")), Mode::Ask);
        assert_eq!(Mode::parse(Some(" Ask ")), Mode::Ask);
        // auto is ask until the false positives are proven fixed on the Mac
        assert_eq!(Mode::parse(Some("AUTO")), Mode::Ask);
        assert_eq!(Mode::parse(Some("auto")), Mode::Ask);
        assert_eq!(Mode::parse(Some(" Auto-Unproven ")), Mode::Auto);
    }

    #[test]
    fn the_whole_path_snapshot_update_breaks_rollback_pin() {
        let sp = spec(Store::Steam);
        let mut st = State::new(Store::Steam, &["Steam".into()]);
        let v1 = fp("100");
        // first guarded start: nothing known to work yet, so no snapshot
        assert_eq!(plan_start(&st, sp, &v1, false, 10), Start::default());
        assert_eq!(
            on_verdict(&mut st, Mode::Ask, &v1, &healthy(), false, 20),
            Decision::Fine { updated_from: None }
        );
        // next start: v1 works, so it is snapshotted once
        let s = plan_start(&st, sp, &v1, false, 30);
        assert_eq!(
            s.snapshot.as_deref(),
            Some("store guard: Steam 100 before its next self-update")
        );
        snapshot_taken(&mut st, "aa11", &v1, 31);
        assert_eq!(plan_start(&st, sp, &v1, true, 40), Start::default());
        // the client updates itself to v2 during that start and its window never shows
        let v2 = fp("2000");
        let d = on_verdict(&mut st, Mode::Ask, &v2, &black(), true, 50);
        match &d {
            Decision::Rollback {
                auto,
                snapshot,
                bad,
                good,
                ..
            } => {
                assert!(!auto);
                assert_eq!(
                    (snapshot.as_str(), bad.as_str(), good.as_str()),
                    ("aa11", "2000", "100")
                );
            }
            o => panic!("{o:?}"),
        }
        let pin = rolled_back(&mut st, sp, &v2, 60).unwrap();
        // recorded only once written
        assert!(st.pin.is_none());
        pinned(&mut st, pin.clone());
        assert_eq!(pin.kind, PinKind::SteamCfg);
        assert_eq!(pin.until, 60 + PIN_DAYS * 86_400);
        assert_eq!(pin.version, "100");
        // the pin expires: removed at the next start, and v2 is judged again when it comes back;
        // the person already agreed to roll v2 back once, so this time it goes without asking
        assert!(plan_start(&st, sp, &v1, true, pin.until).unpin);
        unpinned(&mut st, pin.until);
        assert!(st.pin.is_none());
        let d = on_verdict(&mut st, Mode::Ask, &v2, &black(), true, pin.until + 5);
        assert!(matches!(d, Decision::Rollback { auto: true, .. }), "{d:?}");
    }

    #[test]
    fn a_good_update_moves_the_rollback_point_forward() {
        let sp = spec(Store::Steam);
        let mut st = State::new(Store::Steam, &[]);
        let (v1, v2) = (fp("1"), fp("22"));
        on_verdict(&mut st, Mode::Auto, &v1, &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &v1, 2);
        assert_eq!(
            on_verdict(&mut st, Mode::Auto, &v2, &healthy(), true, 3),
            Decision::Fine {
                updated_from: Some("1".into())
            }
        );
        assert_eq!(st.good, Some(v2.clone()));
        // the next start snapshots v2 (the old snapshot holds v1)
        assert!(plan_start(&st, sp, &v2, true, 4).snapshot.is_some());
    }

    #[test]
    fn what_is_never_rolled_back() {
        let (v1, v2) = (fp("1"), fp("22"));
        // never seen working
        let mut st = State::new(Store::Epic, &[]);
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v1, &black(), false, 1),
            Decision::Unprotected {
                reason: Unprotected::NoGood,
                ..
            }
        ));
        // broken on the version that worked: not an update
        on_verdict(&mut st, Mode::Auto, &v1, &healthy(), false, 2);
        snapshot_taken(&mut st, "s1", &v1, 3);
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v1, &black(), true, 4),
            Decision::Unprotected {
                reason: Unprotected::NotAnUpdate,
                ..
            }
        ));
        // the snapshot was rotated away
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v2, &black(), false, 5),
            Decision::Unprotected {
                reason: Unprotected::NoSnapshot,
                ..
            }
        ));
        // the person kept v2
        declined(&mut st, &v2, 6);
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v2, &black(), true, 7),
            Decision::Unprotected {
                reason: Unprotected::Declined,
                ..
            }
        ));
        // unreadable files are not an update either
        assert!(matches!(
            on_verdict(
                &mut st,
                Mode::Auto,
                &Fingerprint::default(),
                &black(),
                true,
                8
            ),
            Decision::Unprotected {
                reason: Unprotected::NotAnUpdate,
                ..
            }
        ));
    }

    #[test]
    fn a_client_that_insists_is_left_after_three_rollbacks_a_day_and_epic_has_no_pin() {
        let sp = spec(Store::Epic);
        let (v1, v2) = (fp("1"), fp("22"));
        let mut st = State::new(Store::Epic, &[]);
        on_verdict(&mut st, Mode::Auto, &v1, &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &v1, 2);
        for i in 0..MAX_ROLLBACKS_A_DAY as u64 {
            let d = on_verdict(&mut st, Mode::Auto, &v2, &black(), true, 10 + i);
            assert!(matches!(d, Decision::Rollback { auto: true, .. }), "{d:?}");
            assert!(rolled_back(&mut st, sp, &v2, 11 + i).is_none());
        }
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v2, &black(), true, 100),
            Decision::Unprotected {
                reason: Unprotected::GaveUp,
                ..
            }
        ));
        // a day later it may try again
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v2, &black(), true, 100 + 86_400),
            Decision::Rollback { .. }
        ));
        assert!(st.pin.is_none());
    }

    #[test]
    fn a_silent_start_never_makes_an_unproven_version_good() {
        // Steam's login autostart is -silent; a broken update started that way
        // must neither become "good" nor replace the rollback point holding the working version
        let sp = spec(Store::Steam);
        let (v1, v2) = (fp("1"), fp("22"));
        let mut st = State::new(Store::Steam, &[]);
        on_verdict(&mut st, Mode::Ask, &v1, &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &v1, 2);
        let before = st.clone();
        let mut j = crate::health::Judge::new(sp, crate::store::StartKind::Silent);
        let mut v = None;
        for t in (3..=sp.ready_s).step_by(3) {
            v = j
                .observe(&crate::health::Obs {
                    at_ms: t * 1000,
                    running: true,
                    windows: vec![],
                    crashes: 0,
                })
                .cloned();
        }
        let v = v.unwrap();
        assert!(matches!(v, Verdict::NoVerdict { .. }), "{v:?}");
        assert_eq!(
            on_verdict(&mut st, Mode::Ask, &v2, &v, true, 400),
            Decision::NoVerdict
        );
        // a windowless "healthy" from any source is no evidence for a new version either
        let windowless = Verdict::Healthy {
            title: String::new(),
            after_s: 300,
        };
        assert_eq!(
            on_verdict(&mut st, Mode::Ask, &v2, &windowless, true, 401),
            Decision::NoVerdict
        );
        assert_eq!(st, before);
        assert_eq!(st.good, Some(v1.clone()));
        assert!(plan_start(&st, sp, &v2, true, 402).snapshot.is_none());
        // on the version already recorded as good it changes nothing harmful
        assert!(matches!(
            on_verdict(&mut st, Mode::Ask, &v1, &windowless, true, 403),
            Decision::Fine { updated_from: None }
        ));
        assert_eq!(st.snapshot.as_ref().unwrap().id, "s1");
    }

    #[test]
    fn a_re_downloaded_bad_version_is_the_same_one() {
        // The same bad update downloaded again (new file times, same content)
        // counts toward the daily cap and stays declined
        let sp = spec(Store::Epic);
        let (v1, v2) = (fp("1"), fp("22"));
        let mut st = State::new(Store::Epic, &[]);
        on_verdict(&mut st, Mode::Auto, &v1, &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &v1, 2);
        let mut legacy = v2.clone();
        legacy.files[0].hash.clear();
        for (i, now) in [&v2, &legacy, &v2].into_iter().enumerate() {
            let d = on_verdict(&mut st, Mode::Auto, now, &black(), true, 10 + i as u64);
            assert!(matches!(d, Decision::Rollback { auto: true, .. }), "{d:?}");
            rolled_back(&mut st, sp, now, 11 + i as u64);
        }
        assert_eq!(st.bad.len(), 1);
        assert!(matches!(
            on_verdict(&mut st, Mode::Auto, &v2, &black(), true, 50),
            Decision::Unprotected {
                reason: Unprotected::GaveUp,
                ..
            }
        ));
        declined(&mut st, &legacy, 60);
        assert!(matches!(
            on_verdict(&mut st, Mode::Ask, &v2, &black(), true, 100_000),
            Decision::Unprotected {
                reason: Unprotected::Declined,
                ..
            }
        ));
    }

    #[test]
    fn a_blank_window_is_always_asked_and_no_verdict_changes_nothing() {
        let (v1, v2) = (fp("1"), fp("22"));
        let mut st = State::new(Store::Steam, &[]);
        on_verdict(&mut st, Mode::Auto, &v1, &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &v1, 2);
        let before = st.clone();
        assert_eq!(
            on_verdict(
                &mut st,
                Mode::Auto,
                &v2,
                &Verdict::NoVerdict {
                    reason: "a game is in front".into()
                },
                true,
                3
            ),
            Decision::NoVerdict
        );
        assert_eq!(st, before);
        let blank = Verdict::Broken(Broken::Blank {
            frame: crate::health::Frame::ContentBlack,
            title: "Steam".into(),
            for_s: 45,
        });
        let d = on_verdict(&mut st, Mode::Auto, &v2, &blank, true, 4);
        assert!(matches!(d, Decision::Rollback { auto: false, .. }), "{d:?}");
        // A version rolled back before still asks on a blank verdict
        rolled_back(&mut st, spec(Store::Steam), &v2, 5);
        let d = on_verdict(&mut st, Mode::Ask, &v2, &blank, true, 6);
        assert!(matches!(d, Decision::Rollback { auto: false, .. }), "{d:?}");
        assert!(matches!(
            on_verdict(&mut st, Mode::Ask, &v2, &black(), true, 7),
            Decision::Rollback { auto: true, .. }
        ));
    }

    #[test]
    fn records_stay_bounded_and_round_trip() {
        let mut st = State::new(Store::Gog, &["GOG Galaxy".into()]);
        for i in 0..50 {
            st.note(i, format!("e{i}"));
        }
        assert_eq!(st.events.len(), EVENTS_KEEP);
        assert_eq!(st.events[0].what, "e30");
        on_verdict(&mut st, Mode::Ask, &fp("1"), &healthy(), false, 1);
        snapshot_taken(&mut st, "s1", &fp("1"), 2);
        for i in 0..20 {
            on_verdict(
                &mut st,
                Mode::Ask,
                &fp(&format!("{}", 1000 + i)),
                &black(),
                true,
                3,
            );
        }
        assert_eq!(st.bad.len(), BAD_KEEP);
        let j = serde_json::to_string(&st).unwrap();
        let back: State = serde_json::from_str(&j).unwrap();
        assert_eq!(back, st);
        // an older or partial record still reads
        let old: State = serde_json::from_str("{\"v\":1}").unwrap();
        assert!(old.good.is_none());
    }
}

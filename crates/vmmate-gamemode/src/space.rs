//! When a winemac window enters or leaves a native fullscreen Space (the G11 rules of
//! vmmate-present's presenter, applied to winemac's own windows).
//!
//! - A window enters only while it covers the screen, is shown and the app is active (never pulling
//!   the person into a Space from another app), and not while winemac has captured the displays.
//! - "Covers" is the Windows side's frame (winemac's `wine_fractionalFrame`), whatever the native
//!   fullscreen state: a window in a Space keeps covering until the game makes it smaller.
//! - It leaves when it stops covering the screen (the game went windowed).
//! - Once the person left the Space (the green button, Control-Command-F), the window stays out until
//!   it stops covering the screen; a later covering is a new request.
//! - A failed entry counts as the person leaving (no retry storm).
//! - At most one change per [`GAP`] per window and per app: Space animations take 0.5-1 s, and a
//!   change asked for inside the gap is decided again once it has passed ([`Action::Later`]).
//!
//! Pure state: the caller ([`crate::mac`]) applies the actions and reports AppKit's answers
//! ([`Event`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The shortest time between two Space changes of one window, and of the app.
pub const GAP: Duration = Duration::from_secs(1);

/// How long an entry may go unconfirmed (`windowDidEnterFullScreen:`): winemac's
/// `toggleFullScreen:` refuses a disabled or maximized window without telling anyone, so an entry
/// still unconfirmed after this counts as failed (the caller reports again after it).
pub const ENTER_WAIT: Duration = Duration::from_secs(3);

/// What a window reports each time winemac recomputes its fullscreen state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Its content covers a whole screen (native fullscreen or not).
    pub covers: bool,
    /// Visible and not minimized.
    pub shown: bool,
    /// The app is the active one.
    pub active: bool,
    /// winemac has captured the displays (a display mode change, or its CaptureDisplaysForFullscreen
    /// option): a captured display has no Spaces, so nothing is entered.
    pub captured: bool,
}

/// What the caller does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// Make the window a fullscreen-primary window and toggle it into a Space.
    Enter,
    /// Toggle it out of its Space.
    Exit,
    /// Report again after this long (inside the gap).
    Later(Duration),
    /// An entry was never confirmed within [`ENTER_WAIT`]: given up, as a failed entry; the caller
    /// gives the window back to winemac's own behaviour.
    Refused,
    /// An exit was never confirmed within [`ENTER_WAIT`]: out; the caller gives the window back to
    /// winemac's own behaviour (and reports again later).
    Overdue,
}

/// AppKit's answers about one window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `windowDidEnterFullScreen:`.
    Entered,
    /// `windowDidExitFullScreen:` (ours or the person's).
    Exited,
    /// `windowDidFailToEnterFullScreen:`.
    Failed,
    /// The window is closing: forget it (its address may be reused).
    Closed,
}

impl Event {
    /// From the glue's code (1-4); `None` for anything else.
    #[must_use]
    pub fn from_code(c: i32) -> Option<Self> {
        Some(match c {
            1 => Event::Entered,
            2 => Event::Exited,
            3 => Event::Failed,
            4 => Event::Closed,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Out,
    Entering,
    In,
    Exiting,
}

#[derive(Clone, Copy, Debug, Default)]
struct Win {
    state: State,
    last: Option<Instant>,
    left: bool,
    /// A transition timed out: AppKit's answer may still come and is not the person's.
    late: bool,
}

/// The policy for every window of the process (keyed by the window's address).
#[derive(Debug, Default)]
pub struct Policy {
    wins: HashMap<usize, Win>,
    last: Option<Instant>,
}

fn wait(last: Option<Instant>, now: Instant) -> Duration {
    last.map_or(Duration::ZERO, |t| {
        GAP.saturating_sub(now.saturating_duration_since(t))
    })
}

impl Policy {
    /// Window `id` reported `r` at `now`.
    pub fn report(&mut self, id: usize, r: Report, now: Instant) -> Action {
        let app_last = self.last;
        let w = self.wins.entry(id).or_default();
        let overdue = w
            .last
            .is_some_and(|t| now.saturating_duration_since(t) >= ENTER_WAIT);
        if w.state == State::Entering && overdue {
            w.state = State::Out;
            w.left = true;
            w.late = true;
            return Action::Refused;
        }
        if w.state == State::Exiting && overdue {
            // an exit AppKit never answered: out (ours, so no latch)
            w.state = State::Out;
            w.late = true;
            return Action::Overdue;
        }
        if !r.covers {
            w.left = false;
        }
        let enter =
            r.covers && r.shown && r.active && !r.captured && !w.left && w.state == State::Out;
        // captured displays (a display mode change) put a shield over every Space: leave it, and
        // come back once winemac releases them
        let exit = (!r.covers || r.captured) && matches!(w.state, State::Entering | State::In);
        if !enter && !exit {
            return Action::Nothing;
        }
        let left = wait(w.last, now).max(wait(app_last, now));
        if !left.is_zero() {
            return Action::Later(left);
        }
        w.last = Some(now);
        self.last = Some(now);
        if enter {
            w.state = State::Entering;
            Action::Enter
        } else {
            w.state = State::Exiting;
            Action::Exit
        }
    }

    /// AppKit answered `e` about window `id`.
    pub fn event(&mut self, id: usize, e: Event) {
        if e == Event::Closed {
            self.wins.remove(&id);
            return;
        }
        let w = self.wins.entry(id).or_default();
        match e {
            Event::Entered => {
                // a late answer to an entry given up: it did enter, nobody left
                if w.late {
                    w.left = false;
                }
                w.state = State::In;
            }
            Event::Exited => {
                if w.state != State::Exiting && !w.late {
                    w.left = true;
                }
                w.state = State::Out;
            }
            Event::Failed => {
                w.state = State::Out;
                w.left = true;
            }
            Event::Closed => {}
        }
        w.late = false;
    }

    /// Whether the policy holds window `id` (entering, in or leaving a Space): winemac must keep it a
    /// fullscreen-primary window and leave its transitions to the policy (`adjustFullScreenBehavior`
    /// would otherwise toggle it a second time).
    #[must_use]
    pub fn holds(&self, id: usize) -> bool {
        self.wins.get(&id).is_some_and(|w| w.state != State::Out)
    }

    /// Whether the person left window `id`'s Space (or its entry failed): it stays out until it
    /// stops covering the screen.
    #[must_use]
    pub fn left(&self, id: usize) -> bool {
        self.wins.get(&id).is_some_and(|w| w.left)
    }

    /// Windows known (tests, diagnostics).
    #[must_use]
    pub fn len(&self) -> usize {
        self.wins.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.wins.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Report = Report {
        covers: true,
        shown: true,
        active: true,
        captured: false,
    };
    const WINDOWED: Report = Report {
        covers: false,
        ..FULL
    };

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn a_covering_window_of_the_active_app_enters_once() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        assert!(p.holds(1));
        // reports while the Space animates and once in: nothing more
        assert_eq!(p.report(1, FULL, at(t, 100)), Action::Nothing);
        p.event(1, Event::Entered);
        assert_eq!(p.report(1, FULL, at(t, 5000)), Action::Nothing);
        assert!(p.holds(1));
    }

    #[test]
    fn nothing_without_cover_visibility_or_activity() {
        let (mut p, t) = (Policy::default(), Instant::now());
        for r in [
            WINDOWED,
            Report {
                shown: false,
                ..FULL
            },
            Report {
                active: false,
                ..FULL
            },
            Report {
                captured: true,
                ..FULL
            },
        ] {
            assert_eq!(p.report(1, r, t), Action::Nothing, "{r:?}");
            assert!(!p.holds(1));
        }
        // the app comes to the front later: entered then
        assert_eq!(p.report(1, FULL, at(t, 10)), Action::Enter);
    }

    #[test]
    fn a_window_that_stops_covering_leaves_after_the_gap() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Entered);
        assert_eq!(
            p.report(1, WINDOWED, at(t, 400)),
            Action::Later(Duration::from_millis(600))
        );
        assert_eq!(p.report(1, WINDOWED, at(t, 1000)), Action::Exit);
        assert!(p.holds(1)); // until AppKit answers
        p.event(1, Event::Exited);
        assert!(!p.holds(1));
        // our own exit is not the person leaving: covering again enters again (after the gap)
        assert_eq!(
            p.report(1, FULL, at(t, 1500)),
            Action::Later(Duration::from_millis(500))
        );
        assert_eq!(p.report(1, FULL, at(t, 2000)), Action::Enter);
    }

    #[test]
    fn a_window_still_entering_that_stops_covering_leaves() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        assert_eq!(p.report(1, WINDOWED, at(t, 1200)), Action::Exit);
        // the caller found nothing to toggle (never entered) and answers at once: not the person
        p.event(1, Event::Exited);
        assert_eq!(p.report(1, FULL, at(t, 2300)), Action::Enter);
    }

    #[test]
    fn an_exit_appkit_never_answers_ends_after_the_wait() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Entered);
        assert_eq!(p.report(1, WINDOWED, at(t, 1000)), Action::Exit);
        assert_eq!(p.report(1, FULL, at(t, 2000)), Action::Nothing);
        assert!(p.holds(1));
        // ENTER_WAIT after the exit: out, no latch; a late answer is not the person leaving
        assert_eq!(p.report(1, FULL, at(t, 4000)), Action::Overdue);
        assert!(!p.holds(1));
        p.event(1, Event::Exited);
        assert!(!p.left(1));
        assert_eq!(p.report(1, FULL, at(t, 4100)), Action::Enter);
    }

    #[test]
    fn a_late_entry_after_giving_up_counts_as_in() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        assert_eq!(p.report(1, FULL, at(t, 3000)), Action::Refused);
        p.event(1, Event::Entered);
        assert!(p.holds(1) && !p.left(1));
        // and leaves on its own terms again when the game goes windowed
        assert_eq!(p.report(1, WINDOWED, at(t, 5000)), Action::Exit);
    }

    #[test]
    fn captured_displays_take_the_window_out_until_released() {
        let (mut p, t) = (Policy::default(), Instant::now());
        let captured = Report {
            captured: true,
            ..FULL
        };
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Entered);
        // a display mode change while in the Space
        assert_eq!(p.report(1, captured, at(t, 2000)), Action::Exit);
        p.event(1, Event::Exited);
        assert!(!p.left(1));
        assert_eq!(p.report(1, captured, at(t, 4000)), Action::Nothing);
        // released: back in
        assert_eq!(p.report(1, FULL, at(t, 6000)), Action::Enter);
    }

    #[test]
    fn the_person_leaving_latches_until_the_window_stops_covering() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Entered);
        p.event(1, Event::Exited); // not asked for: the person left
        assert!(!p.holds(1) && p.left(1));
        assert_eq!(p.report(1, FULL, at(t, 5000)), Action::Nothing);
        assert_eq!(p.report(1, FULL, at(t, 9000)), Action::Nothing);
        // the game goes windowed and fullscreen again: a new request
        assert_eq!(p.report(1, WINDOWED, at(t, 10_000)), Action::Nothing);
        assert_eq!(p.report(1, FULL, at(t, 10_100)), Action::Enter);
    }

    #[test]
    fn a_failed_entry_is_not_retried() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Failed);
        assert!(!p.holds(1));
        assert_eq!(p.report(1, FULL, at(t, 3000)), Action::Nothing);
    }

    #[test]
    fn an_entry_appkit_never_confirms_is_given_up() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        assert_eq!(p.report(1, FULL, at(t, 2900)), Action::Nothing);
        assert!(p.holds(1));
        assert_eq!(p.report(1, FULL, at(t, 3000)), Action::Refused);
        assert!(!p.holds(1));
        assert_eq!(p.report(1, FULL, at(t, 9000)), Action::Nothing);
        // a confirmed entry is never given up
        assert_eq!(p.report(2, FULL, at(t, 10_000)), Action::Enter);
        p.event(2, Event::Entered);
        assert_eq!(p.report(2, FULL, at(t, 60_000)), Action::Nothing);
        assert!(p.holds(2));
    }

    #[test]
    fn the_gap_is_per_app_as_well() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        assert_eq!(
            p.report(2, FULL, at(t, 250)),
            Action::Later(Duration::from_millis(750))
        );
        assert_eq!(p.report(2, FULL, at(t, 1000)), Action::Enter);
    }

    #[test]
    fn a_closed_window_is_forgotten() {
        let (mut p, t) = (Policy::default(), Instant::now());
        assert_eq!(p.report(1, FULL, t), Action::Enter);
        p.event(1, Event::Entered);
        p.event(1, Event::Exited);
        p.event(1, Event::Closed);
        assert!(p.is_empty());
        // a new window at the same address starts clean (the app gap still holds)
        assert_eq!(p.report(1, FULL, at(t, 2000)), Action::Enter);
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn glue_event_codes() {
        assert_eq!(Event::from_code(1), Some(Event::Entered));
        assert_eq!(Event::from_code(2), Some(Event::Exited));
        assert_eq!(Event::from_code(3), Some(Event::Failed));
        assert_eq!(Event::from_code(4), Some(Event::Closed));
        assert_eq!(Event::from_code(0), None);
        assert_eq!(Event::from_code(5), None);
    }
}

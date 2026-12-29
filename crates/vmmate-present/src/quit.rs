//! Quit and Force Quit of a presented Windows app, as macOS apps behave (pure: app.rs drives it).
//!
//! - Quit (Cmd-Q) asks the app's windows to close (SC_CLOSE, Alt-F4) and nothing more: the app
//!   may ask about unsaved work ("Save changes?") and the person may cancel. No timer ever ends
//!   an app.
//! - While the app still has windows after a Quit, the app menu (and the Dock menu) offer
//!   "Force Quit <App>…", behind a confirm ("Unsaved changes will be lost"). Option-Cmd-Q goes
//!   straight to that confirm.
//! - The Quit is over (Force Quit no longer offered, the next Cmd-Q is a first one again) when
//!   one of the app's windows closes, when the question it asked is answered (the windows that
//!   appeared after the Quit are gone again and the app's windows stayed: the person
//!   cancelled), or when the app becomes active again after the person left it.
//!
//! The wording is the status-bar app's (ui-v1 lane, `copy::APP_STOP` / `APP_FORCE_STOP`).

use std::collections::BTreeSet;

pub const QUIT: &str = "Quit";
pub const FORCE_QUIT: &str = "Force Quit";

/// The app menu's and Dock menu's Force Quit item.
pub fn force_item(app: &str) -> String {
    format!("{FORCE_QUIT} {app}…")
}

/// The confirm before a Force Quit: (title, text, confirm button, cancel button).
pub fn confirm(app: &str) -> (String, &'static str, &'static str, &'static str) {
    (
        format!("Force Quit {app}?"),
        "Unsaved changes will be lost.",
        FORCE_QUIT,
        "Cancel",
    )
}

/// The windows of the app as the Quit sees them: its own top-level windows (not owned, not
/// popups) and the owned ones (dialogs, message boxes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Windows {
    pub own: BTreeSet<u64>,
    pub owned: BTreeSet<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Asked {
    /// The app's own windows when the Quit was chosen.
    own: BTreeSet<u64>,
    /// Owned windows already there then (not the answer to this Quit).
    owned_before: BTreeSet<u64>,
    /// An owned window appeared after the Quit (the app asks something).
    asking: bool,
}

/// What to do for the person's choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Do {
    /// Send SC_CLOSE to these windows.
    Close(Vec<u64>),
    /// Show the Force Quit confirm.
    Confirm,
    /// Nothing (no windows).
    Nothing,
}

#[derive(Debug, Default)]
pub struct Quit {
    asked: Option<Asked>,
}

impl Quit {
    /// Cmd-Q (`option`: with Option held, Option-Cmd-Q).
    pub fn quit(&mut self, w: &Windows, option: bool) -> Do {
        if option {
            return if w.own.is_empty() && w.owned.is_empty() {
                Do::Nothing
            } else {
                Do::Confirm
            };
        }
        if w.own.is_empty() {
            self.asked = None;
            return Do::Nothing;
        }
        self.asked = Some(Asked {
            own: w.own.clone(),
            owned_before: w.owned.clone(),
            asking: false,
        });
        Do::Close(w.own.iter().copied().collect())
    }

    /// The window list changed (each relist).
    pub fn windows(&mut self, w: &Windows) {
        let Some(a) = &mut self.asked else { return };
        if !a.own.is_subset(&w.own) {
            self.asked = None; // one of the app's windows closed: this Quit is over
            return;
        }
        // a window that was not there at the Quit, owned or not, is the app's question
        let new = w.owned.difference(&a.owned_before).next().is_some()
            || w.own.difference(&a.own).next().is_some();
        if new {
            a.asking = true;
        } else if a.asking {
            self.asked = None; // its question was answered and the windows stayed: cancelled
        }
    }

    /// The app became active again (the person came back to it).
    pub fn activated(&mut self) {
        self.asked = None;
    }

    /// Whether the menus offer Force Quit now.
    pub fn force_offered(&self, w: &Windows) -> bool {
        self.asked.is_some() && !(w.own.is_empty() && w.owned.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(own: &[u64], owned: &[u64]) -> Windows {
        Windows {
            own: own.iter().copied().collect(),
            owned: owned.iter().copied().collect(),
        }
    }

    #[test]
    fn an_app_asking_to_save_is_never_ended() {
        let mut q = Quit::default();
        let main = ws(&[0x10], &[]);
        assert_eq!(q.quit(&main, false), Do::Close(vec![0x10]));
        // "Save changes?" appears and stays, as long as the person likes: nothing but the
        // offer of a Force Quit (the model has no clock and never returns a Force on its own)
        let asking = ws(&[0x10], &[0x20]);
        for _ in 0..1000 {
            q.windows(&asking);
            assert!(q.force_offered(&asking));
        }
        // Force Quit only through the confirm
        assert_eq!(q.quit(&asking, true), Do::Confirm);
    }

    #[test]
    fn a_quit_after_a_cancel_is_a_first_quit() {
        let mut q = Quit::default();
        let main = ws(&[0x10], &[]);
        assert_eq!(q.quit(&main, false), Do::Close(vec![0x10]));
        q.windows(&ws(&[0x10], &[0x20])); // Save changes?
        q.windows(&main); // Cancel: the question went, the window stayed
        assert!(!q.force_offered(&main), "no Force Quit after a cancel");
        // the next Cmd-Q, hours later, closes again (no force)
        assert_eq!(q.quit(&main, false), Do::Close(vec![0x10]));
        assert!(q.force_offered(&main));
    }

    #[test]
    fn the_quit_ends_when_windows_change_or_the_app_comes_back() {
        let mut q = Quit::default();
        assert_eq!(q.quit(&ws(&[1, 2], &[]), false), Do::Close(vec![1, 2]));
        q.windows(&ws(&[2], &[])); // one closed
        assert!(!q.force_offered(&ws(&[2], &[])));
        // a question as an unowned window is a question too, and its cancel ends the Quit
        let mut q2 = Quit::default();
        q2.quit(&ws(&[1], &[]), false);
        q2.windows(&ws(&[1, 7], &[]));
        assert!(q2.force_offered(&ws(&[1, 7], &[])));
        q2.windows(&ws(&[1], &[]));
        assert!(!q2.force_offered(&ws(&[1], &[])));
        q.quit(&ws(&[2], &[]), false);
        assert!(q.force_offered(&ws(&[2], &[])));
        q.activated();
        assert!(!q.force_offered(&ws(&[2], &[])));
        // an owned window already there at the Quit is not its question
        let mut q = Quit::default();
        q.quit(&ws(&[1], &[9]), false);
        q.windows(&ws(&[1], &[9]));
        assert!(q.force_offered(&ws(&[1], &[9])));
        // no windows: nothing to quit or force
        let mut q = Quit::default();
        assert_eq!(q.quit(&ws(&[], &[]), false), Do::Nothing);
        assert_eq!(q.quit(&ws(&[], &[]), true), Do::Nothing);
        assert!(!q.force_offered(&ws(&[], &[])));
    }

    #[test]
    fn wording_matches_the_status_bar_app() {
        assert_eq!(force_item("Steam"), "Force Quit Steam…");
        let (t, body, ok, cancel) = confirm("Notepad");
        assert_eq!(t, "Force Quit Notepad?");
        assert_eq!(body, "Unsaved changes will be lost.");
        assert_eq!((ok, cancel), ("Force Quit", "Cancel"));
    }
}

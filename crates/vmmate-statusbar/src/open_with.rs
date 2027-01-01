//! VMMate as the Mac's app for .exe and .msi files. Once in a macOS account, when VMMate is first
//! ready, it asks macOS to open both with it, also when another app has them; macOS may ask the
//! person first. Whatever the answer, it never does so by itself again; a button in Settings does.
//!
//! The choice belongs to the macOS account, not to a data folder: only the installed app with the
//! account's own data folder may make it, never a test, a copy elsewhere or a changed `HOME`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// The files, in the order macOS is asked about them.
pub const EXTENSIONS: [&str; 2] = ["exe", "msi"];

/// What macOS says and does; a test has its own.
pub trait System {
    /// This is the installed app of this account ([`is_installed`]).
    fn allowed(&self) -> bool;
    /// VMMate asked in this account before.
    fn asked(&self) -> bool;
    /// Save that it asked. False: it could not be saved.
    fn set_asked(&self) -> bool;
    /// Files with this extension open with VMMate now.
    fn is_ours(&self, extension: &str) -> bool;
    /// Ask macOS to open them with VMMate; returns once macOS has answered.
    fn ask(&self, extension: &str);
}

/// Whether `app` (its bundle) is the installed app and `home` the data folder of the macOS account
/// whose home folder is `account` (from the user database, not from `HOME`).
pub fn is_installed(
    app: Option<&Path>,
    home: &Path,
    home_overridden: bool,
    account: Option<&Path>,
) -> bool {
    let (Some(app), Some(account)) = (app, account) else {
        return false;
    };
    !home_overridden
        && home == account.join(".vmmate")
        && app.extension().is_some_and(|e| e == "app")
        && (app.starts_with("/Applications") || app.starts_with(account.join("Applications")))
}

/// Whether VMMate may still ask by itself.
pub fn is_due(s: &dyn System) -> bool {
    s.allowed() && !s.asked()
}

/// One question of macOS's at a time: the call that asks returns only once it is answered.
#[derive(Default)]
pub struct Asking(AtomicBool);

/// What [`Asking::make_default`] did.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// macOS's earlier question is still open: nothing was asked.
    StillAsking,
    /// See [`make_default`].
    Done(Option<bool>),
}

impl Asking {
    pub const fn new() -> Asking {
        Asking(AtomicBool::new(false))
    }

    /// [`make_default`], unless an earlier call still waits for the person.
    pub fn make_default(&self, s: &dyn System, by_person: bool) -> Outcome {
        struct End<'a>(&'a AtomicBool);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        if self.0.swap(true, Ordering::SeqCst) {
            return Outcome::StillAsking;
        }
        let _end = End(&self.0);
        Outcome::Done(make_default(s, by_person))
    }
}

/// Make VMMate the app for the files it does not open yet. `by_person`: from the button in
/// Settings, which may ask again. None: nothing was done. Else whether both open with VMMate now.
pub fn make_default(s: &dyn System, by_person: bool) -> Option<bool> {
    if !s.allowed() || (!by_person && s.asked()) {
        return None;
    }
    // saved before macOS is asked: no crash and no unanswered question leads to a second one
    if !s.set_asked() && !by_person {
        return None;
    }
    for e in EXTENSIONS {
        if !s.is_ours(e) {
            s.ask(e);
        }
    }
    Some(EXTENSIONS.iter().all(|e| s.is_ours(e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Fake {
        elsewhere: bool,
        asked: Cell<bool>,
        unsaved: bool,
        ours: RefCell<Vec<String>>,
        /// The person answers Keep, or macOS fails, for these.
        refused: Vec<&'static str>,
        log: RefCell<Vec<String>>,
    }

    impl System for Fake {
        fn allowed(&self) -> bool {
            !self.elsewhere
        }
        fn asked(&self) -> bool {
            assert!(
                !self.elsewhere,
                "the mark is read only by the installed app"
            );
            self.asked.get()
        }
        fn set_asked(&self) -> bool {
            assert!(
                !self.elsewhere,
                "the mark is written only by the installed app"
            );
            self.log.borrow_mut().push("mark".into());
            self.asked.set(!self.unsaved);
            !self.unsaved
        }
        fn is_ours(&self, e: &str) -> bool {
            self.ours.borrow().iter().any(|x| x == e)
        }
        fn ask(&self, e: &str) {
            self.log.borrow_mut().push(e.into());
            if !self.refused.contains(&e) {
                self.ours.borrow_mut().push(e.into());
            }
        }
    }

    fn log(f: &Fake) -> Vec<String> {
        std::mem::take(&mut f.log.borrow_mut())
    }

    #[test]
    fn it_asks_once_and_leaves_a_later_choice_alone() {
        let f = Fake::default();
        assert!(is_due(&f));
        assert_eq!(make_default(&f, false), Some(true));
        assert_eq!(log(&f), ["mark", "exe", "msi"]);
        // another app is chosen in the Finder
        f.ours.borrow_mut().clear();
        assert!(!is_due(&f));
        assert_eq!(make_default(&f, false), None);
        assert!(log(&f).is_empty());
        // the button asks again, only for what another app has
        f.ours.borrow_mut().push("msi".into());
        assert_eq!(make_default(&f, true), Some(true));
        assert_eq!(log(&f), ["mark", "exe"]);
    }

    /// The button while macOS's question is open: it is said, and nothing is asked twice.
    #[test]
    fn a_question_that_is_still_open_is_reported() {
        struct Open<'a>(&'a Asking, Fake, Cell<u32>);
        impl System for Open<'_> {
            fn allowed(&self) -> bool {
                true
            }
            fn asked(&self) -> bool {
                self.1.asked()
            }
            fn set_asked(&self) -> bool {
                self.1.set_asked()
            }
            fn is_ours(&self, e: &str) -> bool {
                self.1.is_ours(e)
            }
            fn ask(&self, e: &str) {
                // while macOS waits for the person's answer
                assert_eq!(self.0.make_default(&self.1, true), Outcome::StillAsking);
                self.2.set(self.2.get() + 1);
                self.1.ask(e);
            }
        }
        let gate = Asking::new();
        let s = Open(&gate, Fake::default(), Cell::new(0));
        assert_eq!(gate.make_default(&s, false), Outcome::Done(Some(true)));
        assert_eq!(s.2.get(), 2);
        assert_eq!(log(&s.1), ["mark", "exe", "msi"]);
        // answered: the button works again
        assert_eq!(gate.make_default(&s.1, true), Outcome::Done(Some(true)));
    }

    #[test]
    fn a_refusal_is_final_and_each_kind_stands_alone() {
        let f = Fake {
            refused: vec!["exe"],
            ..Fake::default()
        };
        assert_eq!(make_default(&f, false), Some(false));
        assert_eq!(log(&f), ["mark", "exe", "msi"]);
        assert!(f.is_ours("msi") && !f.is_ours("exe"));
        assert!(!is_due(&f));
        assert_eq!(make_default(&f, false), None);
    }

    #[test]
    fn nothing_is_asked_when_the_mark_cannot_be_saved() {
        let f = Fake {
            unsaved: true,
            ..Fake::default()
        };
        assert_eq!(make_default(&f, false), None);
        assert_eq!(log(&f), ["mark"]);
    }

    #[test]
    fn elsewhere_nothing_is_read_written_or_asked() {
        let f = Fake {
            elsewhere: true,
            ..Fake::default()
        };
        assert!(!is_due(&f));
        assert_eq!(make_default(&f, false), None);
        assert_eq!(make_default(&f, true), None);
        assert!(log(&f).is_empty());
    }

    #[test]
    fn only_the_installed_app_with_the_accounts_own_data_folder() {
        let is = |app: &str, home: &str, over: bool| {
            is_installed(
                Some(Path::new(app)),
                Path::new(home),
                over,
                Some(Path::new("/Users/me")),
            )
        };
        let app = "/Applications/VMMate.app";
        assert!(is(app, "/Users/me/.vmmate", false));
        assert!(is(
            "/Users/me/Applications/VMMate.app",
            "/Users/me/.vmmate",
            false
        ));
        // HOME changed, no VMMATE_HOME: the data folder is another one
        assert!(!is(app, "/tmp/test-home/.vmmate", false));
        assert!(!is(app, "/Users/me/.vmmate", true));
        assert!(!is(app, "/Users/me/other", false));
        for a in [
            "/Volumes/VMMate/VMMate.app",
            "/Users/me/Downloads/VMMate.app",
            "/Users/me/build/VMMate.app",
            "/Applications/vmmate-statusbar",
        ] {
            assert!(!is(a, "/Users/me/.vmmate", false), "{a}");
        }
        assert!(!is_installed(
            Some(Path::new(app)),
            Path::new("/Users/me/.vmmate"),
            false,
            None
        ));
        assert!(!is_installed(
            None,
            Path::new("/Users/me/.vmmate"),
            false,
            Some(Path::new("/Users/me"))
        ));
    }
}

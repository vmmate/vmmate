//! What a store client's first start shows, from the controller's `windows` result: nothing yet,
//! its updater (any other window), its sign-in window, or its home window (signed in already).
//! Pure, so recorded window lists test it.

use serde_json::Value;

use crate::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// No window yet.
    Starting,
    /// A window that is neither the sign-in nor the home window: the bootstrapper's update
    /// progress, a splash.
    Updating,
    /// The sign-in window: the person signs in there.
    SignIn,
    /// The home window at its full size: a client signed in from an earlier session.
    Home,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Updating => "updating",
            Phase::SignIn => "sign_in",
            Phase::Home => "home",
        }
    }
}

/// Width and height of a `rect` (`[left, top, right, bottom]`), when it has four numbers.
fn size(w: &Value) -> Option<(i64, i64)> {
    let r: Vec<i64> = w["rect"]
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    match r.as_slice() {
        [l, t, r, b] => Some((r.saturating_sub(*l), b.saturating_sub(*t))),
        _ => None,
    }
}

fn title(w: &Value) -> &str {
    w["title"].as_str().unwrap_or("").trim()
}

/// The phase `windows` (the tool's result: `{"windows": [...]}`) shows. A sign-in window wins
/// over everything else (Steam keeps its small updater window hidden, not closed); the home
/// window counts only at the client's home size (Steam's updater is also titled "Steam").
pub fn phase(store: &Store, windows: &Value) -> Phase {
    let list = windows["windows"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if list.iter().any(|w| title(w) == store.signin_title) {
        return Phase::SignIn;
    }
    let (mw, mh) = store.home_min;
    if list
        .iter()
        .any(|w| title(w) == store.home_title && size(w).is_some_and(|(x, y)| x >= mw && y >= mh))
    {
        return Phase::Home;
    }
    if list.is_empty() {
        Phase::Starting
    } else {
        Phase::Updating
    }
}

/// Whether a `status` result says the environment still runs something.
pub fn running(status: &Value) -> bool {
    matches!(
        status["status"][0]["state"].as_str().unwrap_or(""),
        "running" | "spawning" | "created" | "background"
    )
}

/// "app exited early with code N": N, when the message ends that way.
pub fn early_exit_code(message: &str) -> Option<u64> {
    message
        .trim_end()
        .rsplit_once("with code ")
        .and_then(|(_, n)| n.trim().parse().ok())
}

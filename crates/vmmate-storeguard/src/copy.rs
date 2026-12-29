//! What the person reads. Plain words, the store's own name, no jargon (no "snapshot",
//! "fingerprint" or "environment").

use crate::health::Broken;

pub const ROLL_BACK: &str = "Roll back";
pub const KEEP: &str = "Keep this version";

/// The title of the question and of the notice.
pub fn title(store: &str) -> String {
    format!("{store} updated itself and stopped working")
}

/// Asks before a rollback.
pub fn ask(store: &str, why: &Broken) -> String {
    format!(
        "After its update, {store} {}. VMMate kept the version that worked. Roll back to it? \
         Your games, saves and sign-in stay as they are.",
        why.says()
    )
}

/// Tells after a rollback; `pinned_days` when the store is kept on that version.
pub fn rolled_back(store: &str, why: &Broken, pinned_days: Option<u64>) -> String {
    let next = match pinned_days {
        Some(d) => format!(
            " VMMate keeps {store} on this version for {d} days, until a VMMate update fixes the new one."
        ),
        None => format!(
            " {store} may update again when it starts; if that breaks it again, VMMate rolls it back again."
        ),
    };
    format!(
        "After its update, {store} {}. VMMate put back the version that worked; your games, saves \
         and sign-in are as they were. Open {store} again.{next}",
        why.says()
    )
}

/// Tells that an update broke the client and there is no earlier version to put back.
pub fn no_rollback(store: &str, why: &Broken) -> String {
    format!(
        "After its update, {store} {}. VMMate has no earlier version of it to put back this time.",
        why.says()
    )
}

/// Tells that a rollback failed (nothing was changed when it says so).
pub fn failed(store: &str, unchanged: bool) -> String {
    if unchanged {
        format!("VMMate could not put back the earlier version of {store}. Nothing was changed.")
    } else {
        format!(
            "VMMate could not finish putting back the earlier version of {store}. It finishes the \
             next time {store} opens."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_people_read() {
        let b = Broken::NoWindow {
            waited_s: 180,
            exited: false,
        };
        assert_eq!(
            title("Battle.net"),
            "Battle.net updated itself and stopped working"
        );
        let a = ask("Battle.net", &b);
        assert!(
            a.starts_with("After its update, Battle.net its window does not open"),
            "{a}"
        );
        let r = rolled_back("Steam", &b, Some(14));
        assert!(r.contains("for 14 days"), "{r}");
        let r = rolled_back(
            "Epic Games Launcher",
            &Broken::CrashLoop { crashes: 3 },
            None,
        );
        assert!(r.contains("Epic Games Launcher keeps crashing"), "{r}");
        for t in [
            a,
            r,
            failed("GOG Galaxy", true),
            failed("GOG Galaxy", false),
            no_rollback("EA app", &b),
        ] {
            for w in ["snapshot", "fingerprint", "environment", "prefix"] {
                assert!(!t.to_lowercase().contains(w), "{t}");
            }
        }
    }
}

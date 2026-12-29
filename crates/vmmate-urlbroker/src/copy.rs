//! Every sentence the person sees from the broker. The status bar's copy tests check these too.

use crate::url::Refusal;

pub const PROMPT_TITLE: &str = "Open this page in your browser?";
pub const OPEN: &str = "Open";
pub const CANCEL: &str = "Cancel";

/// The prompt for a link whose host is not the launcher's own: who asks, and the full host.
pub fn prompt_body(app: Option<&str>, host: &str) -> String {
    format!(
        "{} wants to open a page on\n\n{host}\n\nOpen it only if you expected this.",
        app.unwrap_or("A Windows app")
    )
}

pub const REFUSED_TITLE: &str = "A link wasn't opened";

/// Why a link was not opened, for the notice (at most one per 10 minutes).
pub fn refused_body(reason: Refusal) -> &'static str {
    match reason {
        Refusal::Scheme => "Only secure web links (https) open in your browser.",
        Refusal::Host => {
            "Links to this Mac, your local network or a numeric address don't open in your browser."
        }
        Refusal::Syntax | Refusal::Length => {
            "The link isn't a web address your browser can open safely."
        }
    }
}

pub const SIGNIN_TITLE: &str = "Finish signing in in your browser";
pub const SIGNIN_DONE_TITLE: &str = "Signed in";
pub const SIGNIN_NOT_BACK_TITLE: &str = "Sign-in didn't finish";

/// While a launcher's browser sign-in runs (LS4): where the page is, that its email code or check
/// is finished there, and, for a page that calls back from its script, the browser's local network
/// question. `other`: the browser it opened in instead of Safari; `may_fail`: Safari is the
/// default and no other browser is installed.
pub fn signin_started(
    app: &str,
    script: bool,
    other: Option<&str>,
    may_fail: bool,
) -> (&'static str, String) {
    let mut b = match other {
        Some(browser) => format!(
            "Safari can't pass this sign-in back to {app}, so its page opened in {browser}."
        ),
        None => format!("The {app} sign-in page is open in your browser."),
    };
    b.push_str(" If it asks for a code from your email or shows a check, finish it there.");
    if script {
        b.push_str(&format!(
            " If the browser asks whether the page may connect to devices on your local network, \
             choose Allow: that is how {app} receives your sign-in."
        ));
    } else {
        b.push_str(&format!(" {app} continues by itself when you're done."));
    }
    if may_fail {
        b.push_str(&format!(
            " If {app} doesn't continue after you sign in, install Google Chrome or Firefox and \
             start the sign-in again in {app}."
        ));
    }
    (SIGNIN_TITLE, b)
}

/// The launcher answered the browser's sign-in.
pub fn signin_done(app: &str) -> (&'static str, String) {
    (
        SIGNIN_DONE_TITLE,
        format!("{app} received your sign-in. You can close the browser tab."),
    )
}

/// The sign-in ended without the launcher answering. `seen`: browser connections that reached it.
pub fn signin_not_back(app: &str, script: bool, seen: usize) -> (&'static str, String) {
    let mut b = format!("{app} didn't receive your sign-in.");
    if script && seen == 0 {
        b.push_str(
            " If your browser asked whether the page may connect to devices on your local \
             network, choose Allow next time.",
        );
    }
    b.push_str(&format!(" Start the sign-in again in {app}."));
    (SIGNIN_NOT_BACK_TITLE, b)
}

/// Another Mac app holds the port the launcher waits on.
pub fn signin_port_busy(app: &str) -> (&'static str, String) {
    (
        SIGNIN_NOT_BACK_TITLE,
        format!(
            "Another app on this Mac is using the connection {app} needs for your sign-in. Quit \
             other game launchers, then start the sign-in again in {app}."
        ),
    )
}

/// Every fixed sentence and a sample of each formatted one (for word guards).
pub fn all_samples() -> Vec<String> {
    let mut v: Vec<String> = [PROMPT_TITLE, OPEN, CANCEL, REFUSED_TITLE]
        .iter()
        .map(|s| s.to_string())
        .collect();
    v.push(prompt_body(None, "accounts.example.com"));
    v.push(prompt_body(Some("Battle.net"), "accounts.example.com"));
    for r in [
        Refusal::Scheme,
        Refusal::Host,
        Refusal::Syntax,
        Refusal::Length,
    ] {
        v.push(refused_body(r).to_string());
    }
    for (script, other, may_fail) in [
        (true, None, false),
        (true, Some("Google Chrome"), false),
        (true, None, true),
        (false, None, false),
    ] {
        let (t, b) = signin_started("Battle.net", script, other, may_fail);
        v.push(t.to_string());
        v.push(b);
    }
    for (t, b) in [
        signin_done("Battle.net"),
        signin_not_back("Battle.net", true, 0),
        signin_not_back("Epic Games Launcher", false, 2),
        signin_port_busy("Battle.net"),
    ] {
        v.push(t.to_string());
        v.push(b);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_shows_the_host_and_who_asks() {
        let b = prompt_body(Some("Battle.net"), "xn--bcher-kva.example");
        assert!(b.starts_with("Battle.net wants"));
        assert!(b.contains("\n\nxn--bcher-kva.example\n\n"));
        assert!(prompt_body(None, "a.com").starts_with("A Windows app"));
    }

    #[test]
    fn sign_in_steps_name_the_app_and_what_is_left() {
        let (t, b) = signin_started("Battle.net", true, Some("Firefox"), false);
        assert_eq!(t, SIGNIN_TITLE);
        assert!(
            b.starts_with("Safari can't pass this sign-in back to Battle.net"),
            "{b}"
        );
        assert!(b.contains("opened in Firefox."), "{b}");
        assert!(b.contains("code from your email"), "{b}");
        assert!(b.contains("choose Allow"), "{b}");
        assert!(!b.contains("install Google Chrome"), "{b}");
        let (_, b) = signin_started("Epic Games Launcher", false, None, false);
        assert!(b.contains("continues by itself"), "{b}");
        assert!(!b.contains("local network"), "{b}");
        let (_, b) = signin_started("Battle.net", true, None, true);
        assert!(b.contains("install Google Chrome or Firefox"), "{b}");
        for (_, s) in [
            signin_started("Battle.net", true, None, true),
            signin_not_back("Battle.net", true, 0),
            signin_port_busy("Battle.net"),
        ] {
            assert!(!s.contains("  ") && !s.contains('\n'), "{s:?}");
        }
    }

    #[test]
    fn no_jargon() {
        for t in all_samples() {
            let l = t.to_lowercase();
            for w in [
                "environment",
                "prefix",
                "wine",
                "sandbox",
                "vmmate",
                "broker",
                "url",
            ] {
                assert!(!l.contains(w), "{w:?} in {t:?}");
            }
        }
    }
}

//! Sign-ins that finish (block LS4, url-broker.md §16): which browser a launcher's sign-in page
//! opens in, and what the person is told while the sign-in runs and when it ends.
//!
//! A browser sign-in comes back to its launcher in one of two ways ([`Return`]). Battle.net's page
//! calls the loopback port from its script: first `https://localbattle.net:<port>`, then
//! `http://127.0.0.1:<port>` (url-broker.md §0). Safari 26.4.1 completes neither (Blizzard forums
//! t/58760: the TLS attempt fails and the http one is blocked as mixed content), and Chrome 142+,
//! Edge 143+ and Firefox 151+ first ask the person whether the page may reach devices on the local
//! network (Local Network Access). Epic v2 redirects the whole tab to `http://127.0.0.1:<port>`,
//! which every browser follows without asking. Email codes, authenticator codes and CAPTCHAs are
//! all on the vendor's page in the Mac browser, so the person finishes them there; the broker only
//! says so, and says whether the launcher got the sign-in back.

use std::path::{Path, PathBuf};

use crate::launchers::Launcher;
use crate::relay::Outcome;

/// How a launcher's sign-in page returns to its loopback port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Return {
    /// The page's script calls the port (Battle.net): browsers ask about the local network, and
    /// Safari does not complete it.
    Script,
    /// The page sends the tab to the port (Epic v2).
    Redirect,
}

/// The return of a launcher with a pinned loopback callback; None for the others (no relay).
pub fn return_of(l: &Launcher) -> Option<Return> {
    if l.callback_paths.is_empty() {
        return None;
    }
    Some(match l.id {
        "battlenet" => Return::Script,
        _ => Return::Redirect,
    })
}

/// Safari's bundle ids (the release and the Technology Preview).
pub const SAFARI: &[&str] = &["com.apple.Safari", "com.apple.SafariTechnologyPreview"];

/// Browsers that complete a [`Return::Script`] sign-in once the person allows local network
/// access, tried in this order when Safari is the default: bundle id, the name the person knows,
/// and the Apple Team ID of the vendor that signs it (checked before every launch, [`pick_app`]).
pub const SCRIPT_BROWSERS: &[(&str, &str, &str)] = &[
    ("com.google.Chrome", "Google Chrome", "EQHXZ8M8AV"),
    ("org.mozilla.firefox", "Firefox", "43AQ936H96"),
    ("com.microsoft.edgemac", "Microsoft Edge", "UBF8T346G9"),
    ("com.brave.Browser", "Brave", "KL8N8XSYF4"),
];

/// The only folders a sign-in browser is launched from. LaunchServices registers any bundle it
/// finds, a guest-written one in a granted folder included, so a bundle id alone does not name a
/// trusted app: the broker launches an exact path under one of these, never
/// `open -b`.
pub const APP_ROOTS: &[&str] = &["/Applications", "/System/Applications"];

/// The code requirement a script browser's bundle must satisfy: an Apple-anchored Developer ID
/// signature, under the bundle id, by the vendor's team. None for a bundle id vmmate does not
/// name.
pub fn requirement(bundle: &str) -> Option<String> {
    let &(id, _, team) = SCRIPT_BROWSERS.iter().find(|(b, _, _)| *b == bundle)?;
    Some(format!(
        "anchor apple generic and identifier \"{id}\" \
         and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
         and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
         and certificate leaf[subject.OU] = \"{team}\""
    ))
}

/// The bundle to launch for the script browser `bundle`, among the app paths LaunchServices lists
/// for it (`candidates`, in its order): the first that is an `.app` directory under one of
/// `roots` ([`APP_ROOTS`]), reached through no symlink and no `..`, whose code signature
/// satisfies [`requirement`] (`verify`: the bundle path and the requirement text; the Security
/// framework on the Mac). None when no candidate passes or the bundle id is not a script browser.
pub fn pick_app<P: AsRef<Path>>(
    bundle: &str,
    candidates: &[PathBuf],
    roots: &[P],
    verify: impl Fn(&Path, &str) -> bool,
) -> Option<PathBuf> {
    let req = requirement(bundle)?;
    candidates
        .iter()
        .find(|p| app_path_ok(p, roots) && verify(p, &req))
        .cloned()
}

/// `p` is an absolute `.app` directory strictly inside one of `roots`, written without `.` or
/// `..`, and no component of it (the bundle and the roots included) is a symlink: the path the
/// file system resolves it to is the path itself.
fn app_path_ok<P: AsRef<Path>>(p: &Path, roots: &[P]) -> bool {
    use std::path::Component;
    if !p.is_absolute()
        || p.extension().is_none_or(|e| e != "app")
        || p.components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
        || !roots.iter().any(|r| p.starts_with(r) && p != r.as_ref())
    {
        return false;
    }
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
        && std::fs::canonicalize(p).is_ok_and(|c| c == p)
}

/// Whether Safari completes a [`Return::Script`] sign-in. Not on Safari 26.4.1 (t/58760,
/// 2026-06-30). WebKit PR 65914 (a battle.net loopback quirk, merged 2026-06-10) may have changed
/// that: the Mac pass signs in once with the Safari of macOS 27 and flips this if the sign-in
/// comes back.
pub const SAFARI_COMPLETES_SCRIPT: bool = false;

/// Where a sign-in page opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Browser {
    /// The default browser.
    Default,
    /// Another installed browser, because the default (Safari) cannot complete this sign-in.
    Other {
        bundle: &'static str,
        name: &'static str,
    },
    /// The default browser, which may not complete it, and no other browser is installed.
    DefaultMayFail,
}

impl Browser {
    /// For the log: the bundle id of the browser used, or how the default was chosen.
    pub fn code(self) -> &'static str {
        match self {
            Browser::Default => "default",
            Browser::Other { bundle, .. } => bundle,
            Browser::DefaultMayFail => "default_may_fail",
        }
    }
}

/// The browser for a sign-in that returns by `ret`, given the default browser's bundle id (None
/// when the Mac could not say) and which bundle ids are installed.
pub fn choose(ret: Return, default: Option<&str>, installed: impl Fn(&str) -> bool) -> Browser {
    let safari = default.is_some_and(|d| SAFARI.iter().any(|s| s.eq_ignore_ascii_case(d)));
    if ret == Return::Redirect || !safari || SAFARI_COMPLETES_SCRIPT {
        return Browser::Default;
    }
    SCRIPT_BROWSERS
        .iter()
        .find(|(bundle, _, _)| installed(bundle))
        .map_or(Browser::DefaultMayFail, |&(bundle, name, _)| {
            Browser::Other { bundle, name }
        })
}

/// A sign-in in progress: its return and its browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignIn {
    pub ret: Return,
    pub browser: Browser,
}

/// What the person sees at one step: a title and a body.
pub type Notice = (&'static str, String);

/// When the relay is listening: where the page is and what is left for the person.
pub fn started(app: &str, s: SignIn) -> Notice {
    let other = match s.browser {
        Browser::Other { name, .. } => Some(name),
        _ => None,
    };
    crate::copy::signin_started(
        app,
        s.ret == Return::Script,
        other,
        s.browser == Browser::DefaultMayFail,
    )
}

/// When the relay ended (`seen`: browser connections it relayed): whether the launcher got the
/// sign-in. None when nothing needs saying: the relay was stopped, or the launcher stopped
/// waiting before any browser came back (the person cancelled in the launcher).
pub fn ended(app: &str, s: SignIn, o: Outcome, seen: usize) -> Option<Notice> {
    match o {
        Outcome::Answered => Some(crate::copy::signin_done(app)),
        Outcome::Stopped => None,
        Outcome::GuestGone if seen == 0 => None,
        Outcome::Expired | Outcome::Capped | Outcome::Refused | Outcome::GuestGone => Some(
            crate::copy::signin_not_back(app, s.ret == Return::Script, seen),
        ),
    }
}

/// When the relay could not take the port the launcher listens on (another Mac app holds it).
pub fn port_busy(app: &str) -> Notice {
    crate::copy::signin_port_busy(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launchers::{LAUNCHERS, by_id};

    /// Domains of sign-in checks (CAPTCHA and anti-bot services) that launcher sign-in pages load,
    /// matched by whole labels (test-only, so the release privacy gate sees no host the controller never
    /// contacts). A launcher's in-client sign-in (Battle.net's "Welcome back", Epic
    /// v1's CEF page) fails quietly when its egress list refuses one, so a vendor's list takes one
    /// exact host from a refused event of that vendor's sign-in, by our decision, and records it
    /// in [`ALLOWED_CHECKS`]. scripts/signin-gaps.py reads this list and names the refused ones after
    /// a sign-in. A sign-in in the Mac browser needs none of them through egress.
    pub(crate) const CHECK_PROVIDERS: &[&str] = &[
        "hcaptcha.com",
        "recaptcha.net",
        "www.gstatic.com",
        "google.com",
        "datadome.co",
        "captcha-delivery.com",
        "arkoselabs.com",
        "funcaptcha.com",
        "challenges.cloudflare.com",
        "perimeterx.net",
        "px-cdn.net",
        "px-cloud.net",
        "geetest.com",
        "kasada.io",
        "incapsula.com",
    ];

    /// The sign-in check hosts each vendor's egress list allows, with the decision behind each
    /// (VMMate egress/mod.rs carries the evidence beside the entry).
    const ALLOWED_CHECKS: &[(&str, &str)] = &[
        // js.hcaptcha.com refused, "Failed to initialize CAPTCHA" (11-05)
        ("epic", "hcaptcha.com"),
        // refused x2 before UAuth errorCode=1310 (decided 11-08)
        ("battlenet", "js.datadome.co"),
        // the Social Club CAPTCHA did not load (decided 11-05)
        ("rockstar", "recaptcha.net"),
        // GOG's email login and sign-up (decided 11-05)
        ("gog", "recaptcha.net"),
        ("gog", "www.gstatic.com"),
    ];

    /// Every sign-in check host in a vendor's egress list is one recorded in [`ALLOWED_CHECKS`],
    /// and each recorded one is still there: no CAPTCHA or anti-bot service reaches a launcher's
    /// list without a decision, and none is a whole provider domain wider than the decision.
    #[test]
    fn sign_in_checks_in_egress_lists_are_decided() {
        let under = |h: &str, d: &str| h == d || h.ends_with(&format!(".{d}"));
        let mut vendors: Vec<&str> = LAUNCHERS.iter().map(|l| l.vendor).collect();
        vendors.dedup();
        for v in vendors {
            let hosts = crate::launchers::tests::egress_hosts(v);
            for h in &hosts {
                let check = CHECK_PROVIDERS.iter().any(|d| under(h, d) || under(d, h));
                if check {
                    assert!(
                        ALLOWED_CHECKS.contains(&(v, h.as_str())),
                        "{v}: {h} is a sign-in check host without a recorded decision"
                    );
                }
            }
            for (_, h) in ALLOWED_CHECKS.iter().filter(|(av, _)| *av == v) {
                assert!(
                    hosts.iter().any(|x| x == h),
                    "{v}: {h} left its egress list"
                );
            }
        }
        for (_, h) in ALLOWED_CHECKS {
            assert!(CHECK_PROVIDERS.iter().any(|d| under(h, d)), "{h}");
        }
    }

    #[test]
    fn every_relayed_launcher_has_a_return() {
        for l in LAUNCHERS {
            assert_eq!(
                return_of(l).is_some(),
                !l.callback_paths.is_empty(),
                "{}",
                l.id
            );
        }
        assert_eq!(return_of(by_id("battlenet").unwrap()), Some(Return::Script));
        assert_eq!(return_of(by_id("epic-v2").unwrap()), Some(Return::Redirect));
        assert_eq!(return_of(by_id("epic").unwrap()), None);
        assert_eq!(return_of(by_id("gog").unwrap()), None);
    }

    #[test]
    fn safari_hands_a_script_sign_in_to_another_browser() {
        let none = |_: &str| false;
        let chrome = |b: &str| b == "com.google.Chrome";
        let firefox_edge = |b: &str| b == "org.mozilla.firefox" || b == "com.microsoft.edgemac";
        let s = Some("com.apple.Safari");
        assert_eq!(
            choose(Return::Script, s, chrome),
            Browser::Other {
                bundle: "com.google.Chrome",
                name: "Google Chrome"
            }
        );
        assert_eq!(
            choose(Return::Script, Some("COM.APPLE.SAFARI"), firefox_edge),
            Browser::Other {
                bundle: "org.mozilla.firefox",
                name: "Firefox"
            }
        );
        assert_eq!(
            choose(
                Return::Script,
                Some("com.apple.SafariTechnologyPreview"),
                none
            ),
            Browser::DefaultMayFail
        );
        // another default, an unknown default, or a redirect sign-in: the default browser
        for d in [Some("com.google.Chrome"), Some("org.mozilla.firefox"), None] {
            assert_eq!(choose(Return::Script, d, chrome), Browser::Default, "{d:?}");
        }
        assert_eq!(choose(Return::Redirect, s, chrome), Browser::Default);
        assert_eq!(Browser::Default.code(), "default");
        assert_eq!(
            choose(Return::Script, s, chrome).code(),
            "com.google.Chrome"
        );
    }

    /// A scratch tree for [`pick_app`]: `root` stands for /Applications (canonical, so no
    /// symlink above it), `elsewhere` for a granted folder the guest writes.
    #[cfg(unix)]
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("vmmate-urlbroker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("Applications")).unwrap();
        std::fs::create_dir_all(base.join("Users/me/Granted")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        (base.join("Applications"), base.join("Users/me/Granted"))
    }

    /// A fake code signature check: `signed` holds each bundle's signing identifier and team, and
    /// a bundle passes when the requirement names exactly those.
    #[cfg(unix)]
    fn signed_by<'a>(
        signed: &'a [(&'a Path, &'a str, &'a str)],
    ) -> impl Fn(&Path, &str) -> bool + 'a {
        move |p, req| {
            signed.iter().any(|&(sp, id, team)| {
                sp == p
                    && req.contains(&format!("identifier \"{id}\" "))
                    && req.ends_with(&format!("certificate leaf[subject.OU] = \"{team}\""))
            })
        }
    }

    #[test]
    fn script_browsers_have_a_vendor_requirement() {
        for (b, _, team) in SCRIPT_BROWSERS {
            let r = requirement(b).unwrap();
            assert!(r.starts_with("anchor apple generic and identifier "), "{r}");
            assert!(
                r.contains(&format!("\"{b}\"")) && r.contains(&format!("\"{team}\"")),
                "{r}"
            );
            assert_eq!(team.len(), 10, "{b}");
        }
        assert!(requirement("com.apple.Safari").is_none());
        assert!(requirement("com.evil.Chrome").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn the_signed_browser_under_applications_is_picked() {
        let (root, _) = scratch("ok");
        let chrome = root.join("Google Chrome.app");
        std::fs::create_dir(&chrome).unwrap();
        let signed = [(chrome.as_path(), "com.google.Chrome", "EQHXZ8M8AV")];
        let got = pick_app(
            "com.google.Chrome",
            std::slice::from_ref(&chrome),
            &[&root],
            signed_by(&signed),
        );
        assert_eq!(got.as_deref(), Some(chrome.as_path()));
        // one folder down (/Applications/Browsers/...) is still under the root
        std::fs::create_dir_all(root.join("Browsers/Firefox.app")).unwrap();
        let ff = root.join("Browsers/Firefox.app");
        let signed = [(ff.as_path(), "org.mozilla.firefox", "43AQ936H96")];
        let got = pick_app(
            "org.mozilla.firefox",
            std::slice::from_ref(&ff),
            &[&root],
            signed_by(&signed),
        );
        assert_eq!(got.as_deref(), Some(ff.as_path()));
        // a bundle id vmmate does not name is never launched
        assert!(
            pick_app(
                "com.evil.app",
                std::slice::from_ref(&chrome),
                &[&root],
                |_, _| true
            )
            .is_none()
        );
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_browser_outside_applications_is_refused() {
        let (root, granted) = scratch("path");
        let planted = granted.join("Google Chrome.app");
        std::fs::create_dir(&planted).unwrap();
        std::fs::create_dir(root.join("Google Chrome.app")).unwrap();
        // even with a valid vendor signature: wrong folder
        let signed = [(planted.as_path(), "com.google.Chrome", "EQHXZ8M8AV")];
        let pick = |c: PathBuf| pick_app("com.google.Chrome", &[c], &[&root], signed_by(&signed));
        assert!(pick(planted.clone()).is_none());
        // into the root and out again, the root itself, a relative path, a sibling of the root
        // whose name starts with it, a file named .app, and an app that does not exist
        let dotdot = root.join("..").join("Users/me/Granted/Google Chrome.app");
        let sibling = root.with_file_name("ApplicationsX");
        std::fs::create_dir_all(sibling.join("Google Chrome.app")).unwrap();
        std::fs::write(root.join("File.app"), b"").unwrap();
        for c in [
            dotdot,
            root.clone(),
            PathBuf::from("Applications/Google Chrome.app"),
            sibling.join("Google Chrome.app"),
            root.join("File.app"),
            root.join("Missing.app"),
            root.join("Google Chrome"),
        ] {
            assert!(
                pick_app(
                    "com.google.Chrome",
                    std::slice::from_ref(&c),
                    &[&root],
                    |_, _| true
                )
                .is_none(),
                "{c:?}"
            );
        }
        // the planted bundle is listed first: the real one after it is the one launched
        let real = root.join("Google Chrome.app");
        let signed = [
            (planted.as_path(), "com.google.Chrome", "EQHXZ8M8AV"),
            (real.as_path(), "com.google.Chrome", "EQHXZ8M8AV"),
        ];
        let got = pick_app(
            "com.google.Chrome",
            &[planted.clone(), real.clone()],
            &[&root],
            signed_by(&signed),
        );
        assert_eq!(got, Some(real));
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_browser_signed_by_another_team_is_refused() {
        let (root, _) = scratch("team");
        let chrome = root.join("Google Chrome.app");
        std::fs::create_dir(&chrome).unwrap();
        let c = std::slice::from_ref(&chrome);
        // another team's signature, an ad-hoc or missing one, and Mozilla's on a bundle claiming
        // to be Chrome
        for (id, team) in [
            ("com.google.Chrome", "ABCDE12345"),
            ("com.google.Chrome", ""),
            ("com.google.Chrome", "43AQ936H96"),
            ("org.mozilla.firefox", "EQHXZ8M8AV"),
        ] {
            let signed = [(chrome.as_path(), id, team)];
            assert!(
                pick_app("com.google.Chrome", c, &[&root], signed_by(&signed)).is_none(),
                "{id} {team}"
            );
        }
        assert!(pick_app("com.google.Chrome", c, &[&root], |_, _| false).is_none());
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_browser_is_refused() {
        use std::os::unix::fs::symlink;
        let (root, granted) = scratch("link");
        let planted = granted.join("Chrome.app");
        std::fs::create_dir(&planted).unwrap();
        // the bundle itself is a link into the granted folder
        let link = root.join("Google Chrome.app");
        symlink(&planted, &link).unwrap();
        // a folder under the root is a link into the granted folder
        symlink(&granted, root.join("Browsers")).unwrap();
        let via_dir = root.join("Browsers/Chrome.app");
        let signed = [
            (link.as_path(), "com.google.Chrome", "EQHXZ8M8AV"),
            (via_dir.as_path(), "com.google.Chrome", "EQHXZ8M8AV"),
            (planted.as_path(), "com.google.Chrome", "EQHXZ8M8AV"),
        ];
        for c in [link.clone(), via_dir.clone()] {
            assert!(
                pick_app(
                    "com.google.Chrome",
                    std::slice::from_ref(&c),
                    &[&root],
                    signed_by(&signed)
                )
                .is_none(),
                "{c:?}"
            );
        }
        std::fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_end_of_a_sign_in_is_told_once_and_only_when_it_matters() {
        let s = SignIn {
            ret: Return::Script,
            browser: Browser::Default,
        };
        let (t, b) = ended("Battle.net", s, Outcome::Answered, 2).unwrap();
        assert_eq!(t, crate::copy::SIGNIN_DONE_TITLE);
        assert!(b.starts_with("Battle.net received your sign-in"), "{b}");
        assert!(ended("Battle.net", s, Outcome::Stopped, 3).is_none());
        assert!(ended("Battle.net", s, Outcome::GuestGone, 0).is_none());
        for o in [
            Outcome::Expired,
            Outcome::Capped,
            Outcome::Refused,
            Outcome::GuestGone,
        ] {
            let (t, _) = ended("Battle.net", s, o, 1).unwrap();
            assert_eq!(t, crate::copy::SIGNIN_NOT_BACK_TITLE, "{o:?}");
        }
        // nothing came back to a script sign-in: the local network question is the likely cause
        let (_, b) = ended("Battle.net", s, Outcome::Expired, 0).unwrap();
        assert!(b.contains("local network"), "{b}");
        let r = SignIn {
            ret: Return::Redirect,
            browser: Browser::Default,
        };
        let (_, b) = ended("Epic Games Launcher", r, Outcome::Expired, 0).unwrap();
        assert!(!b.contains("local network"), "{b}");
    }
}

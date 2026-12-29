//! The fake OAuth test profile (block U3, docs/designs/url-broker.md §13): the one way the broker
//! opens a page that is not a vendor's without asking, for the Mac's 5-of-5 loopback sign-in
//! round trip without an interactive screen. It exists only
//!
//! - in builds with `cfg(any(debug_assertions, feature = "test-profile"))` ([`BUILT`]); in any other
//!   build [`TestProfile`] is an enum without variants, so no value of it, and so no test page, no
//!   recording opener and no `http` URL, can exist (scripts/package.sh builds release without the
//!   feature; a test reads it), and
//! - when the controller has both `VMMATE_URL_BROKER=1` and `VMMATE_URL_BROKER_TEST=1`
//!   ([`from_env`]); a build without it logs once and ignores the switch.
//!
//! With it on, the broker opens one page without asking: `http://127.0.0.1:<port>/authorize` on the
//! port the controller names ([`PORT_VAR`], default [`DEFAULT_PORT`]), where scripts/fake-oauth.py
//! serves, every part plain ([`crate::policy::decide`]'s allowlist) except a loopback
//! `redirect_uri` on a [`CALLBACK_PATHS`] path, which gets the relay. Every other URL is decided as
//! before. And the broker's Mac side is the [`recorder`]: nothing reaches LaunchServices or the
//! person's screen. It logs each URL to `test-opener.jsonl` in the broker directory and plays the
//! browser for the test page only: one GET of the page, one redirect followed to the relayed
//! loopback callback, 2 s in all, 16 KiB read at most.

use crate::launchers::Launcher;
use crate::policy::Verdict;
use crate::url::Url;

/// The URL broker's own switch (VMMate's urlbroker::SWITCH).
pub const BROKER_SWITCH: &str = "VMMATE_URL_BROKER";
/// The test profile's switch: `1` turns it on, with [`BROKER_SWITCH`], in a build that has it.
pub const SWITCH: &str = "VMMATE_URL_BROKER_TEST";
/// The fake OAuth server's port on the Mac (127.0.0.1), when not [`DEFAULT_PORT`].
pub const PORT_VAR: &str = "VMMATE_URL_BROKER_TEST_PORT";
pub const DEFAULT_PORT: u16 = 47_820;
/// The broker's command-line option naming the port.
pub const ARG: &str = "--test-profile";
/// Whether this build has the test profile.
pub const BUILT: bool = cfg!(any(debug_assertions, feature = "test-profile"));
/// The one page path that opens.
pub const PAGE_PATH: &str = "/authorize";
/// The callback paths the relay carries (RFC 8252 §7.3 loopback redirect).
pub const CALLBACK_PATHS: &[&str] = &["/callback/"];
/// The recording opener's log, in the broker directory.
pub const OPENER_LOG: &str = "test-opener.jsonl";
/// The browser the recorder plays gives up after this long, page and callback together.
pub const PLAY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// It reads at most this many bytes of each answer.
pub const MAX_ANSWER: usize = 16 * 1024;

/// The profile's rules as a launcher (no install path, no page host: nothing of a vendor's).
pub const LAUNCHER: Launcher = Launcher {
    id: "fake-oauth",
    vendor: "fake-oauth",
    display: "Fake OAuth (test)",
    pinned: &[],
    loopback_aliases: &[],
    callback_paths: CALLBACK_PATHS,
    pages: &[],
};

/// The test profile of one broker: the fake OAuth server's port.
#[cfg(any(debug_assertions, feature = "test-profile"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestProfile {
    port: u16,
}

/// Not in this build: no value exists.
#[cfg(not(any(debug_assertions, feature = "test-profile")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestProfile {}

impl TestProfile {
    /// The fake OAuth server's port.
    pub fn port(&self) -> u16 {
        #[cfg(any(debug_assertions, feature = "test-profile"))]
        {
            self.port
        }
        #[cfg(not(any(debug_assertions, feature = "test-profile")))]
        {
            match *self {}
        }
    }
}

/// What the switches say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolved {
    /// [`SWITCH`] is not `1`.
    Off,
    /// [`SWITCH`] is `1` but the profile does not apply (logged once).
    Ignored(&'static str),
    /// On, for this port.
    On(u16),
}

/// The switches' verdict: [`SWITCH`] `test`, [`BROKER_SWITCH`] `broker`, [`PORT_VAR`] `port`, in a
/// build that has the profile when `built`.
pub fn resolve(
    broker: Option<&str>,
    test: Option<&str>,
    port: Option<&str>,
    built: bool,
) -> Resolved {
    if test != Some("1") {
        return Resolved::Off;
    }
    if !built {
        return Resolved::Ignored("this build has no test profile (debug builds only)");
    }
    if broker != Some("1") {
        return Resolved::Ignored("VMMATE_URL_BROKER is not 1");
    }
    match port {
        None => Resolved::On(DEFAULT_PORT),
        Some(p) => match p.parse::<u16>() {
            Ok(n)
                if n >= crate::policy::MIN_RELAY_PORT && p.bytes().all(|b| b.is_ascii_digit()) =>
            {
                Resolved::On(n)
            }
            _ => Resolved::Ignored("VMMATE_URL_BROKER_TEST_PORT is not a port from 1024"),
        },
    }
}

fn from_resolved(r: Resolved) -> Option<TestProfile> {
    match r {
        Resolved::Off => None,
        Resolved::Ignored(why) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                use std::io::Write as _;
                let _ = writeln!(std::io::stderr(), "vmmate: {SWITCH}=1 ignored: {why}");
            });
            None
        }
        #[cfg(any(debug_assertions, feature = "test-profile"))]
        Resolved::On(port) => Some(TestProfile { port }),
        #[cfg(not(any(debug_assertions, feature = "test-profile")))]
        Resolved::On(_) => None,
    }
}

/// The controller's test profile from its environment, or None.
pub fn from_env() -> Option<TestProfile> {
    let v = |k: &str| std::env::var(k).ok();
    from_resolved(resolve(
        v(BROKER_SWITCH).as_deref(),
        v(SWITCH).as_deref(),
        v(PORT_VAR).as_deref(),
        BUILT,
    ))
}

/// The broker's test profile from its [`ARG`] value (the controller passes it only when
/// [`from_env`] was on), or None; a build without the profile logs once.
pub fn from_arg(port: &str) -> Option<TestProfile> {
    from_resolved(resolve(Some("1"), Some("1"), Some(port), BUILT))
}

/// The URL when it is the profile's page form (`http://127.0.0.1:<port>/...`); None for every other
/// URL, which [`crate::url::parse`] then reads as before.
pub fn parse(t: &TestProfile, raw: &[u8]) -> Option<Url> {
    #[cfg(any(debug_assertions, feature = "test-profile"))]
    {
        crate::url::parse_test_page(raw, t.port).ok()
    }
    #[cfg(not(any(debug_assertions, feature = "test-profile")))]
    {
        let _ = raw;
        match *t {}
    }
}

/// The verdict for a URL [`parse`] read: Open, with a relay for the loopback callback it names
/// (never the fake server's own port), when it is the page on the profile's port, at
/// [`PAGE_PATH`], with every part plain but a pinned callback; Prompt otherwise.
pub fn decide(t: &TestProfile, u: &Url) -> Verdict {
    if u.is_test_page()
        && u.host() == "127.0.0.1"
        && u.port() == Some(t.port())
        && u.path() == PAGE_PATH
        && crate::policy::all_parts_safe(u, &LAUNCHER)
    {
        Verdict::Open {
            relay: crate::policy::loopback_port(u, &[], CALLBACK_PATHS)
                .filter(|l| l.port != t.port()),
        }
    } else {
        Verdict::Prompt
    }
}

/// The broker's Mac side under the profile: the [`recorder`] module's opener, logging to
/// [`OPENER_LOG`] in `dir`. `relay` is the port of the broker's running relay (0: none): the
/// played browser reaches a callback port only while the broker's own relay holds it, never a
/// Mac service that happens to listen there.
#[cfg(unix)]
pub fn recorder(
    t: &TestProfile,
    dir: &std::path::Path,
    relay: std::sync::Arc<std::sync::atomic::AtomicU16>,
) -> std::sync::Arc<dyn crate::server::Mac> {
    #[cfg(any(debug_assertions, feature = "test-profile"))]
    {
        std::sync::Arc::new(recorder::Recorder {
            port: t.port,
            log: dir.join(OPENER_LOG),
            relay,
        })
    }
    #[cfg(not(any(debug_assertions, feature = "test-profile")))]
    {
        let _ = (dir, relay);
        match *t {}
    }
}

#[cfg(all(unix, any(debug_assertions, feature = "test-profile")))]
mod recorder {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::{CALLBACK_PATHS, MAX_ANSWER, PAGE_PATH, PLAY_DEADLINE};
    use crate::log::{CAP, append_capped, json_str};
    use crate::server::Mac;

    /// The recording opener: logs, never opens a browser or shows anything; plays the browser
    /// for the test page only.
    pub(super) struct Recorder {
        pub(super) port: u16,
        pub(super) log: PathBuf,
        pub(super) relay: Arc<AtomicU16>,
    }

    fn now_ms() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    }

    pub(super) fn record(log: &std::path::Path, event: &str, fields: &[(&str, String)]) {
        let mut l = format!("{{\"ts_ms\":{},\"event\":{}", now_ms(), json_str(event));
        for (k, v) in fields {
            l.push_str(&format!(",{}:{v}", json_str(k)));
        }
        l.push('}');
        append_capped(log, &l, CAP);
    }

    /// One HTTP/1.1 GET of `target` (path and query) on 127.0.0.1:`port` by `deadline`; returns
    /// the status code and the Location header. At most [`MAX_ANSWER`] bytes are read.
    ///
    /// The guest chooses `target` (the test page's path and query, the callback's from the fake
    /// server's redirect), so this is a GET with a guest-chosen path to whatever listens on the
    /// port (accepted for a test profile): only 127.0.0.1, only
    /// the profile's port or the callback port the broker's own relay holds, printable ASCII only
    /// (no CR or LF, so one request line and no header injection), and only in a debug or
    /// `test-profile` build under both switches.
    pub(super) fn get(
        port: u16,
        target: &str,
        deadline: Instant,
    ) -> Result<(u16, Option<String>), &'static str> {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let left = || {
            let d = deadline.saturating_duration_since(Instant::now());
            (!d.is_zero()).then_some(d).ok_or("timeout")
        };
        let mut s = TcpStream::connect_timeout(&addr, left()?).map_err(|_| "connect")?;
        s.set_write_timeout(Some(left()?)).map_err(|_| "io")?;
        let req = format!(
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: vmmate-test-opener\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).map_err(|_| "write")?;
        let mut buf = Vec::with_capacity(1024);
        let mut chunk = [0u8; 2048];
        while buf.len() < MAX_ANSWER && !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            s.set_read_timeout(Some(left()?)).map_err(|_| "io")?;
            match s.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n.min(MAX_ANSWER - buf.len())]),
                Err(_) => return Err("timeout"),
            }
        }
        let head = String::from_utf8_lossy(&buf);
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or("");
        let code = status
            .strip_prefix("HTTP/1.1 ")
            .or_else(|| status.strip_prefix("HTTP/1.0 "))
            .and_then(|r| r.get(..3))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or("status")?;
        let location = lines.take_while(|l| !l.is_empty()).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("location")
                .then(|| v.trim().to_string())
        });
        Ok((code, location))
    }

    /// The path and query of a redirect to the relayed callback: exactly
    /// `http://127.0.0.1:<cb>` followed by a [`CALLBACK_PATHS`] path, printable ASCII.
    pub(super) fn callback_target(location: &str, cb: u16) -> Option<&str> {
        let rest = location.strip_prefix(&format!("http://127.0.0.1:{cb}"))?;
        (rest.len() <= crate::url::MAX_URL
            && rest.bytes().all(|b| b.is_ascii_graphic())
            && CALLBACK_PATHS.iter().any(|p| rest.starts_with(p)))
        .then_some(rest)
    }

    /// Play the browser: GET the page, follow its one redirect to the callback once the broker's
    /// relay holds the callback port (it binds after the open returns).
    fn play(
        port: u16,
        target: &str,
        cb: u16,
        relay: &AtomicU16,
        t0: Instant,
    ) -> Result<(u16, u128), &'static str> {
        let deadline = t0 + PLAY_DEADLINE;
        let (code, location) = get(port, target, deadline)?;
        if !(300..400).contains(&code) {
            return Err("page_not_redirect");
        }
        let location = location.ok_or("no_location")?;
        let next = callback_target(&location, cb).ok_or("redirect_not_callback")?;
        while relay.load(Ordering::Acquire) != cb {
            if Instant::now() >= deadline {
                return Err("no_relay");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (code, _) = get(cb, next, deadline)?;
        Ok((code, t0.elapsed().as_millis()))
    }

    impl Mac for Recorder {
        fn open(&self, url: &str) -> Result<(), String> {
            let t0 = Instant::now();
            let page = crate::url::parse_test_page(url.as_bytes(), self.port)
                .ok()
                .filter(|u| u.path() == PAGE_PATH);
            let cb = page.as_ref().and_then(|u| {
                crate::policy::loopback_port(u, &[], CALLBACK_PATHS)
                    .map(|l| l.port)
                    .filter(|p| *p != self.port)
            });
            let (Some(page), Some(cb)) = (page, cb) else {
                record(&self.log, "refused", &[("url", json_str(url))]);
                return Err("the test opener opens only the test page".into());
            };
            record(&self.log, "open", &[("url", json_str(url))]);
            let prefix = format!("http://127.0.0.1:{}", self.port);
            let target = page.to_open()[prefix.len()..].to_string();
            let (port, log, relay) = (self.port, self.log.clone(), self.relay.clone());
            std::thread::Builder::new()
                .name("url-test-browser".into())
                .spawn(move || match play(port, &target, cb, &relay, t0) {
                    Ok((code, ms)) => record(
                        &log,
                        "callback",
                        &[("status", code.to_string()), ("ms", ms.to_string())],
                    ),
                    Err(why) => record(&log, "play_failed", &[("reason", json_str(why))]),
                })
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        fn prompt(&self, _title: &str, body: &str) -> bool {
            record(&self.log, "prompt", &[("body", json_str(body))]);
            false
        }
        fn notice(&self, _title: &str, body: &str) {
            record(&self.log, "notice", &[("body", json_str(body))]);
        }
    }
}

/// A profile for `port` (tests of this crate only).
#[cfg(all(test, any(debug_assertions, feature = "test-profile")))]
pub(crate) fn for_test(port: u16) -> TestProfile {
    TestProfile { port }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches() {
        let r = |b: Option<&str>, t: Option<&str>, p: Option<&str>| resolve(b, t, p, true);
        assert_eq!(r(Some("1"), None, None), Resolved::Off);
        assert_eq!(r(Some("1"), Some("0"), None), Resolved::Off);
        assert_eq!(r(Some("1"), Some("yes"), None), Resolved::Off);
        assert!(matches!(r(None, Some("1"), None), Resolved::Ignored(_)));
        assert!(matches!(
            r(Some("0"), Some("1"), None),
            Resolved::Ignored(_)
        ));
        assert_eq!(r(Some("1"), Some("1"), None), Resolved::On(DEFAULT_PORT));
        assert_eq!(r(Some("1"), Some("1"), Some("50000")), Resolved::On(50000));
        for bad in ["80", "1023", "0", "65536", "+5000", "5000 ", "", "x"] {
            assert!(
                matches!(r(Some("1"), Some("1"), Some(bad)), Resolved::Ignored(_)),
                "{bad}"
            );
        }
        // a build without the profile ignores both switches
        assert!(matches!(
            resolve(Some("1"), Some("1"), None, false),
            Resolved::Ignored(_)
        ));
        assert_eq!(resolve(Some("1"), None, None, false), Resolved::Off);
    }

    /// A release build (`cargo test --release`, no feature) has no profile, whatever it is told.
    #[cfg(not(any(debug_assertions, feature = "test-profile")))]
    #[test]
    fn a_release_build_has_none() {
        const { assert!(!BUILT) };
        assert!(from_arg("47820").is_none());
        assert!(from_arg("47820").is_none(), "logged once, ignored again");
        assert!(matches!(
            resolve(Some("1"), Some("1"), Some("47820"), BUILT),
            Resolved::Ignored(_)
        ));
    }

    /// scripts/package.sh never builds the controller with the feature.
    #[test]
    fn package_never_enables_the_feature() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/package.sh");
        let s = std::fs::read_to_string(&p).expect("scripts/package.sh");
        assert!(
            s.contains("cargo build -q --release -p vmmate"),
            "package.sh moved"
        );
        for f in [
            "test-profile",
            "--all-features",
            "debug-assertions",
            "VMMATE_URL_BROKER_TEST",
        ] {
            assert!(!s.contains(f), "package.sh names {f}");
        }
        // and the release profile keeps debug assertions off
        let ws = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"),
        )
        .unwrap();
        assert!(
            !ws.contains("debug-assertions"),
            "a profile sets debug-assertions"
        );
    }

    #[cfg(any(debug_assertions, feature = "test-profile"))]
    mod on {
        use super::super::*;
        use crate::policy::Loopback;

        const P: u16 = 47_820;

        fn page(tail: &str) -> String {
            format!("http://127.0.0.1:{P}{tail}")
        }

        fn verdict(raw: &str) -> Option<Verdict> {
            let t = for_test(P);
            parse(&t, raw.as_bytes()).map(|u| decide(&t, &u))
        }

        const CB: &str = "redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fcallback%2F";

        #[test]
        fn the_page_opens_with_its_callback_relayed() {
            let ok = page(&format!(
                "/authorize?response_type=code&client_id=vmmate-test&{CB}&state=s1A_-x"
            ));
            assert_eq!(
                verdict(&ok),
                Some(Verdict::Open {
                    relay: Some(Loopback {
                        port: 50123,
                        v4: true,
                        v6: false,
                    })
                })
            );
            assert_eq!(
                parse(&for_test(P), ok.as_bytes()).unwrap().to_open(),
                ok,
                "opened as it came"
            );
            // no callback, or one on the fake server's own port: opens without a relay
            assert_eq!(
                verdict(&page("/authorize?client_id=x")),
                Some(Verdict::Open { relay: None })
            );
            assert_eq!(
                verdict(&page(&format!(
                    "/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A{P}%2Fcallback%2F"
                ))),
                Some(Verdict::Open { relay: None })
            );
            // another path, a callback off the pinned path, a fragment target: asks
            for tail in [
                "/",
                "/authorize/x",
                "/Authorize",
                "/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2Fother",
                "/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A80%2Fcallback%2F",
                "/authorize#https://evil.io",
            ] {
                assert_eq!(verdict(&page(tail)), Some(Verdict::Prompt), "{tail}");
            }
        }

        /// The URL vmmate-fixture's `--oauth` opens (its state holds `~`) always opens: the
        /// Mac's 5-of-5 run must never meet a prompt.
        #[test]
        fn the_fixtures_url_always_opens() {
            let mut x: u64 = 0x2545_F491_4F6C_DD1D;
            for _ in 0..5000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let (pid, nanos, cb) = (
                    x as u32 % 400_000,
                    (x >> 32) as u32 % 1_000_000_000,
                    1024 + (x >> 40) as u16 % 64_000,
                );
                let url = page(&format!(
                    "/authorize?response_type=code&client_id=vmmate-test&redirect_uri=http%3A%2F%2F127.0.0.1%3A{cb}%2Fcallback%2F&state=s~{pid:x}~{nanos:x}"
                ));
                let want = (cb != P).then_some(Loopback {
                    port: cb,
                    v4: true,
                    v6: false,
                });
                assert_eq!(verdict(&url), Some(Verdict::Open { relay: want }), "{url}");
            }
        }

        /// Only the page form on the profile's port is read as the test page; everything else
        /// goes to url::parse as before (where http and IP hosts are refused).
        #[test]
        fn never_another_host_or_port() {
            for raw in [
                format!("http://127.0.0.2:{P}/authorize"),
                format!("http://localhost:{P}/authorize"),
                format!("http://127.1:{P}/authorize"),
                format!("http://0x7f000001:{P}/authorize"),
                format!("http://[::1]:{P}/authorize"),
                format!("http://127.0.0.1.evil.io:{P}/authorize"),
                format!("http://127.0.0.1:{P}@evil.io/authorize"),
                format!("http://127.0.0.1:{P}.evil.io/authorize"),
                format!("http://127.0.0.1:{P}#@evil.io/"),
                format!("http://127.0.0.1:{P}?@evil.io/"),
                format!("http://127.0.0.1:{P}\\evil.io/"),
                format!("http://127.0.0.1:{P}"),
                format!("http://127.0.0.1:{P}1/authorize"),
                format!("http://127.0.0.1:0{P}/authorize"),
                "http://127.0.0.1:47821/authorize".into(),
                "http://127.0.0.1/authorize".into(),
                format!("HTTP://127.0.0.1:{P}/authorize"),
                format!("https://127.0.0.1:{P}/authorize"),
                format!("http:/127.0.0.1:{P}/authorize"),
                format!("http:127.0.0.1:{P}/authorize"),
                format!(" http://127.0.0.1:{P}/authorize"),
                format!("http://127.0.0.1:{P}/author ize"),
                format!("http://127.0.0.1:{P}/authorize\t"),
                format!("http://evil.io/?u=http://127.0.0.1:{P}/authorize"),
                format!("https://evil.io/http://127.0.0.1:{P}/authorize"),
            ] {
                assert_eq!(verdict(&raw), None, "{raw}");
            }
        }

        /// Every hostile tail of the reviews on the test page asks.
        #[test]
        fn hostile_parts_on_the_page_ask() {
            for tail in crate::policy::tests::FOREIGN_TAILS {
                let tail = tail.strip_prefix('/').unwrap_or(tail);
                for raw in [
                    page(&format!(
                        "/authorize?{CB}&{}",
                        tail.trim_start_matches(['?', '#'])
                    )),
                    page(&format!("/authorize/{tail}")),
                    page(&format!("/authorize?{CB}#{tail}")),
                ] {
                    assert!(
                        !matches!(verdict(&raw), Some(Verdict::Open { .. })),
                        "{raw}"
                    );
                }
            }
        }
    }
}

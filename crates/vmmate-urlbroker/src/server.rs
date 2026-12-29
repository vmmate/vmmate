//! The broker's request loop, with the Mac side (LaunchServices, the alert) behind [`Mac`] so
//! everything else runs and is tested on any Unix.

use std::collections::HashMap;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::copy;
use crate::launchers::Launcher;
use crate::log::{CAP, append_capped, json_str};
use crate::policy::{self, Limiter, Loopback, Profile, Verdict, decide};
use crate::relay::{self, Guest, Limits};
use crate::signin::{self, Browser, SignIn};
use crate::testprofile::{self, TestProfile};
use crate::url::{self, Refusal, Url};
use crate::wire::{self, Reply};

/// A host the person cancelled is not asked about again for this long.
pub const DECLINED_FOR: Duration = Duration::from_secs(600);
/// At most this many prompts per broker (per environment run).
pub const MAX_PROMPTS: u32 = 20;

/// What the broker asks of the Mac.
pub trait Mac: Send + Sync {
    /// Open `url` (a normalised https URL) in the default browser.
    fn open(&self, url: &str) -> Result<(), String>;
    /// Ask the person; true when they chose [`copy::OPEN`]. Blocks until answered or timed out.
    fn prompt(&self, title: &str, body: &str) -> bool;
    /// Tell the person something without asking (does not block for long).
    fn notice(&self, title: &str, body: &str);
    /// The bundle id of the default browser (the app that opens https links), if known.
    fn default_browser(&self) -> Option<String> {
        None
    }
    /// Whether a browser of [`signin::SCRIPT_BROWSERS`] with this bundle id is installed where
    /// [`signin::pick_app`] accepts it: under [`signin::APP_ROOTS`], signed by its vendor.
    fn has_app(&self, _bundle: &str) -> bool {
        false
    }
    /// Open `url` in that browser, by the exact path [`signin::pick_app`] accepts (never by id).
    fn open_with(&self, url: &str, _bundle: &str) -> Result<(), String> {
        self.open(url)
    }
}

/// What a relay admits ([`Limits`]): the callback path prefixes and the TLS server names.
pub type Admits = (&'static [&'static str], &'static [&'static str]);

pub struct Config {
    /// The environment's id (for the log).
    pub env: String,
    pub log: PathBuf,
    /// The environment's pinned launcher and its vendor's egress hosts.
    pub launcher: Option<&'static Launcher>,
    pub hosts: Vec<String>,
    pub relay: Limits,
    /// The fake OAuth test profile ([`testprofile`]; debug builds under both switches only, so
    /// always None in a shipped build): its page opens, and the Mac side is its recording opener.
    pub test: Option<TestProfile>,
}

struct State {
    limiter: Limiter,
    relay_active: bool,
    declined: HashMap<String, Instant>,
    prompts: u32,
    rate_logged: Option<Instant>,
}

pub struct Broker {
    cfg: Config,
    guest: Arc<Guest>,
    mac: Arc<dyn Mac>,
    state: Arc<Mutex<State>>,
    prompt_tx: SyncSender<(Url, String)>,
    /// The port of the running relay, 0 when none (the test profile's recorder reads it).
    relay_port: Arc<AtomicU16>,
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// One log record (only the fields given; never a path, query value or fragment).
#[derive(Default)]
struct Rec<'a> {
    from: &'a str,
    verdict: &'a str,
    reason: Option<&'a str>,
    scheme: Option<String>,
    url: Option<&'a Url>,
    relay: Option<(u16, &'a str)>,
    browser: Option<&'a str>,
}

impl Broker {
    /// A broker for the environment whose server directory is `guest`; starts its prompt thread.
    pub fn new(cfg: Config, guest: Arc<Guest>, mac: Arc<dyn Mac>) -> Arc<Self> {
        let (tx, rx) = sync_channel(1);
        let relay_port = Arc::new(AtomicU16::new(0));
        let mac = match &cfg.test {
            Some(t) => testprofile::recorder(
                t,
                cfg.log.parent().unwrap_or(std::path::Path::new(".")),
                relay_port.clone(),
            ),
            None => mac,
        };
        let b = Arc::new(Broker {
            cfg,
            guest,
            mac,
            state: Arc::new(Mutex::new(State {
                limiter: Limiter::new(Instant::now()),
                relay_active: false,
                declined: HashMap::new(),
                prompts: 0,
                rate_logged: None,
            })),
            prompt_tx: tx,
            relay_port,
        });
        let me = b.clone();
        let _ = std::thread::Builder::new()
            .name("url-prompt".into())
            .spawn(move || me.prompts(rx));
        b
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn log(&self, r: Rec<'_>) {
        let mut l = format!(
            "{{\"ts_ms\":{},\"env\":{},\"from\":{},\"verdict\":{}",
            now_ms(),
            json_str(&self.cfg.env),
            json_str(r.from),
            json_str(r.verdict)
        );
        if let Some(x) = r.reason {
            l.push_str(&format!(",\"reason\":{}", json_str(x)));
        }
        if let Some(s) = r.scheme {
            l.push_str(&format!(",\"scheme\":{}", json_str(&s)));
        }
        if let Some(u) = r.url {
            l.push_str(&format!(",\"host\":{}", json_str(u.host())));
            if let Some(p) = u.port() {
                l.push_str(&format!(",\"port\":{p}"));
            }
            let names: Vec<String> = u.param_names().iter().map(|n| json_str(n)).collect();
            l.push_str(&format!(",\"params\":[{}]", names.join(",")));
        }
        if let Some(b) = r.browser {
            l.push_str(&format!(",\"browser\":{}", json_str(b)));
        }
        if let Some((p, o)) = r.relay {
            l.push_str(&format!(
                ",\"relay\":{{\"port\":{p},\"outcome\":{}}}",
                json_str(o)
            ));
        }
        l.push('}');
        append_capped(&self.cfg.log, &l, CAP);
    }

    fn profile_hosts(&self) -> Vec<&str> {
        self.cfg.hosts.iter().map(String::as_str).collect()
    }

    /// Answer one connection from the environment.
    pub fn handle(&self, mut s: UnixStream) {
        let reply = self.answer(&mut s);
        reply_and_close(s, reply);
    }

    fn answer(&self, s: &mut UnixStream) -> Reply {
        let now = Instant::now();
        {
            let mut st = self.state();
            if !st.limiter.admit_request(now) {
                // one line a minute at most while flooded
                if st
                    .rate_logged
                    .is_none_or(|t| now.duration_since(t) > Duration::from_secs(60))
                {
                    st.rate_logged = Some(now);
                    drop(st);
                    self.log(Rec {
                        from: "-",
                        verdict: "refused",
                        reason: Some("rate"),
                        ..Rec::default()
                    });
                }
                return Reply::No("rate");
            }
        }
        let Ok(Some(line)) = wire::read_request(s, wire::READ_DEADLINE) else {
            return Reply::No("syntax");
        };
        let Some(req) = wire::parse_request(&line) else {
            return Reply::No("syntax");
        };
        let (u, verdict, admits) = match self.classify(&req.url) {
            Ok(x) => x,
            Err(r) => {
                self.log(Rec {
                    from: &req.from,
                    verdict: "refused",
                    reason: Some(r.code()),
                    scheme: url::scheme_of(&req.url),
                    ..Rec::default()
                });
                if matches!(r, Refusal::Scheme | Refusal::Host)
                    && self.state().limiter.admit_notice(now)
                {
                    self.mac.notice(copy::REFUSED_TITLE, copy::refused_body(r));
                }
                return Reply::No(r.code());
            }
        };
        match verdict {
            Verdict::Open { relay } => self.open(&req.from, &u, relay.map(|l| (l, admits)), now),
            Verdict::Prompt => self.ask(req.from, u, now),
        }
    }

    /// The parsed URL, its verdict and what its relay admits: the test profile's page form first
    /// when the profile is on ([`testprofile::parse`]; plain http, no TLS name), every other URL
    /// through [`url::parse`] and [`decide`] with the launcher profile (its callback paths and its
    /// loopback names for TLS).
    pub fn classify(&self, raw: &[u8]) -> Result<(Url, Verdict, Admits), Refusal> {
        if let Some(t) = &self.cfg.test
            && let Some(u) = testprofile::parse(t, raw)
        {
            let v = testprofile::decide(t, &u);
            return Ok((u, v, (testprofile::CALLBACK_PATHS, &[])));
        }
        let u = url::parse(raw)?;
        let hosts = self.profile_hosts();
        let profile = self.cfg.launcher.map(|launcher| Profile {
            launcher,
            hosts: &hosts,
        });
        let v = decide(profile.as_ref(), &u);
        Ok((
            u,
            v,
            self.cfg.launcher.map_or((&[][..], &[][..]), |l| {
                (l.callback_paths, l.loopback_aliases)
            }),
        ))
    }

    fn open(&self, from: &str, u: &Url, relay: Option<(Loopback, Admits)>, now: Instant) -> Reply {
        if !self.state().limiter.admit_open(now) {
            self.log(Rec {
                from,
                verdict: "refused",
                reason: Some("rate"),
                url: Some(u),
                ..Rec::default()
            });
            return Reply::No("rate");
        }
        let sign_in = match self.open_for(u, relay.and_then(|_| self.sign_in())) {
            Ok(s) => s,
            Err(e) => {
                self.log(Rec {
                    from,
                    verdict: "open_failed",
                    reason: Some(&e),
                    url: Some(u),
                    ..Rec::default()
                });
                return Reply::No("open");
            }
        };
        self.log(Rec {
            from,
            verdict: "open",
            url: Some(u),
            browser: sign_in.map(|s| s.browser.code()),
            ..Rec::default()
        });
        // The Mac port is bound only after the browser was handed the URL, one relay at a time.
        if let Some((lb, admits)) = relay {
            self.start_relay(from, u, lb, admits, sign_in);
        }
        Reply::Open
    }

    /// The sign-in of a URL that gets a relay (LS4): how the launcher's page returns and the
    /// browser it opens in. None without a launcher profile or for a launcher without a return
    /// (the test profile), which keep the plain open and say nothing.
    fn sign_in(&self) -> Option<SignIn> {
        let ret = signin::return_of(self.cfg.launcher?)?;
        let default = self.mac.default_browser();
        let browser = signin::choose(ret, default.as_deref(), |b| self.mac.has_app(b));
        Some(SignIn { ret, browser })
    }

    /// Open `u` where its sign-in needs it: another browser when Safari would not return it,
    /// else (or when that browser does not open) the default one. Returns the sign-in as opened.
    fn open_for(&self, u: &Url, sign_in: Option<SignIn>) -> Result<Option<SignIn>, String> {
        if let Some(
            s @ SignIn {
                browser: Browser::Other { bundle, .. },
                ..
            },
        ) = sign_in
        {
            if self.mac.open_with(&u.to_open(), bundle).is_ok() {
                return Ok(sign_in);
            }
            self.mac.open(&u.to_open())?;
            return Ok(Some(SignIn {
                browser: Browser::DefaultMayFail,
                ..s
            }));
        }
        self.mac.open(&u.to_open()).map(|()| sign_in)
    }

    /// Tell the person one sign-in step, naming the launcher.
    fn tell(&self, step: impl FnOnce(&str) -> signin::Notice) {
        if let Some(l) = self.cfg.launcher {
            let (title, body) = step(l.display);
            self.mac.notice(title, &body);
        }
    }

    fn start_relay(
        &self,
        from: &str,
        u: &Url,
        lb: Loopback,
        (paths, tls_hosts): Admits,
        sign_in: Option<SignIn>,
    ) {
        {
            let mut st = self.state();
            if st.relay_active {
                drop(st);
                self.log(Rec {
                    from,
                    verdict: "relay",
                    url: Some(u),
                    relay: Some((lb.port, "busy")),
                    ..Rec::default()
                });
                return;
            }
            st.relay_active = true;
        }
        let limits = Limits {
            paths,
            tls_hosts,
            ..self.cfg.relay
        };
        match relay::start(self.guest.clone(), lb, limits) {
            Ok(r) => {
                self.log(Rec {
                    from,
                    verdict: "relay",
                    url: Some(u),
                    relay: Some((lb.port, "started")),
                    ..Rec::default()
                });
                self.relay_port.store(lb.port, Ordering::Release);
                if let Some(s) = sign_in {
                    self.tell(|app| signin::started(app, s));
                }
                let told = sign_in.zip(self.cfg.launcher).map(|(s, l)| (s, l.display));
                let mac = self.mac.clone();
                let relayed = r.relayed.clone();
                let relay_port = self.relay_port.clone();
                let state = self.state.clone();
                let log = self.cfg.log.clone();
                let env = self.cfg.env.clone();
                let reset = self.state.clone();
                let spawned = std::thread::Builder::new().name("url-relay-wait".into()).spawn(move || {
                    let port = r.port;
                    let o = r.join();
                    relay_port.store(0, Ordering::Release);
                    state.lock().unwrap_or_else(|p| p.into_inner()).relay_active = false;
                    append_capped(
                        &log,
                        &format!(
                            "{{\"ts_ms\":{},\"env\":{},\"verdict\":\"relay\",\"relay\":{{\"port\":{port},\"outcome\":{}}}}}",
                            now_ms(),
                            json_str(&env),
                            json_str(o.code())
                        ),
                        CAP,
                    );
                    if let Some((s, app)) = told
                        && let Some((title, body)) =
                            signin::ended(app, s, o, relayed.load(Ordering::Acquire))
                    {
                        mac.notice(title, &body);
                    }
                });
                if spawned.is_err() {
                    self.relay_port.store(0, Ordering::Release);
                    reset.lock().unwrap_or_else(|p| p.into_inner()).relay_active = false;
                }
            }
            Err(e) => {
                self.state().relay_active = false;
                self.log(Rec {
                    from,
                    verdict: "relay",
                    url: Some(u),
                    relay: Some((lb.port, e.code())),
                    ..Rec::default()
                });
                if sign_in.is_some() && matches!(e, relay::StartError::Busy) {
                    self.tell(signin::port_busy);
                }
            }
        }
    }

    fn ask(&self, from: String, u: Url, now: Instant) -> Reply {
        let mut st = self.state();
        let declined = st
            .declined
            .get(u.host())
            .is_some_and(|t| now.duration_since(*t) < DECLINED_FOR);
        if declined || st.prompts >= MAX_PROMPTS {
            drop(st);
            let why = if declined { "declined" } else { "prompt_cap" };
            self.log(Rec {
                from: &from,
                verdict: "refused",
                reason: Some(why),
                url: Some(&u),
                ..Rec::default()
            });
            return Reply::No("rate");
        }
        if !st.limiter.admit_prompt(now) {
            drop(st);
            self.log(Rec {
                from: &from,
                verdict: "refused",
                reason: Some("busy"),
                url: Some(&u),
                ..Rec::default()
            });
            return Reply::No("busy");
        }
        st.prompts += 1;
        drop(st);
        self.log(Rec {
            from: &from,
            verdict: "prompt",
            url: Some(&u),
            ..Rec::default()
        });
        match self.prompt_tx.try_send((u, from)) {
            Ok(()) => Reply::Prompt,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.state().limiter.prompt_done();
                Reply::No("busy")
            }
        }
    }

    fn prompts(&self, rx: Receiver<(Url, String)>) {
        for (u, from) in rx {
            let host = match u.port() {
                Some(p) => format!("{}:{p}", u.host()),
                None => u.host().to_string(),
            };
            let body = copy::prompt_body(self.cfg.launcher.map(|l| l.display), &host);
            let open = self.mac.prompt(copy::PROMPT_TITLE, &body);
            if open {
                // LS4: a sign-in page of the launcher's own that only asked because a token
                // looked like a host still gets its relay once the person chose to open it
                let hosts = self.profile_hosts();
                let relay = self.cfg.launcher.and_then(|launcher| {
                    let p = Profile {
                        launcher,
                        hosts: &hosts,
                    };
                    policy::relay_after_consent(Some(&p), &u)
                        .map(|lb| (lb, (launcher.callback_paths, launcher.loopback_aliases)))
                });
                match self.open_for(&u, relay.and_then(|_| self.sign_in())) {
                    Ok(sign_in) => {
                        self.log(Rec {
                            from: &from,
                            verdict: "opened_by_person",
                            url: Some(&u),
                            browser: sign_in.map(|s| s.browser.code()),
                            ..Rec::default()
                        });
                        if let Some((lb, admits)) = relay {
                            self.start_relay(&from, &u, lb, admits, sign_in);
                        }
                    }
                    Err(e) => self.log(Rec {
                        from: &from,
                        verdict: "open_failed",
                        reason: Some(&e),
                        url: Some(&u),
                        ..Rec::default()
                    }),
                }
            } else {
                self.state()
                    .declined
                    .insert(u.host().to_string(), Instant::now());
                self.log(Rec {
                    from: &from,
                    verdict: "cancelled",
                    url: Some(&u),
                    ..Rec::default()
                });
            }
            self.state().limiter.prompt_done();
        }
    }
}

/// Requests handled at once, one thread each: a client that is slow to send (each has
/// [`wire::READ_DEADLINE`]) holds only its own, and one past the cap is answered `NO busy` at
/// once (the serial loop let one slow client stall the others for seconds).
pub const MAX_HANDLERS: usize = 4;

/// One running handler, counted off when it ends (or when its thread could not start).
struct Handler(Arc<AtomicUsize>);

impl Drop for Handler {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How long [`reply_and_close`] spends on one connection after the request, at most.
pub const CLOSE_DEADLINE: Duration = Duration::from_millis(200);

/// Send `reply`, then read what is left of a request that was answered unread, so the close
/// does not reset the connection before the reply is read; all within [`CLOSE_DEADLINE`] and
/// `MAX_REQUEST` bytes (a client trickling a byte at a time held a handler).
fn reply_and_close(mut s: UnixStream, reply: Reply) {
    let end = Instant::now() + CLOSE_DEADLINE;
    let _ = s.set_write_timeout(Some(CLOSE_DEADLINE));
    let _ = s.write_all(reply.line().as_bytes());
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut sink = [0u8; 4096];
    let mut left = wire::MAX_REQUEST;
    while left > 0 {
        let wait = end
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if wait.is_zero() || s.set_read_timeout(Some(wait)).is_err() {
            break;
        }
        match std::io::Read::read(&mut s, &mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
        }
    }
}

/// Connections past [`MAX_HANDLERS`] waiting for their `NO busy`; one more is closed unanswered.
const BUSY_QUEUE: usize = 8;

/// Serve the environment's requests on `listener` until `stop` says so (checked every 50 ms),
/// at most [`MAX_HANDLERS`] at a time.
pub fn serve(
    listener: &UnixListener,
    broker: &Arc<Broker>,
    stop: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    listener.set_nonblocking(true)?;
    let active = Arc::new(AtomicUsize::new(0));
    // one thread answers the overflow, so the accept loop never waits on a client
    let (busy_tx, busy_rx) = sync_channel::<UnixStream>(BUSY_QUEUE);
    std::thread::Builder::new()
        .name("url-busy".into())
        .spawn(move || {
            for s in busy_rx {
                reply_and_close(s, Reply::No("busy"));
            }
        })?;
    while !stop() {
        match listener.accept() {
            Ok((s, _)) => {
                if s.set_nonblocking(false).is_err() {
                    continue;
                }
                // only this thread adds, so the check and the add cannot race
                if active.load(Ordering::Acquire) >= MAX_HANDLERS {
                    let _ = busy_tx.try_send(s);
                    continue;
                }
                active.fetch_add(1, Ordering::AcqRel);
                let h = Handler(active.clone());
                let b = broker.clone();
                // a thread that cannot start drops its closure, and with it the count and the
                // connection (the client sees it closed: nothing opens)
                let _ = std::thread::Builder::new()
                    .name("url-request".into())
                    .spawn(move || {
                        let _h = h;
                        b.handle(s);
                    });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launchers::by_vendor;
    use crate::netns::{LO_DIR, tcp_name};
    use crate::relay::tests::{free_port, free_port_besides, guest, server_dir, spawn_fake};
    use std::io::Read;
    use std::net::TcpStream;

    #[derive(Default)]
    struct FakeMac {
        opened: Mutex<Vec<String>>,
        prompts: Mutex<Vec<String>>,
        notices: Mutex<Vec<String>>,
        answer: bool,
        default: Option<String>,
        apps: Vec<String>,
        opened_with: Mutex<Vec<(String, String)>>,
        open_with_fails: bool,
    }

    impl Mac for FakeMac {
        fn default_browser(&self) -> Option<String> {
            self.default.clone()
        }
        fn has_app(&self, bundle: &str) -> bool {
            self.apps.iter().any(|a| a == bundle)
        }
        fn open_with(&self, url: &str, bundle: &str) -> Result<(), String> {
            if self.open_with_fails {
                return Err("no".into());
            }
            self.opened_with
                .lock()
                .unwrap()
                .push((url.into(), bundle.into()));
            Ok(())
        }
        fn open(&self, url: &str) -> Result<(), String> {
            self.opened.lock().unwrap().push(url.into());
            Ok(())
        }
        fn prompt(&self, _t: &str, body: &str) -> bool {
            self.prompts.lock().unwrap().push(body.into());
            self.answer
        }
        fn notice(&self, _t: &str, body: &str) {
            self.notices.lock().unwrap().push(body.into());
        }
    }

    fn broker(tag: &str, answer: bool) -> (Arc<Broker>, Arc<FakeMac>, PathBuf) {
        let d = server_dir(tag);
        let mac = Arc::new(FakeMac {
            answer,
            ..FakeMac::default()
        });
        let cfg = Config {
            env: "e1".into(),
            log: d.join("broker.jsonl"),
            launcher: by_vendor("battlenet"),
            hosts: vec!["battle.net".into(), "blizzard.com".into()],
            relay: Limits {
                deadline: Duration::from_secs(20),
                idle: Duration::from_secs(5),
                max_conns: 4,
                paths: &[],
                tls_hosts: &[],
            },
            test: None,
        };
        let b = Broker::new(cfg, Arc::new(guest(&d)), mac.clone());
        (b, mac, d)
    }

    fn ask(b: &Broker, url: &str) -> String {
        let (mut a, s) = UnixStream::pair().unwrap();
        a.write_all(&wire::format_request("Battle.net.exe", url.as_bytes()))
            .unwrap();
        a.shutdown(std::net::Shutdown::Write).unwrap();
        b.handle(s);
        let mut r = String::new();
        a.read_to_string(&mut r).unwrap();
        r
    }

    fn wait_for(f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn opens_asks_and_refuses() {
        let (b, mac, d) = broker("srv", true);
        assert_eq!(
            ask(&b, "https://Account.Battle.net/login?code=SECRET123#tok"),
            "OK open\n"
        );
        assert_eq!(
            mac.opened.lock().unwrap()[0],
            "https://account.battle.net/login?code=SECRET123#tok"
        );
        // another host: the person is asked and opens it
        assert_eq!(
            ask(&b, "https://accounts.google.com/o/oauth2?x=1"),
            "OK prompt\n"
        );
        // the prompt thread logs the person's open after the open itself, so its log line, not
        // the opened list, says it is done (FLK2: the log was read between the two)
        wait_for(|| {
            std::fs::read_to_string(d.join("broker.jsonl"))
                .unwrap()
                .contains("\"verdict\":\"opened_by_person\"")
        });
        assert_eq!(mac.opened.lock().unwrap().len(), 2);
        assert!(mac.prompts.lock().unwrap()[0].contains("Battle.net wants"));
        assert!(mac.prompts.lock().unwrap()[0].contains("\n\naccounts.google.com\n\n"));
        // refused: no open, one notice for two refusals
        assert_eq!(ask(&b, "file:///etc/passwd"), "NO scheme\n");
        assert_eq!(ask(&b, "https://localhost:8080/"), "NO host\n");
        assert_eq!(mac.notices.lock().unwrap().len(), 1);
        assert_eq!(ask(&b, "garbage"), "NO syntax\n");
        assert_eq!(mac.opened.lock().unwrap().len(), 2);
        let log = std::fs::read_to_string(d.join("broker.jsonl")).unwrap();
        assert!(log.contains("\"verdict\":\"open\""), "{log}");
        assert!(log.contains("\"verdict\":\"opened_by_person\""), "{log}");
        assert!(log.contains("\"scheme\":\"file\""), "{log}");
        assert!(log.contains("\"params\":[\"code\"]"), "{log}");
        for secret in ["SECRET123", "tok", "/login", "passwd", "oauth2"] {
            assert!(!log.contains(secret), "{secret} in {log}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn cancelled_hosts_and_rates() {
        let (b, mac, d) = broker("srv-rate", false);
        assert_eq!(ask(&b, "https://evil.example.com/"), "OK prompt\n");
        wait_for(|| {
            std::fs::read_to_string(d.join("broker.jsonl"))
                .unwrap()
                .contains("cancelled")
        });
        assert!(mac.opened.lock().unwrap().is_empty());
        // asked again later: refused without a prompt
        assert_eq!(ask(&b, "https://evil.example.com/other"), "NO rate\n");
        assert_eq!(mac.prompts.lock().unwrap().len(), 1);
        // a burst of the launcher's own links: 5 open, then the rest wait
        let replies: Vec<String> = (0..7).map(|_| ask(&b, "https://battle.net/")).collect();
        assert_eq!(
            replies.iter().filter(|r| *r == "OK open\n").count(),
            5,
            "{replies:?}"
        );
        assert!(replies[5..].iter().all(|r| r == "NO rate\n"));
        // a flood of anything: refused before parsing, logged at most once a minute
        let before = std::fs::read_to_string(d.join("broker.jsonl"))
            .unwrap()
            .lines()
            .count();
        let flood: Vec<String> = (0..40).map(|_| ask(&b, "x")).collect();
        assert!(flood.iter().filter(|r| *r == "NO rate\n").count() >= 20);
        let after = std::fs::read_to_string(d.join("broker.jsonl"))
            .unwrap()
            .lines()
            .count();
        assert!(after - before <= 15, "{before} -> {after}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A client that connects and sends nothing holds one handler, not the broker; past the cap
    /// the answer is `NO busy` at once.
    #[test]
    fn slow_clients_do_not_stall_the_others() {
        use std::sync::atomic::AtomicBool;
        let (b, mac, d) = broker("srv-slow", true);
        let sock = d.join("broker.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let st = stop.clone();
        let server = std::thread::spawn(move || {
            serve(&listener, &b, &|| st.load(Ordering::Acquire)).unwrap();
        });
        let request = |url: &str| -> (String, Duration) {
            let t = Instant::now();
            let mut a = UnixStream::connect(&sock).unwrap();
            a.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            a.write_all(&wire::format_request("Battle.net.exe", url.as_bytes()))
                .unwrap();
            a.shutdown(std::net::Shutdown::Write).unwrap();
            let mut r = String::new();
            a.read_to_string(&mut r).unwrap();
            (r, t.elapsed())
        };
        let slow = UnixStream::connect(&sock).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let (r, took) = request("https://battle.net/a");
        assert_eq!(r, "OK open\n");
        assert!(took < Duration::from_secs(1), "{took:?}");
        // the cap: three more slow clients fill it, the next one is told at once
        let more: Vec<UnixStream> = (0..MAX_HANDLERS - 1)
            .map(|_| UnixStream::connect(&sock).unwrap())
            .collect();
        std::thread::sleep(Duration::from_millis(200));
        let (r, took) = request("https://battle.net/b");
        assert_eq!(r, "NO busy\n");
        assert!(took < Duration::from_secs(1), "{took:?}");
        // the slow ones time out (wire::READ_DEADLINE), and requests are served again
        drop((slow, more));
        wait_for(|| request("https://battle.net/c").0 == "OK open\n");
        assert_eq!(mac.opened.lock().unwrap().len(), 2);
        stop.store(true, Ordering::Release);
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A client trickling bytes after its answer is cut off at the close deadline.
    #[test]
    fn close_has_a_deadline() {
        let (mut a, s) = UnixStream::pair().unwrap();
        let t = Instant::now();
        let closer = std::thread::spawn(move || reply_and_close(s, Reply::No("busy")));
        let mut r = [0u8; 8];
        a.read_exact(&mut r).unwrap();
        assert_eq!(&r, b"NO busy\n");
        while !closer.is_finished() && t.elapsed() < Duration::from_secs(3) {
            let _ = a.write_all(b"x");
            std::thread::sleep(Duration::from_millis(10));
        }
        closer.join().unwrap();
        assert!(
            t.elapsed() < Duration::from_millis(600),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn relays_a_launcher_sign_in() {
        let (b, mac, d) = broker("srv-relay", true);
        let p = free_port();
        let f = spawn_fake(&d, &tcp_name(p, false));
        let url = format!(
            "https://account.battle.net/login?r=http%3A%2F%2F127.0.0.1%3A{p}%2Flogin-callback%2F1"
        );
        assert_eq!(ask(&b, &url), "OK open\n");
        assert_eq!(mac.opened.lock().unwrap().len(), 1);
        // the browser's callback reaches the launcher
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(b"POST /login-callback/1 HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        assert!(out.starts_with(b"HTTP/1.1 200"));
        wait_for(|| {
            std::fs::read_to_string(d.join("broker.jsonl"))
                .unwrap()
                .contains("\"outcome\":\"answered\"")
        });
        // LS4: the person was told where to finish, then that Battle.net got the sign-in
        wait_for(|| mac.notices.lock().unwrap().len() == 2);
        let n = mac.notices.lock().unwrap().clone();
        assert!(
            n[0].starts_with("The Battle.net sign-in page is open"),
            "{n:?}"
        );
        assert!(n[0].contains("choose Allow"), "{n:?}");
        assert_eq!(n[1], copy::signin_done("Battle.net").1);
        let log = std::fs::read_to_string(d.join("broker.jsonl")).unwrap();
        assert!(log.contains("\"browser\":\"default\""), "{log}");
        // a prompted URL naming a port gets no relay
        let q = free_port_besides(p);
        let _l = std::os::unix::net::UnixListener::bind(d.join(LO_DIR).join(tcp_name(q, false)))
            .unwrap();
        assert_eq!(
            ask(
                &b,
                &format!("https://other.example.com/?r=http://127.0.0.1:{q}")
            ),
            "OK prompt\n"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(TcpStream::connect(("127.0.0.1", q)).is_err());
        drop(f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// LS4: with Safari as the default, Battle.net's sign-in opens in an installed browser that
    /// returns it; a sign-in page that asked (a token read as a host) still gets its relay once
    /// the person opens it; a Mac port another app holds is told; a sign-in nobody came back to
    /// ends with what to try.
    #[test]
    fn battle_net_sign_ins_finish() {
        let d = server_dir("srv-signin");
        let mac = Arc::new(FakeMac {
            answer: true,
            default: Some("com.apple.Safari".into()),
            apps: vec!["org.mozilla.firefox".into()],
            ..FakeMac::default()
        });
        let cfg = Config {
            env: "e1".into(),
            log: d.join("broker.jsonl"),
            launcher: by_vendor("battlenet"),
            hosts: vec!["battle.net".into(), "blizzard.com".into()],
            relay: Limits {
                deadline: Duration::from_millis(800),
                idle: Duration::from_secs(5),
                max_conns: 4,
                paths: &[],
                tls_hosts: &[],
            },
            test: None,
        };
        let b = Broker::new(cfg, Arc::new(guest(&d)), mac.clone());
        let p = free_port();
        let f = spawn_fake(&d, &tcp_name(p, false));
        // the state reads as base64 of a host, so the page asks; the person opens it
        let cb = format!("http%3A%2F%2F127.0.0.1%3A{p}%2Flogin-callback%2F1");
        let state = "ZXZpbC5pbw"; // base64url of "evil.io"
        let url = format!("https://account.battle.net/login?state={state}&r={cb}");
        assert_eq!(ask(&b, &url), "OK prompt\n");
        wait_for(|| mac.opened_with.lock().unwrap().len() == 1);
        assert_eq!(mac.opened_with.lock().unwrap()[0].1, "org.mozilla.firefox");
        assert!(mac.opened.lock().unwrap().is_empty());
        wait_for(|| mac.notices.lock().unwrap().len() == 1);
        let n = mac.notices.lock().unwrap()[0].clone();
        assert!(
            n.starts_with(
                "Safari can't pass this sign-in back to Battle.net, so its page opened in Firefox."
            ),
            "{n}"
        );
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(b"POST /login-callback/1 HTTP/1.1\r\n\r\n")
            .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        assert!(out.starts_with(b"HTTP/1.1 200"));
        wait_for(|| mac.notices.lock().unwrap().len() == 2);
        assert_eq!(
            mac.notices.lock().unwrap()[1],
            copy::signin_done("Battle.net").1
        );
        let log = std::fs::read_to_string(d.join("broker.jsonl")).unwrap();
        assert!(log.contains("\"verdict\":\"opened_by_person\""), "{log}");
        assert!(log.contains("\"browser\":\"org.mozilla.firefox\""), "{log}");
        assert!(!log.contains(state), "{log}");

        drop(f);

        // a port another Mac app holds: no relay, and the person is told (the launcher's socket
        // only has to exist for the relay to try)
        let q = free_port_besides(p);
        let _l = std::os::unix::net::UnixListener::bind(d.join(LO_DIR).join(tcp_name(q, false)))
            .unwrap();
        let again = format!(
            "https://account.battle.net/login?r=http%3A%2F%2F127.0.0.1%3A{q}%2Flogin-callback%2F2"
        );
        let holder = std::net::TcpListener::bind(("127.0.0.1", q)).unwrap();
        assert_eq!(ask(&b, &again), "OK open\n");
        wait_for(|| mac.notices.lock().unwrap().len() == 3);
        assert_eq!(
            mac.notices.lock().unwrap()[2],
            copy::signin_port_busy("Battle.net").1
        );
        drop(holder);

        // nobody came back before the relay's deadline: what to try next
        assert_eq!(ask(&b, &again), "OK open\n");
        wait_for(|| mac.notices.lock().unwrap().len() == 5);
        let n = mac.notices.lock().unwrap()[4].clone();
        assert_eq!(n, copy::signin_not_back("Battle.net", true, 0).1);
        assert!(n.contains("local network"), "{n}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// LS4: a browser that does not open hands the sign-in to the default one, and the notice
    /// says the default may not return it.
    #[test]
    fn a_browser_that_does_not_open_falls_back_to_the_default() {
        let d = server_dir("srv-fallback");
        let mac = Arc::new(FakeMac {
            default: Some("com.apple.Safari".into()),
            apps: vec!["com.google.Chrome".into()],
            open_with_fails: true,
            ..FakeMac::default()
        });
        let cfg = Config {
            env: "e1".into(),
            log: d.join("broker.jsonl"),
            launcher: by_vendor("battlenet"),
            hosts: vec!["battle.net".into()],
            relay: Limits::default(),
            test: None,
        };
        let b = Broker::new(cfg, Arc::new(guest(&d)), mac.clone());
        let q = free_port();
        let _l = std::os::unix::net::UnixListener::bind(d.join(LO_DIR).join(tcp_name(q, false)))
            .unwrap();
        let url = format!(
            "https://account.battle.net/login?r=http%3A%2F%2F127.0.0.1%3A{q}%2Flogin-callback%2F1"
        );
        assert_eq!(ask(&b, &url), "OK open\n");
        assert_eq!(mac.opened.lock().unwrap().len(), 1);
        wait_for(|| mac.notices.lock().unwrap().len() == 1);
        assert!(
            mac.notices.lock().unwrap()[0].contains("install Google Chrome or Firefox"),
            "{:?}",
            mac.notices.lock().unwrap()
        );
        let log = std::fs::read_to_string(d.join("broker.jsonl")).unwrap();
        assert!(log.contains("\"browser\":\"default_may_fail\""), "{log}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// U3: the test profile's page opens without a prompt, the recording opener plays the
    /// browser (page, one redirect, the relayed callback) and the guest's listener gets the
    /// code, round after round; no Mac browser and no prompt are ever used.
    #[cfg(any(debug_assertions, feature = "test-profile"))]
    mod test_profile {
        use super::*;
        use crate::testprofile::{OPENER_LOG, for_test};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        fn test_broker(tag: &str, port: u16) -> (Arc<Broker>, Arc<FakeMac>, PathBuf) {
            let d = server_dir(tag);
            let mac = Arc::new(FakeMac {
                answer: true,
                ..FakeMac::default()
            });
            let cfg = Config {
                env: "e1".into(),
                log: d.join("broker.jsonl"),
                launcher: by_vendor("battlenet"),
                hosts: vec!["battle.net".into(), "blizzard.com".into()],
                relay: Limits {
                    deadline: Duration::from_secs(20),
                    idle: Duration::from_secs(5),
                    max_conns: 4,
                    paths: &[],
                    tls_hosts: &[],
                },
                test: Some(for_test(port)),
            };
            let b = Broker::new(cfg, Arc::new(guest(&d)), mac.clone());
            (b, mac, d)
        }

        fn count(path: &std::path::Path, needle: &str) -> usize {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .matches(needle)
                .count()
        }

        /// A fake OAuth server on 127.0.0.1 answering the n-th request with `answer(n, request)`.
        fn fake_oauth(
            answer: impl Fn(usize, &str) -> Vec<u8> + Send + 'static,
        ) -> (u16, Arc<AtomicUsize>) {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let hits = Arc::new(AtomicUsize::new(0));
            let h = hits.clone();
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(mut c) = c else { continue };
                    let n = h.fetch_add(1, Ordering::AcqRel);
                    let mut req = Vec::new();
                    let mut b = [0u8; 1024];
                    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match c.read(&mut b) {
                            Ok(0) | Err(_) => break,
                            Ok(k) => req.extend_from_slice(&b[..k]),
                        }
                    }
                    let _ = c.write_all(&answer(n, &String::from_utf8_lossy(&req)));
                }
            });
            (port, hits)
        }

        fn redirect(to: &str) -> Vec<u8> {
            format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .into_bytes()
        }

        #[test]
        fn round_trips_without_a_browser() {
            // like scripts/fake-oauth.py: back to the request's own redirect_uri with a code
            let (port, hits) = fake_oauth(|n, req| {
                let q = req.split_once("redirect_uri=").map_or("", |(_, r)| r);
                let to = crate::url::percent_decode(q.split(['&', ' ']).next().unwrap_or(""));
                redirect(&format!("{to}?code=C{n}&state=s"))
            });
            let (b, mac, d) = test_broker("srv-test", port);
            let opener = d.join(OPENER_LOG);
            // a new loopback port each round, as an app's listener gets (a Mac port just
            // relayed stays in TIME_WAIT)
            for round in 1..=3 {
                let cb = free_port();
                let f = spawn_fake(&d, &tcp_name(cb, false));
                let url = format!(
                    "http://127.0.0.1:{port}/authorize?response_type=code&client_id=vmmate-test&redirect_uri=http%3A%2F%2F127.0.0.1%3A{cb}%2Fcallback%2F&state=s"
                );
                let t = Instant::now();
                assert_eq!(ask(&b, &url), "OK open\n", "round {round}");
                wait_for(|| count(&opener, "\"event\":\"callback\",\"status\":200") == round);
                let took = t.elapsed();
                assert!(took < testprofile::PLAY_DEADLINE, "{took:?}");
                eprintln!("round {round}: link to callback {took:?}");
                wait_for(|| count(&d.join("broker.jsonl"), "\"outcome\":\"answered\"") == round);
                drop(f);
                let _ = std::fs::remove_file(d.join("ready"));
                let _ = std::fs::remove_file(d.join("quit"));
            }
            assert_eq!(hits.load(Ordering::Acquire), 3);
            // nothing reached the Mac side the broker was given, no prompt was shown
            assert!(mac.opened.lock().unwrap().is_empty());
            assert!(mac.prompts.lock().unwrap().is_empty());
            // a vendor page is not opened by the recorder (only the test page is)
            assert_eq!(ask(&b, "https://account.battle.net/login"), "NO open\n");
            assert_eq!(count(&opener, "\"event\":\"refused\""), 1);
            // another host asks; the recorder answers Cancel without a screen
            assert_eq!(ask(&b, "https://other.example.com/"), "OK prompt\n");
            wait_for(|| count(&opener, "\"event\":\"prompt\"") == 1);
            assert!(mac.prompts.lock().unwrap().is_empty());
            // the vendor rules are unchanged under the profile: every hostile URL asks
            for tail in crate::policy::tests::FOREIGN_TAILS {
                let s = format!("https://account.battle.net{tail}");
                let (_, v, _) = b.classify(s.as_bytes()).unwrap();
                assert_eq!(v, Verdict::Prompt, "{s}");
            }
            // and http to any other host is refused as before
            assert_eq!(
                ask(&b, &format!("http://127.0.0.2:{port}/authorize")),
                "NO scheme\n"
            );
            let _ = std::fs::remove_dir_all(&d);
        }

        fn recorder(tag: &str, port: u16) -> (Arc<dyn Mac>, PathBuf, Arc<AtomicU16>) {
            let d = server_dir(tag);
            let relay = Arc::new(AtomicU16::new(0));
            (
                testprofile::recorder(&for_test(port), &d, relay.clone()),
                d.join(OPENER_LOG),
                relay,
            )
        }

        fn page(port: u16, cb: u16) -> String {
            format!(
                "http://127.0.0.1:{port}/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A{cb}%2Fcallback%2F"
            )
        }

        #[test]
        fn the_recorder_refuses_and_is_bounded() {
            let (cb, cb_hits) = fake_oauth(|_, _| redirect("http://127.0.0.1:1/callback/"));
            // only the test page with a callback, on the profile's port
            let (r, log, _) = recorder("rec-refuse", 47_820);
            for url in [
                "https://account.battle.net/".to_string(),
                "http://127.0.0.1:47820/authorize".into(),
                page(47_821, cb),
                page(47_820, 47_820),
                format!(
                    "http://127.0.0.1:47820/other?redirect_uri=http%3A%2F%2F127.0.0.1%3A{cb}%2Fcallback%2F"
                ),
            ] {
                assert!(r.open(&url).is_err(), "{url}");
            }
            assert_eq!(count(&log, "\"event\":\"refused\""), 5);
            assert!(!r.prompt("t", "b"));
            r.notice("t", "b");
            // the page answers wrongly: each ends in play_failed, before the deadline
            type Answer = Box<dyn Fn(usize, &str) -> Vec<u8> + Send>;
            let cases: Vec<(&str, Answer)> = vec![
                (
                    "page_not_redirect",
                    Box::new(|_, _| b"HTTP/1.1 200 OK\r\n\r\n".to_vec()),
                ),
                (
                    "redirect_not_callback",
                    Box::new(|_, _| redirect("http://evil.io/callback/?code=1")),
                ),
                (
                    "redirect_not_callback",
                    Box::new(move |_, _| redirect("http://127.0.0.1:1/callback/?code=1")),
                ),
                (
                    "redirect_not_callback",
                    Box::new(move |_, _| redirect(&format!("http://127.0.0.1:{cb}/other"))),
                ),
                (
                    "redirect_not_callback",
                    Box::new(move |_, _| {
                        redirect(&format!("http://127.0.0.1:{cb}@evil.io/callback/"))
                    }),
                ),
                (
                    "no_location",
                    Box::new(|_, _| b"HTTP/1.1 302 Found\r\n\r\n".to_vec()),
                ),
                // a valid callback, but the broker's relay does not hold its port: a Mac service
                // listening there (cb) is never reached
                (
                    "no_relay",
                    Box::new(move |_, _| {
                        redirect(&format!("http://127.0.0.1:{cb}/callback/?code=1"))
                    }),
                ),
                ("status", Box::new(|_, _| b"SSH-2.0\r\n\r\n".to_vec())),
                // endless headers: read up to the cap, then judged
                (
                    "no_location",
                    Box::new(|_, _| {
                        let mut v = b"HTTP/1.1 302 Found\r\nX: ".to_vec();
                        v.resize(1 << 20, b'a');
                        v
                    }),
                ),
            ];
            for (i, (why, answer)) in cases.into_iter().enumerate() {
                let (port, _) = fake_oauth(answer);
                let (r, log, _) = recorder(&format!("rec-{i}"), port);
                let t = Instant::now();
                r.open(&page(port, cb)).unwrap();
                wait_for(|| count(&log, "play_failed") == 1);
                assert!(
                    t.elapsed() < Duration::from_millis(2500),
                    "{why}: {:?}",
                    t.elapsed()
                );
                assert_eq!(count(&log, &format!("\"reason\":\"{why}\"")), 1, "case {i}");
            }
            // a page that never answers: given up at the deadline
            let silent = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            let (r, log, _) = recorder("rec-silent", port);
            let t = Instant::now();
            r.open(&page(port, cb)).unwrap();
            wait_for(|| count(&log, "\"reason\":\"timeout\"") == 1);
            let took = t.elapsed();
            assert!(
                took >= Duration::from_millis(1900) && took < Duration::from_secs(3),
                "{took:?}"
            );
            drop(silent);
            // one hop only: a callback that redirects again is not followed
            let (next, next_hits) = fake_oauth(|_, _| b"HTTP/1.1 200 OK\r\n\r\n".to_vec());
            let (cb2, _) =
                fake_oauth(move |_, _| redirect(&format!("http://127.0.0.1:{next}/callback/")));
            let (port, _) = fake_oauth(move |_, _| {
                redirect(&format!("http://127.0.0.1:{cb2}/callback/?code=1"))
            });
            let (r, log, relay) = recorder("rec-hop", port);
            relay.store(cb2, Ordering::Release);
            r.open(&page(port, cb2)).unwrap();
            wait_for(|| count(&log, "\"event\":\"callback\",\"status\":302") == 1);
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(next_hits.load(Ordering::Acquire), 0);
            assert_eq!(cb_hits.load(Ordering::Acquire), 0);
        }
    }
}

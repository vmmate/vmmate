//! What the broker does with a parsed URL: open it, ask the person, or refuse; and the rate
//! limits that keep a guest from flooding either.

use std::time::{Duration, Instant};

use crate::launchers::Launcher;
use crate::url::{Url, label_suffix, percent_decode};

/// The lowest loopback port a relay is made for (below it a Mac port needs no privilege on macOS,
/// but no OAuth client uses one, and the broker's own port is 1).
pub const MIN_RELAY_PORT: u16 = 1024;

/// The environment's launcher profile: the launcher and its vendor's egress hosts.
#[derive(Debug, Clone, Copy)]
pub struct Profile<'a> {
    pub launcher: &'a Launcher,
    pub hosts: &'a [&'a str],
}

/// A loopback port named by an opened URL, and the families its callback may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loopback {
    pub port: u16,
    pub v4: bool,
    pub v6: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The launcher's own host: open at once, with a relay for the loopback port it names.
    Open { relay: Option<Loopback> },
    /// Any other https host: the person decides, seeing the host.
    Prompt,
}

/// True when `host` is one of `hosts` or below one, by whole labels.
pub fn host_listed(host: &str, hosts: &[&str]) -> bool {
    hosts.iter().any(|h| label_suffix(host, h))
}

/// The verdict for `url` in an environment with `profile` (None: no pinned launcher): open one of
/// the launcher's exact page hosts ([`Launcher::pages`], also under its egress list) on port 443
/// when every part of the URL is plainly inert ([`all_parts_safe`]); ask about everything else.
pub fn decide(profile: Option<&Profile<'_>>, url: &Url) -> Verdict {
    match profile {
        Some(p)
            if url.port().is_none()
                && p.launcher.pages.contains(&url.host())
                && host_listed(url.host(), p.hosts)
                && all_parts_safe(url, p.launcher) =>
        {
            Verdict::Open {
                relay: loopback_port(url, p.launcher.loopback_aliases, p.launcher.callback_paths),
            }
        }
        _ => Verdict::Prompt,
    }
}

/// The relay for a URL the person opened from the prompt (LS4, url-broker.md §16): only one of the
/// launcher's exact page hosts on port 443, naming its pinned loopback callback, whose every part
/// passes [`all_parts_safe`] with the base64 reading switched off, so the URL's only fault was a
/// value that decodes as base64 to a host. A random sign-in token reads as base64 of a host about
/// one time in 30 (§15); without this, that sign-in asked and then never came back. Any other
/// prompted URL (a plain redirect target among its parts included) still gets no
/// relay.
pub fn relay_after_consent(profile: Option<&Profile<'_>>, url: &Url) -> Option<Loopback> {
    let p = profile?;
    (url.port().is_none()
        && p.launcher.pages.contains(&url.host())
        && host_listed(url.host(), p.hosts)
        && parts_safe(url, p.launcher, false))
    .then(|| loopback_port(url, p.launcher.loopback_aliases, p.launcher.callback_paths))
    .flatten()
}

/// Percent-decodings (and base64 decodings) applied to one part, at most; a part still changing
/// after that is not safe.
const MAX_DECODE: usize = 4;

/// An allowlist, not a scanner for redirect forms: every path segment, every
/// query key and value (keyless items too) and every fragment part, split on `&`, `/` and `=`,
/// must be [`part_is_safe`]. The one exception is a query value that is exactly the launcher's
/// pinned loopback callback ([`is_callback`]), which the relay needs.
pub(crate) fn all_parts_safe(url: &Url, l: &Launcher) -> bool {
    parts_safe(url, l, true)
}

/// [`all_parts_safe`], with the base64 reading of each piece on or off (`base64`).
fn parts_safe(url: &Url, l: &Launcher, base64: bool) -> bool {
    let safe = |p: &str| part_is_safe(p, base64);
    let segments_ok = url.path().split('/').all(safe);
    let query_ok = url
        .query_pairs()
        .all(|(k, v)| safe(k) && (safe(v) || is_callback(v, l.loopback_aliases, l.callback_paths)));
    let fragment_ok = url.fragment().split(['&', '/', '=']).all(safe);
    segments_ok && query_ok && fragment_ok
}

/// One part as a browser or redirector could read it: TAB, CR and LF deleted, C0 controls and
/// spaces trimmed at both ends, percent-decoded to a fixed point; None when that takes more than
/// [`MAX_DECODE`] rounds.
fn normalise(part: &str) -> Option<String> {
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
            .collect::<String>()
            .trim_matches(|c: char| c <= ' ')
            .to_string()
    };
    let mut cur = clean(part);
    for _ in 0..=MAX_DECODE {
        let next = clean(&percent_decode(&cur));
        if next == cur {
            return Some(cur);
        }
        cur = next;
    }
    None
}

/// True when a part is plainly inert: after [`normalise`] it is printable ASCII (space allowed)
/// with none of `:` `/` `\` `@` `%`, and no piece of it, split again on `& ; = ? # ,`
/// (separators decoding produced, or a server reads), reads as a host ([`reads_as_host`]) or
/// decodes as base64 to a target ([`decoded_is_safe`]; only when `base64`).
fn part_is_safe(part: &str, base64: bool) -> bool {
    let Some(t) = normalise(part) else {
        return false;
    };
    t.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        && !t.contains([':', '/', '\\', '@', '%'])
        && t.split(SEPARATORS).all(|piece| {
            !reads_as_host(piece)
                && (!base64 || base64_texts(piece).iter().all(|d| decoded_is_safe(d, 1)))
        })
}

/// Where a server or a redirector may split a value further.
const SEPARATORS: [char; 6] = ['&', ';', '=', '?', '#', ','];

/// Text a part decoded to from base64, as a browser's `atob` sink would use it: control
/// characters dropped (WHATWG strips leading C0), percent-decoded. Text (printable ASCII and
/// spaces) takes the plain-text rule of [`part_is_safe`]: none of `:` `/` `\` `@` `%`, no piece a
/// host (`/\evil.io`, `http:evil.io`, `evil.io/x` and `a@evil.io`
/// landed elsewhere). Binary (any other character; a random 16-byte token decodes to a `:` `/`
/// `\` or `@` byte about one time in five, and must still open) is unsafe when, after the spaces
/// a browser trims (Unicode whitespace too), it starts with a scheme and `:` or with two slashes of
/// either kind, when it holds `//`, `\\`, `/\`, `\/`, `:/` or `:\` or an IPv6 literal, or when a
/// run of host characters reads as a host in it or in its IDNA reading ([`idna_folded`]).
/// Either way unsafe when a piece of it decodes as base64 to such text again (to
/// [`MAX_DECODE`] levels).
fn decoded_is_safe(d: &str, depth: usize) -> bool {
    if depth > MAX_DECODE {
        return false;
    }
    // C0 controls dropped (WHATWG strips them at the ends); C1 controls (U+0080-009F, a
    // Latin-1 reading's bytes 0x80-0x9F) stay, as separators: no browser deletes them inside
    let c0 = |c: &char| !c.is_ascii_control();
    let plain: String = d.chars().filter(c0).collect();
    let Some(t) = normalise(&plain) else {
        return false;
    };
    let t: String = t.chars().filter(c0).collect();
    let deeper = |piece: &str| {
        base64_texts(piece)
            .iter()
            .all(|dd| decoded_is_safe(dd, depth + 1))
    };
    let pieces = || t.split(|c: char| SEPARATORS.contains(&c) || c.is_whitespace());
    if t.bytes().all(|b| b == b' ' || b.is_ascii_graphic()) {
        return !t.contains([':', '/', '\\', '@', '%'])
            && pieces().all(|piece| !reads_as_host(piece) && deeper(piece));
    }
    // what a browser trims first (JS trim() takes Unicode whitespace)
    let lead = t.trim_start_matches(|c: char| c <= ' ' || c.is_whitespace());
    let scheme = lead.split_once(':').is_some_and(|(s, _)| {
        s.starts_with(|c: char| c.is_ascii_alphabetic())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let slash = |c: char| c == '/' || c == '\\';
    let mut lc = lead.chars();
    let slashes = lc.next().is_some_and(slash) && lc.next().is_some_and(slash);
    !(scheme
        || slashes
        || ["//", "\\\\", "/\\", "\\/", ":/", ":\\"]
            .iter()
            .any(|p| t.contains(p)))
        && !has_host_run(&t)
        && !has_host_run(&idna_folded(&t, false))
        && !names_a_host(&idna_folded(lead, true))
        && !has_ip_literal(&t)
        && pieces().all(deeper)
}

/// True when a run of host characters (letters, digits, `.` `-` `_`) in `t` reads as a host.
fn has_host_run(t: &str) -> bool {
    t.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .any(reads_as_host)
}

/// `t` as IDNA (UTS 46) would read a host in it: the full stops it maps
/// to `.` (U+3002, U+FF0E, U+FF61, U+FE52, U+2024) become `.`, fullwidth ASCII becomes ASCII, and
/// the characters it ignores (the soft hyphen U+00AD, U+034F, U+180B-180D, the zero-width
/// U+200B-200D, U+2060, U+FE00-FE0F, U+FEFF) are deleted; so `evil。io` and `evil\u{ad}.\u{ad}io`
/// read as `evil.io` (a lone 0xAD is the soft hyphen in the Latin-1 reading, as atob gives it).
/// With `letters`, every other non-ASCII letter or digit stands for a label character (an IDN
/// label, `xn--` once encoded: `évil.io`). Unicode punctuation (Ps, Pe, Po, Pi, Pf: `「」【】、・«»¡·`;
/// [`crate::punct`]) becomes a split point like whitespace, since a reader may split on it (UB5,
/// url-broker.md §15). Every other non-ASCII character (U+FFFD included, which IDNA refuses) is a
/// separator: it ends a host rather than joining two parts into one.
fn idna_folded(t: &str, letters: bool) -> String {
    t.chars()
        .filter_map(|c| match c {
            '\u{3002}' | '\u{ff0e}' | '\u{ff61}' | '\u{fe52}' | '\u{2024}' => Some('.'),
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0),
            '\u{ad}'
            | '\u{34f}'
            | '\u{180b}'..='\u{180d}'
            | '\u{200b}'..='\u{200d}'
            | '\u{2060}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}' => None,
            c if c.is_ascii() => Some(c),
            // a split point for names_a_host, as JS trim() and Python strip() take it
            c if c.is_whitespace() || crate::punct::is_punct(c) => Some(' '),
            c if letters && c.is_alphanumeric() => Some('x'),
            // a separator that is not one a redirector splits on (see names_a_host)
            _ => Some('\0'),
        })
        .collect()
}

/// True when `t` (trimmed, IDN letters folded by [`idna_folded`]) names a host where a redirector,
/// a JSON or form reader or a script would take one: the run it starts with, or the run after any
/// ASCII character that is not a letter, digit, `.` `-` or `_`, or any Unicode whitespace or
/// punctuation (MEDIUM-1b/1c: `{"next":"пример.рф"}`, `a=\u{a0}пример.рф`,
/// `go(пример.рф)`; UB5: `x「пример.рф」`). A run after any other non-ASCII character (`\0` in
/// the folded copy) is left alone: random binary is full of those, and no reader splits on them.
fn names_a_host(t: &str) -> bool {
    let run = |s: &str| {
        s.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
            .next()
            .is_some_and(reads_as_host)
    };
    t.split(|c: char| {
        c != '\0' && c.is_ascii() && !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    })
    .any(run)
}

/// True when `t` holds `[` followed by hex digits, `.` and a `:`: an IPv6 literal (`https:[2606::1]`).
fn has_ip_literal(t: &str) -> bool {
    t.split('[').skip(1).any(|after| {
        after
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
            .any(|c| c == ':')
    })
}

/// A dotted name (two or more labels of letters, digits, `-` and `_`; dotted IPv4 forms
/// included), a hex IPv4 (`0x` and hex digits only), a dotless IPv4 from 16777216 (1.0.0.0) to
/// 4294967295 in decimal without a leading 0 or in octal (a leading 0, octal digits only), or any
/// IDN label (`xn--`), each with one trailing dot allowed: what a redirector could take for a
/// host. Shorter numbers and other ones with a leading 0 (codes, ids) are not. A `0x` name with
/// other characters is read as a name (`0xevil.io`; B3: trailing dots
/// and octal).
fn reads_as_host(t: &str) -> bool {
    let lower = t.trim().to_ascii_lowercase();
    if lower.contains("xn--") {
        return true;
    }
    let name = lower.strip_suffix('.').unwrap_or(&lower);
    if name
        .strip_prefix("0x")
        .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return true;
    }
    if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
        let (digits, radix) = match name.strip_prefix('0') {
            Some(o) if o.bytes().all(|b| b <= b'7') => (o.trim_start_matches('0'), 8),
            Some(_) => return false,
            None => (name, 10),
        };
        return digits.len() <= 11
            && u64::from_str_radix(digits, radix)
                .is_ok_and(|n| (16_777_216..=4_294_967_295).contains(&n));
    }
    let labels: Vec<&str> = name.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// What a part could decode to as base64 or base64url, read as leniently as forgiving-base64
/// (`atob`): ASCII whitespace removed, `=` padding at the end ignored, at least 4 characters
/// of the alphabet left; once with `+` kept and once with `+` read as a (removed) space. The
/// bytes are read as UTF-8, lossy, and as Latin-1 (what `atob` returns) when that differs.
/// Empty when the part is not base64.
fn base64_texts(v: &str) -> Vec<String> {
    let squeezed: String = v.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out = Vec::new();
    for cand in [squeezed.clone(), squeezed.replace('+', "")] {
        let body = cand.trim_end_matches('=');
        if body.len() < 4 || out.iter().any(|(c, _): &(String, String)| *c == cand) {
            continue;
        }
        let mut bits = 0u32;
        let mut n = 0;
        let mut bytes = Vec::with_capacity(body.len() * 3 / 4);
        let mut ok = true;
        for b in body.bytes() {
            let x = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => {
                    ok = false;
                    break;
                }
            };
            bits = (bits << 6) | u32::from(x);
            n += 6;
            if n >= 8 {
                n -= 8;
                bytes.push((bits >> n) as u8);
                bits &= (1 << n) - 1;
            }
        }
        if ok {
            out.push((cand.clone(), String::from_utf8_lossy(&bytes).into_owned()));
            // atob yields Latin-1 (one character per byte): a lone 0xAD is a soft hyphen there,
            // U+FFFD in UTF-8
            let latin1: String = bytes.iter().map(|&b| char::from(b)).collect();
            if !out.iter().any(|(_, d)| *d == latin1) {
                out.push((cand.clone(), latin1));
            }
        }
    }
    out.into_iter().map(|(_, d)| d).collect()
}

/// True when the query value `v` (percent-decoded once) is exactly a pinned loopback callback:
/// [`loopback_of`] accepts it and what follows the pinned path is an id of letters, digits,
/// `-`, `_` and `.` only.
fn is_callback(v: &str, aliases: &[&str], paths: &[&str]) -> bool {
    parse_callback(&percent_decode(v), aliases, paths).is_some_and(|(_, tail)| {
        tail.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    })
}

/// The one loopback port the query of `url` names: a parameter value (percent-decoded once) that
/// is `http(s)://<loopback>:<port><path>` where `<path>` starts with one of `paths` and
/// `<loopback>` is 127.0.0.1, localhost, [::1] or one of `aliases`; port >= [`MIN_RELAY_PORT`].
/// None when there is none, or when two different ports are named.
pub fn loopback_port(url: &Url, aliases: &[&str], paths: &[&str]) -> Option<Loopback> {
    let mut found: Option<Loopback> = None;
    for (_, v) in url.query_pairs() {
        let Some((l, _)) = parse_callback(&percent_decode(v), aliases, paths) else {
            continue;
        };
        match found {
            None => found = Some(l),
            Some(f) if f.port == l.port => {
                found = Some(Loopback {
                    port: f.port,
                    v4: f.v4 || l.v4,
                    v6: f.v6 || l.v6,
                })
            }
            Some(_) => return None,
        }
    }
    found
}

/// A loopback callback and what follows its pinned path prefix.
fn parse_callback(v: &str, aliases: &[&str], paths: &[&str]) -> Option<(Loopback, String)> {
    let lower = v.to_ascii_lowercase();
    // with or without a scheme (Battle.net's client log shows `r=http://localhost:0/`; a bare
    // `localhost:P` is read the same way)
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .unwrap_or(&lower);
    let (v4, v6, after) = if let Some(r) = rest.strip_prefix("127.0.0.1:") {
        (true, false, r)
    } else if let Some(r) = rest.strip_prefix("localhost:") {
        (true, true, r)
    } else if let Some(r) = rest.strip_prefix("[::1]:") {
        (false, true, r)
    } else {
        let (h, r) = rest.split_once(':')?;
        if !aliases.contains(&h) {
            return None;
        }
        (true, false, r)
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let digits = &after[..end];
    if digits.is_empty() || digits.len() > 5 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let path = paths.iter().find(|p| after[end..].starts_with(**p))?;
    let port: u16 = digits.parse().ok()?;
    (port >= MIN_RELAY_PORT).then(|| {
        (
            Loopback { port, v4, v6 },
            after[end + path.len()..].to_string(),
        )
    })
}

/// A token bucket.
#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    burst: f64,
    per: Duration,
    at: Instant,
}

impl Bucket {
    fn new(burst: u32, per: Duration, now: Instant) -> Self {
        Bucket {
            tokens: f64::from(burst),
            burst: f64::from(burst),
            per,
            at: now,
        }
    }
    fn take(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now.max(self.at);
        self.tokens = (self.tokens + dt / self.per.as_secs_f64()).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The environment's rate limits: requests of any kind 20 at once then 4 per second (before
/// anything is parsed or logged); opens 5 at once then 1 per 2 s; prompts one on screen at a time
/// and at most 1 per 10 s; refusal notices 1 per 10 min.
#[derive(Debug, Clone)]
pub struct Limiter {
    requests: Bucket,
    opens: Bucket,
    prompts: Bucket,
    notices: Bucket,
    showing: bool,
}

impl Limiter {
    pub fn new(now: Instant) -> Self {
        Limiter {
            requests: Bucket::new(20, Duration::from_millis(250), now),
            opens: Bucket::new(5, Duration::from_secs(2), now),
            prompts: Bucket::new(1, Duration::from_secs(10), now),
            notices: Bucket::new(1, Duration::from_secs(600), now),
            showing: false,
        }
    }
    /// May one more request be read now?
    pub fn admit_request(&mut self, now: Instant) -> bool {
        self.requests.take(now)
    }
    /// May a refusal notice be shown now?
    pub fn admit_notice(&mut self, now: Instant) -> bool {
        self.notices.take(now)
    }
    /// May one more URL be opened now?
    pub fn admit_open(&mut self, now: Instant) -> bool {
        self.opens.take(now)
    }
    /// May a prompt be shown now? On true the caller shows it and calls [`Self::prompt_done`]
    /// when it is answered.
    pub fn admit_prompt(&mut self, now: Instant) -> bool {
        if self.showing || !self.prompts.take(now) {
            return false;
        }
        self.showing = true;
        true
    }
    pub fn prompt_done(&mut self) {
        self.showing = false;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::launchers::by_vendor;
    use crate::url::parse;

    const BNET_HOSTS: &[&str] = &["battle.net", "blizzard.com", "blzstatic.cn"];

    fn bnet() -> Profile<'static> {
        Profile {
            launcher: by_vendor("battlenet").unwrap(),
            hosts: BNET_HOSTS,
        }
    }
    fn verdict(p: Option<&Profile<'_>>, s: &str) -> Verdict {
        decide(p, &parse(s.as_bytes()).unwrap())
    }

    #[test]
    fn table() {
        let p = bnet();
        let open = Verdict::Open { relay: None };
        assert_eq!(verdict(Some(&p), "https://account.battle.net/login"), open);
        assert_eq!(verdict(Some(&p), "https://battle.net/"), open);
        assert_eq!(verdict(Some(&p), "https://www.blizzard.com/x"), open);
        // other hosts and ports: the person decides; a page host is exact, so another
        // subdomain of the vendor asks too
        for s in [
            "https://eu.blizzard.com/x",
            "https://news.battle.net/",
            "https://localbattle.net/",
            "https://battle.net.evil.io/",
            "https://evilbattle.net/",
            "https://accounts.google.com/o/oauth2",
            "https://battle.net:8443/",
        ] {
            assert_eq!(verdict(Some(&p), s), Verdict::Prompt, "{s}");
        }
        // a vendor's content and CDN hosts are not its pages
        let s = Profile {
            launcher: by_vendor("steam").unwrap(),
            hosts: &[
                "steampowered.com",
                "steamcommunity.com",
                "steamusercontent.com",
                "steamstatic.com",
            ],
        };
        assert_eq!(
            verdict(Some(&s), "https://store.steampowered.com/app/1"),
            open
        );
        assert_eq!(verdict(Some(&s), "https://help.steampowered.com/"), open);
        assert_eq!(
            verdict(Some(&s), "https://steamcommunity.com/linkfilter/?u=x"),
            Verdict::Prompt
        );
        assert_eq!(
            verdict(Some(&s), "https://images.steamusercontent.com/x"),
            Verdict::Prompt
        );
        assert_eq!(
            verdict(Some(&s), "https://cdn.steamstatic.com/x"),
            Verdict::Prompt
        );
        // no pinned launcher: everything prompts
        assert_eq!(
            verdict(None, "https://account.battle.net/"),
            Verdict::Prompt
        );
    }

    #[test]
    fn loopback_relay() {
        let p = bnet();
        let r = |s: &str| match verdict(Some(&p), s) {
            Verdict::Open { relay } => relay,
            Verdict::Prompt => panic!("{s} prompted"),
        };
        assert_eq!(
            r(
                "https://account.battle.net/l?redirect_uri=http%3A%2F%2F127.0.0.1%3A22885%2Flogin-callback%2F1"
            ),
            Some(Loopback {
                port: 22885,
                v4: true,
                v6: false
            })
        );
        assert_eq!(
            r("https://battle.net/?cb=http://localhost:5000/login-callback/1"),
            Some(Loopback {
                port: 5000,
                v4: true,
                v6: true
            })
        );
        assert_eq!(
            r("https://battle.net/?cb=http://[::1]:5000/login-callback/x"),
            Some(Loopback {
                port: 5000,
                v4: false,
                v6: true
            })
        );
        assert_eq!(
            r(
                "https://battle.net/?a=https://localbattle.net:22885/login-callback/1&b=http://127.0.0.1:22885/login-callback/1"
            ),
            Some(Loopback {
                port: 22885,
                v4: true,
                v6: false
            })
        );
        // without a scheme, and with a port that only decodes once
        assert_eq!(
            r("https://battle.net/?r=localhost:22885/login-callback/&x=%31"),
            Some(Loopback {
                port: 22885,
                v4: true,
                v6: true
            })
        );
        // six digits: not a callback, so a value with `:` that asks
        assert_eq!(
            verdict(Some(&p), "https://battle.net/?r=127.0.0.1%3A022885"),
            Verdict::Prompt
        );
        assert_eq!(
            r("https://battle.net/?r=127.0.0.1%3A02288/login-callback/1"),
            Some(Loopback {
                port: 2288,
                v4: true,
                v6: false
            })
        );
        // the same port twice merges the families; two ports: no relay
        assert_eq!(
            r(
                "https://battle.net/?a=http://localhost:5000/login-callback/1&b=http://127.0.0.1:5000/login-callback/1"
            ),
            Some(Loopback {
                port: 5000,
                v4: true,
                v6: true
            })
        );
        assert_eq!(
            r(
                "https://battle.net/?a=http://127.0.0.1:5000/login-callback/1&b=http://127.0.0.1:5001/login-callback/1"
            ),
            None
        );
        // a callback with anything but an id after its pinned path is no exception
        for s in [
            "https://battle.net/?cb=http://127.0.0.1:5000/login-callback/1/../../x",
            "https://battle.net/?cb=http://127.0.0.1:5000/login-callback/1?u=https://evil.io",
            "https://battle.net/?cb=http://127.0.0.1:5000/login-callback/%2F%2Fevil.io",
            "https://battle.net/?cb=http://127.0.0.1:5000/login-callback/1%23x",
        ] {
            assert_eq!(verdict(Some(&p), s), Verdict::Prompt, "{s}");
        }
        for s in [
            "https://battle.net/?cb=http://127.0.0.1:80/",
            "https://battle.net/?cb=http://127.0.0.1:1023",
            "https://battle.net/?cb=http://127.0.0.1:99999",
            "https://battle.net/?cb=http://127.0.0.1:5000x",
            "https://battle.net/?cb=http://127.0.0.2:5000",
            "https://battle.net/?cb=http://127.0.0.1.evil.io:5000",
            "https://battle.net/?cb=http://evil.io:5000",
            "https://battle.net/?cb=ftp://127.0.0.1:5000",
            "https://battle.net/?cb=127.0.0.1",
            "https://battle.net/?cb=localhost:0/",
            "https://battle.net/?cb=http%253A%252F%252F127.0.0.1%253A5000",
            "https://battle.net/#cb=http://127.0.0.1:5000",
            "https://battle.net/cb/http://127.0.0.1:5000",
            "https://battle.net/?cb=http://127.0.0.1:5000/other",
            "https://battle.net/?cb=http://127.0.0.1:5000",
        ] {
            // no relay: opened without one, or asked first (a foreign host in the query)
            assert!(
                !matches!(verdict(Some(&p), s), Verdict::Open { relay: Some(_) }),
                "{s}"
            );
        }
        // an alias is the launcher's own: Epic has none, so the host is foreign and asks first
        let e = Profile {
            launcher: by_vendor("epic").unwrap(),
            hosts: &["epicgames.com"],
        };
        assert_eq!(
            verdict(
                Some(&e),
                "https://www.epicgames.com/?cb=https://localbattle.net:5000"
            ),
            Verdict::Prompt
        );
        // GOG GALAXY social logins: a loopback value that is no pinned callback (GOG has
        // none) and a custom scheme both ask (the allowlist)
        let g = Profile {
            launcher: by_vendor("gog").unwrap(),
            hosts: &["gog.com", "gog-statics.com", "gogalaxy.com"],
        };
        let init = "https://external-accounts.gog.com/login/providers/steam/init?redirect_uri=";
        assert_eq!(
            verdict(
                Some(&g),
                &format!("{init}http%3A%2F%2F127.0.0.1%3A49152%2Fcb")
            ),
            Verdict::Prompt
        );
        // a custom scheme in a value names a target too: it asks
        assert_eq!(
            verdict(Some(&g), &format!("{init}goggalaxy%3A%2F%2Flogin%2Fsteam")),
            Verdict::Prompt
        );
        assert_eq!(
            verdict(Some(&g), "https://images.gog-statics.com/x"),
            Verdict::Prompt
        );
        // a redirector under a vendor domain asks first when it names another host
        for s in [
            "https://battle.net/r?to=https://evil.io/",
            "https://battle.net/r?to=https%3A%2F%2Fevil.io",
            "https://battle.net/r?to=https%253A%252F%252Fevil.io",
            "https://battle.net/r?to=//evil.io/x",
            "https://battle.net/r?to=https://battle.net@evil.io/",
        ] {
            assert_eq!(verdict(Some(&p), s), Verdict::Prompt, "{s}");
        }
        assert_eq!(
            verdict(
                Some(&p),
                "https://battle.net/r?to=https://eu.battle.net/x&b=http://127.0.0.1:5000/login-callback/1"
            ),
            Verdict::Prompt,
            "a vendor URL in a value asks too: only a pinned callback is an exception"
        );
        // a prompted URL never gets a relay (Verdict::Prompt carries none)
        assert_eq!(
            verdict(Some(&p), "https://evil.io/?cb=http://127.0.0.1:5000"),
            Verdict::Prompt
        );
    }

    /// Each vendor's profile with its real egress list (read from VMMate's egress/mod.rs).
    #[test]
    fn vendor_profiles() {
        let lists: Vec<(&str, Vec<String>)> = crate::launchers::LAUNCHERS
            .iter()
            .map(|l| (l.vendor, crate::launchers::tests::egress_hosts(l.vendor)))
            .collect();
        let check = |vendor: &str, url: &str| -> Verdict {
            let hosts = &lists.iter().find(|(v, _)| *v == vendor).unwrap().1;
            let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
            let p = Profile {
                launcher: by_vendor(vendor).unwrap(),
                hosts: &hosts,
            };
            verdict(Some(&p), url)
        };
        let open = Verdict::Open { relay: None };
        let relay = |port| Verdict::Open {
            relay: Some(Loopback {
                port,
                v4: true,
                v6: false,
            }),
        };
        // Battle.net: the browser sign-in's pinned callback gets a relay, on either name
        assert_eq!(
            check(
                "battlenet",
                "https://account.battle.net/login/en/?ref=https%3A%2F%2Flocalbattle.net%3A22885%2Flogin-callback%2F7"
            ),
            relay(22885)
        );
        assert_eq!(
            check(
                "battlenet",
                "https://account.battle.net/login?r=http%3A%2F%2F127.0.0.1%3A22885%2Flogin-callback%2F7"
            ),
            relay(22885)
        );
        // GOG GALAXY's social logins ask under the allowlist: redirect_uri is an
        // https URL (login.gog.com), and no URL in a value opens without the person; the person's
        // Open still hands it to the browser. A known cost, not widened.
        for provider in ["steam", "google", "discord", "xbox"] {
            assert_eq!(
                check(
                    "gog",
                    &format!(
                        "https://external-accounts.gog.com/login/providers/{provider}/init?redirect_uri=https%3A%2F%2Flogin.gog.com%2Flogin_process%2F4711%2Fback"
                    )
                ),
                Verdict::Prompt,
                "{provider}"
            );
        }
        // Epic: v1 pins no callback, so a v2 sign-in URL with its loopback
        // redirect_uri asks there; v2's profile (LS4) opens it with a relay, IPv4 as written, and
        // its account-linking return too
        let epic_hosts = &lists.iter().find(|(v, _)| *v == "epic").unwrap().1;
        let epic_hosts: Vec<&str> = epic_hosts.iter().map(String::as_str).collect();
        let epic = |id: &str, url: &str| {
            let p = Profile {
                launcher: crate::launchers::by_id(id).unwrap(),
                hosts: &epic_hosts,
            };
            verdict(Some(&p), url)
        };
        let authorize = "https://www.epicgames.com/id/authorize?client_id=c85f4c6238b04d3399bc0080e83b83fc&response_type=code&redirect_uri=http://127.0.0.1:50123/launcher/authorized&scope=basic_profile%20friends_list%20country%20presence&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256&state=k7Qz3n0bXcY2&lang=en&prompt=select_account";
        assert_eq!(epic("epic", authorize), Verdict::Prompt);
        assert_eq!(epic("epic-v2", authorize), relay(50123));
        assert_eq!(
            epic(
                "epic-v2",
                &authorize
                    .replace("/id/authorize", "/id/register")
                    .replace("&prompt=select_account", "")
            ),
            relay(50123)
        );
        assert_eq!(
            epic(
                "epic-v2",
                "https://www.epicgames.com/id/link?redirect_uri=http%3A%2F%2F127.0.0.1%3A50124%2Flauncher%2Faccount-linked&state=k7Qz"
            ),
            relay(50124)
        );
        // the [::1] fallback and another path of the launcher's own port ask
        assert_eq!(
            epic(
                "epic-v2",
                &authorize.replace("127.0.0.1:50123", "[::1]:50123")
            ),
            Verdict::Open {
                relay: Some(Loopback {
                    port: 50123,
                    v4: false,
                    v6: true
                })
            }
        );
        assert_eq!(
            epic(
                "epic-v2",
                &authorize.replace("/launcher/authorized", "/api/v1/installation")
            ),
            Verdict::Prompt
        );
        // the other launchers' own links open
        for (vendor, url) in [
            ("epic", "https://www.epicgames.com/account/personal?lang=en"),
            ("ea", "https://help.ea.com/en/"),
            ("ea", "https://myaccount.ea.com/cp-ui/aboutme/index"),
            (
                "ubisoft",
                "https://account.ubisoft.com/en-US/security-settings",
            ),
            ("ubisoft", "https://www.ubisoft.com/en-us/help"),
            ("rockstar", "https://socialclub.rockstargames.com/settings"),
            ("rockstar", "https://support.rockstargames.com/"),
            ("steam", "https://help.steampowered.com/en/"),
            ("gog", "https://www.gog.com/en/account"),
        ] {
            assert_eq!(check(vendor, url), open, "{vendor} {url}");
        }
        // another vendor's pages, or a third party on a vendor's egress list: the person decides
        for (vendor, url) in [
            ("battlenet", "https://store.epicgames.com/en-US/"),
            ("epic", "https://account.battle.net/"),
            ("gog", "https://store.steampowered.com/app/1"),
            ("gog", "https://steamcommunity.com/openid/login"),
            ("gog", "https://www.recaptcha.net/recaptcha/api.js"),
            ("epic", "https://js.hcaptcha.com/1/api.js"),
            ("ea", "https://www.ubisoft.com/"),
            ("ubisoft", "https://www.ea.com/"),
            ("rockstar", "https://s.rsg.sc/sc/images/x.png"),
            ("battlenet", "https://bnetaccount.akamaized.net/x.css"),
            ("steam", "https://www.gog.com/"),
            ("steam", "https://steamconnecttest.com/"),
            // whole vendor domains no longer open: an open redirect on any other subdomain
            ("ea", "https://ea.com/"),
            ("ea", "https://redirect.ea.com/?u=x"),
            ("gog", "https://gog.com/"),
            ("epic", "https://epicgames.com/"),
            ("epic", "https://dev.epicgames.com/r"),
            ("steam", "https://steampowered.com/"),
            ("steam", "https://partner.steampowered.com/"),
            // a vendor link that hands a foreign host back asks first, with no relay
            (
                "gog",
                "https://external-accounts.gog.com/login/providers/steam/init?redirect_uri=https%3A%2F%2Fevil.example%2Fback",
            ),
        ] {
            assert_eq!(check(vendor, url), Verdict::Prompt, "{vendor} {url}");
        }
    }

    /// LS4: a prompted page of the launcher's own that names its callback gets the relay once the
    /// person opens it; another host, another port, a URL with no callback or no profile never do.
    #[test]
    fn a_sign_in_page_that_asked_keeps_its_relay() {
        let p = bnet();
        let after = |s: &str| relay_after_consent(Some(&p), &parse(s.as_bytes()).unwrap());
        let cb = "r=http%3A%2F%2F127.0.0.1%3A22885%2Flogin-callback%2F1";
        let asked = format!("https://account.battle.net/login?state=ZXZpbC5pbw&{cb}");
        assert_eq!(verdict(Some(&p), &asked), Verdict::Prompt);
        assert_eq!(
            after(&asked),
            Some(Loopback {
                port: 22885,
                v4: true,
                v6: false
            })
        );
        for s in [
            format!("https://evil.io/login?{cb}"),
            format!("https://news.battle.net/?{cb}"),
            format!("https://account.battle.net:8443/login?{cb}"),
            "https://account.battle.net/login?state=ZXZpbC5pbw".to_string(),
            "https://account.battle.net/login?r=http%3A%2F%2F127.0.0.1%3A22885%2Fother".to_string(),
            // a plain redirect target beside the callback, in any part
            format!("https://account.battle.net/r?to=https://evil.io&{cb}"),
            format!("https://account.battle.net/r?to=evil.io&{cb}"),
            format!("https://account.battle.net/redirect/evil.io?{cb}"),
            format!("https://account.battle.net/login?{cb}#to=https://evil.io"),
            format!("https://account.battle.net/login?state=ZXZpbC5pbw&to=%2F%5Cevil.io&{cb}"),
        ] {
            assert_eq!(after(&s), None, "{s}");
        }
        assert_eq!(
            relay_after_consent(None, &parse(asked.as_bytes()).unwrap()),
            None
        );
    }

    /// Values that send a browser or a redirector elsewhere, however they are written, make a
    /// page host ask first.
    /// Every known hostile tail: on a vendor page host each must
    /// ask (also with the test profile on, testprofile.rs).
    pub(crate) const FOREIGN_TAILS: &[&str] = &[
        // scheme forms browsers and redirectors follow
        "/r?to=https:/evil.io/",
        "/r?to=https:evil.io",
        "/r?to=https:%5C%5Cevil.io",
        "/r?to=https:%5C/evil.io",
        "/r?to=%2F%5Cevil.io",
        "/r?to=%5C%5Cevil.io",
        "/r?to=/%5Cevil.io",
        "/r?to=HTTPS://EVIL.IO",
        "/r?to=javascript:/x",
        "/r?to=ftp://evil.io",
        // percent-encoded at any depth, and too deep to decode
        "/r?to=https%25253A%25252F%25252Fevil.io",
        "/r?to=%2525252525252525252F%25252525252525252Fevil.io",
        // a URL inside another value, after other text
        "/r?state=a%3Dhttps%3A%2F%2Fevil.io",
        // base64 and base64url
        "/r?to=aHR0cHM6Ly9ldmlsLmlvLw==",
        "/r?to=aHR0cHM6Ly9ldmlsLmlvLw",
        "/r?to=Ly9ldmlsLmlvL3BhdGg_",
        // a bare host name as a value
        "/r?to=evil.io",
        "/r?to=evil.io/path",
        // path-embedded targets
        "/redirect/evil.io",
        "/redirect/https://evil.io/",
        "/redirect/https:/evil.io",
        "/redirect//evil.io",
        "/redirect/https%3A%2F%2Fevil.io",
        "/r/aHR0cHM6Ly9ldmlsLmlvLw",
        // fragment values (client-side redirectors)
        "/#to=https://evil.io",
        "/#evil.io",
        // userinfo and encoded authorities
        "/r?to=https://battle.net@evil.io/",
        "/r?to=https://evil.io%2Ebattle.net/",
        "/r?to=https://",
        // Query keys and keyless items
        "/r?https://evil.io",
        "/r?//evil.io",
        "/r?to=x&https%3A%2F%2Fevil.io",
        // TAB, LF, CR and leading spaces, which browsers delete or trim
        "/r?to=/%09/evil.io",
        "/r?to=%2F%0A%2Fevil.io",
        "/r?to=/%0D/evil.io",
        "/r?to=%5C%09%5Cevil.io",
        "/r?to=%20//evil.io",
        // hash routers
        "/#/r/evil.io",
        "/#!/evil.io",
        // bare hosts with a trailing dot, IPv4 and IDN
        "/r?to=evil.io.",
        "/redirect/evil.io.",
        "/r?to=93.184.215.14",
        "/redirect/93.184.215.14",
        "/r?to=evil.xn--p1ai",
        // second hops through another host of the vendor
        "/r?to=https://news.battle.net/redirect/evil.io",
        "/r?to=https://x.battle.net/out?u=evil.io",
        // base64 with a trailing newline, and nested base64
        "/r?to=aHR0cHM6Ly9ldmlsLmlvCg",
        "/r?to=YUhSMGNITTZMeTlsZG1sc0xtbHY=",
        // script and data schemes
        "/r?to=javascript:location=atob('Ly9ldmlsLmlv')",
        "/r?to=data:text/html,x",
        "/r?to=vbscript:x",
        // regression cases kept held
        "/r/evil.com",
        "/login?redirect=/%5Cevil.io",
        "/r?to=//[2001:db8::1]/",
        "/r?to=https://[::1]@evil.io",
        "/r?to=%09https://evil.io",
        "/#/https://evil.io",
        // fullwidth and ideographic separators: not read as hosts by browsers, but not plain
        "/r?to=%EF%BC%8F%EF%BC%8Fevil.io",
        "/r?to=evil%E3%80%82io",
        // vendor URLs in a value: only a pinned callback is an exception
        "/login?to=https://eu.battle.net/x",
        "/login?to=%2F%2Fus.battle.net%2Fx",
        // a version string reads as an IPv4 address
        "/login/en/?app=wtcg&version=1.2.3",
        // Short base64, C0 before the target, whitespace inside
        "/r?to=Ly94LmNv",
        "/r?to=Ly90LmNvL3g",
        "/r?to=AWh0dHBzOi8vZXZpbC5pbw",
        "/r?to=AC8vZXZpbC5pbw",
        "/r?to=aHR0cHM6Ly9l%20dmlsLmlv",
        "/r?to=aHR0cHM6Ly9l+dmlsLmlv",
        // A2: dotless and hex IPv4, underscore labels, semicolons, separators from decoding
        "/r?to=1572395042",
        "/r?to=0x5db8d70e",
        "/r?to=x_y.evil.io",
        "/r?x=1;to=evil.io",
        "/r;to=evil.io",
        "/r?to=evil.io;",
        "/r?to=x%26u%3Devil.io",
        "/#x%26u%3Devil.io",
        "/r/%3Fu%3Devil.io",
        // A 0x name that is not hex is a name
        "/r?to=0xevil.io",
        "/r?to=0xa.evil.io",
        // B2: decoded base64 takes the plain-text rule
        "/r?to=L1xldmlsLmlv",
        "/r?to=XC9ldmlsLmlv",
        "/r?to=aHR0cDpldmlsLmlv",
        "/r?to=d3NzOmV2aWwuaW8",
        "/r?to=ZXZpbC5pby94",
        "/r?to=ZXZpbC5pbzo0NDM",
        "/r?to=YUBldmlsLmlv",
        // B3: trailing dots on numeric hosts, dotless octal
        "/r?to=0x5db8d70e.",
        "/r?to=1572395042.",
        "/r?to=013556153416",
        // IDNA full stops, a Latin-1 soft hyphen, an NBSP
        // before a scheme and an IPv6 literal, all in base64
        "/r?to=ZXZpbOOAgmlv",
        "/r?to=ZXZpbO-8jmlv",
        "/r?to=ZXZpbO+8jmlv",
        "/r?to=ZXZpbK0urWlv",
        "/r?to=oGh0dHBzOlsyNjA2OjI4MDA6MjIwOjE6MjQ4OjE4OTM6MjVjODoxOTQ2XQ",
        // and its kin: an IDN host in Latin-1 and UTF-8, binary userinfo before a host,
        // fullwidth letters and stop, a zero-width space
        "/r?to=6XZpbC5pbw",
        "/r?to=w6l2aWwuaW8",
        "/r?to=mv9AZXZpbC5pbw",
        "/r?to=mv9A6XZpbC5pbw",
        "/r?to=772F772W772J772M77yO772J772P",
        "/r?to=ZXZpbOKAiy5pbw",
        // an all-IDN host after an ASCII separator
        "/r?to=eyJuZXh0Ijoi0L_RgNC40LzQtdGALtGA0YQifQ",
        "/r?to=YT3Qv9GA0LjQvNC10YAu0YDRhA",
        "/r?to=eCZ0bz3kvovjgYguanA",
        "/r?to=Z28g0L_RgNC40LzQtdGALtGA0YQ",
        "/r?to=eHzQv9GA0LjQvNC10YAu0YDRhA",
        "/r?to=cj3pLmlv",
        "/r?to=eyJoIjoi_C5kZSJ9",
        // MEDIUM-1c: Unicode whitespace after a separator (NBSP, U+3000, NEL; Latin-1 NBSP and
        // NEL), and ASCII separators off the old list (/ ( #!)
        "/r?to=YT3CoNC_0YDQuNC80LXRgC7RgNGE",
        "/r?to=eyJuZXh0Ijoi44CA0L_RgNC40LzQtdGALtGA0YQifQ",
        "/r?to=YT3ChdC_0YDQuNC80LXRgC7RgNGE",
        "/r?to=eC_Qv9GA0LjQvNC10YAu0YDRhA",
        "/r?to=Z28o0L_RgNC40LzQtdGALtGA0YQp",
        "/r?to=IyHQv9GA0LjQvNC10YAu0YDRhA",
        "/r?to=cj2g6S5pbw",
        "/r?to=cj2F6S5pbw",
    ];

    #[test]
    fn foreign_targets_in_any_form_ask() {
        let p = bnet();
        let base = "https://account.battle.net";
        for tail in FOREIGN_TAILS {
            let s = format!("{base}{tail}");
            assert_eq!(verdict(Some(&p), &s), Verdict::Prompt, "{s}");
        }
        // plain parts, and the pinned callback, open
        for tail in [
            "/login?ref=https%3A%2F%2Flocalbattle.net%3A1234%2Flogin-callback%2F1",
            "/login/en/?app=wtcg&version=123&lang=en-US",
            "/login/en/?app=wtcg&scope=basic_profile%20friends_list",
            "/login?state=c2VjcmV0LXN0YXRlLXZhbHVl&nonce=AAECAwQFBgcICQoLDA0ODw",
            "/login?code=0123456789&id=1234567&n=16777215",
            "/login?t=4ZxQ9_kLm2Pw-7Rt&s=abcd",
            "/",
            "/#",
            "/login?state=abcDEF123_-xyz&code=0123456789",
            // Octal needs octal digits, and stays below 2^24 here
            "/login?code=0123456789&n=077777777",
            // binary tokens that decode to a / : \ or @ byte among others still open
            "/login?nonce=mi8T5DqIAVzwQHeyDNVukQ&state=3q2-7w",
            "/flow/end",
            "/creation/flow/creation-full",
        ] {
            let s = format!("{base}{tail}");
            assert!(matches!(verdict(Some(&p), &s), Verdict::Open { .. }), "{s}");
        }
    }

    /// base64url without padding (the tests' encoder).
    fn b64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for c in bytes.chunks(3) {
            let v = c.iter().fold(0u32, |a, &b| a << 8 | u32::from(b)) << (8 * (3 - c.len()));
            for k in 0..=c.len() {
                out.push(A[(v >> (18 - 6 * k) & 63) as usize] as char);
            }
        }
        out
    }

    /// Generated so no separator is missed: an IDN host after
    /// every ASCII split character and every Unicode whitespace character, in base64 as UTF-8
    /// and (where it fits) as Latin-1, asks.
    #[test]
    fn idn_hosts_after_any_separator_ask() {
        let p = bnet();
        let seps: Vec<char> = (0u8..=0x7f)
            .map(char::from)
            .filter(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
            .chain(
                (0..=0x10_ffffu32)
                    .filter_map(char::from_u32)
                    .filter(|c| c.is_whitespace()),
            )
            .collect();
        let mut n = 0;
        for sep in seps {
            for host in ["пример.рф", "é.io"] {
                let text = format!("x{sep}{host}");
                let mut encodings = vec![text.as_bytes().to_vec()];
                if text.chars().all(|c| (c as u32) <= 0xff) {
                    encodings.push(text.chars().map(|c| c as u8).collect());
                }
                for bytes in encodings {
                    let s = format!("https://account.battle.net/r?to={}", b64(&bytes));
                    assert_eq!(verdict(Some(&p), &s), Verdict::Prompt, "{text:?} {s}");
                    n += 1;
                }
            }
        }
        assert!(n >= 240, "{n}");
    }

    /// The false-ask budget (url-broker.md §15, decided 2026-11-06): on each realistic
    /// token shape a vendor sends, the share of URLs that ask, plus two standard errors, stays
    /// under 4 %. Fixed seeds and 20 000 tokens per shape, so the result is the same on every run.
    const BUDGET: f64 = 0.04;
    const SAMPLES: usize = 20_000;

    struct Xorshift(u64);
    impl Xorshift {
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n)
                .map(|_| {
                    self.0 ^= self.0 << 13;
                    self.0 ^= self.0 >> 7;
                    self.0 ^= self.0 << 17;
                    (self.0 >> 24) as u8
                })
                .collect()
        }
    }

    fn base64url(bytes: &[u8], pad: bool) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut t = String::new();
        for c in bytes.chunks(3) {
            let v = c.iter().fold(0u32, |a, &b| a << 8 | u32::from(b)) << (8 * (3 - c.len()));
            for k in 0..=c.len() {
                t.push(A[(v >> (18 - 6 * k) & 63) as usize] as char);
            }
            for _ in c.len()..3 {
                if pad {
                    t.push('=');
                }
            }
        }
        t
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Asserts the budget for one shape: \`token\` makes the state of a Battle.net sign-in URL.
    fn within_budget(name: &str, seed: u64, token: impl Fn(&mut Xorshift) -> String) {
        let p = bnet();
        let mut r = Xorshift(seed);
        let asked = (0..SAMPLES)
            .filter(|_| {
                let s = format!("https://account.battle.net/login?state={}", token(&mut r));
                verdict(Some(&p), &s) == Verdict::Prompt
            })
            .count();
        let rate = asked as f64 / SAMPLES as f64;
        let bound = rate + 2.0 * (rate * (1.0 - rate) / SAMPLES as f64).sqrt();
        eprintln!(
            "{name}: {asked} of {SAMPLES} ask ({:.2} %, bound {:.2} %)",
            rate * 100.0,
            bound * 100.0
        );
        assert!(
            bound < BUDGET,
            "{name}: {asked} of {SAMPLES} ask, bound {bound:.4}"
        );
    }

    /// Battle.net's oauth state: base64url of 32 random bytes, \`=\` padded, sent as \`%3D\`
    /// (seen on oauth.battle.net/authorize). At UB5's punctuation rule this seed gives 685 of 20 000
    /// (3.43 %); the mean over 10 seeds is about 3.55 %, under the 4 % budget.
    #[test]
    fn battlenet_states_open() {
        within_budget("battle.net state", 0x9E37_79B9_7F4A_7C15, |r| {
            base64url(&r.bytes(32), true).replace('=', "%3D")
        });
    }

    /// LS4: Epic v2's PKCE code_challenge (base64url of a SHA-256, 43 characters, no padding;
    /// RFC 7636) on its authorize page. Its state is per attempt and of unpublished shape: the
    /// Mac pass reads its length from the broker log's ask rate, never its value.
    #[test]
    fn epic_code_challenges_open() {
        let hosts = crate::launchers::tests::egress_hosts("epic");
        let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
        let p = Profile {
            launcher: crate::launchers::by_id("epic-v2").unwrap(),
            hosts: &hosts,
        };
        let mut r = Xorshift(0x3C6E_F372_FE94_F82B);
        let asked = (0..SAMPLES)
            .filter(|_| {
                let s = format!(
                    "https://www.epicgames.com/id/authorize?client_id=c85f4c6238b04d3399bc0080e83b83fc&response_type=code&redirect_uri=http://127.0.0.1:50123/launcher/authorized&code_challenge={}&code_challenge_method=S256&state=k7Qz3n0bXcY2",
                    base64url(&r.bytes(32), false)
                );
                verdict(Some(&p), &s) == Verdict::Prompt
            })
            .count();
        let rate = asked as f64 / SAMPLES as f64;
        let bound = rate + 2.0 * (rate * (1.0 - rate) / SAMPLES as f64).sqrt();
        eprintln!(
            "epic code_challenge: {asked} of {SAMPLES} ask ({:.2} %, bound {:.2} %)",
            rate * 100.0,
            bound * 100.0
        );
        assert!(bound < BUDGET, "{asked} of {SAMPLES}, bound {bound:.4}");
    }

    /// Epic's client ids and authorization codes: 32 hex digits.
    #[test]
    fn hex_codes_open() {
        within_budget("hex code", 0x2545_F491_4F6C_DD1D, |r| hex(&r.bytes(16)));
    }

    #[test]
    fn uuids_open() {
        within_budget("uuid", 0x6A09_E667_F3BC_C908, |r| {
            let h = hex(&r.bytes(16));
            format!(
                "{}-{}-4{}-a{}-{}",
                &h[0..8],
                &h[8..12],
                &h[13..16],
                &h[17..20],
                &h[20..32]
            )
        });
    }

    /// Battle.net's login ticket: \`<region>-<32 hex>-<9 digits>\`.
    #[test]
    fn battlenet_tickets_open() {
        within_budget("battle.net ticket", 0xBB67_AE85_84CA_A73B, |r| {
            let n = r.bytes(4).iter().fold(0u64, |a, &b| a * 256 + u64::from(b));
            format!("EU-{}-{}", hex(&r.bytes(16)), n % 900_000_000 + 100_000_000)
        });
    }

    /// A JWT reads as a dotted host name and a JSON state holds a \`/\`: both ask every time.
    /// A vendor whose state has such a shape needs an allowlisted exact parameter, never a looser
    /// rule (url-broker.md §15).
    #[test]
    fn jwt_and_json_states_ask() {
        let p = bnet();
        let head = base64url(br#"{"alg":"HS256","typ":"JWT"}"#, false);
        let body = base64url(br#"{"nonce":"q8Zk3v0bXcY2","exp":1762000000}"#, false);
        let jwt = format!("{head}.{body}.{}", base64url(&[7; 32], false));
        let json = base64url(br#"{"n":"q8Zk3v0bXcY2","r":"/account/overview"}"#, false);
        for t in [jwt, json] {
            let s = format!("https://account.battle.net/login?state={t}");
            assert_eq!(verdict(Some(&p), &s), Verdict::Prompt, "{t}");
        }
    }

    /// UB5 (url-broker.md §15): an IDN host after Unicode punctuation in decoded binary asks. The
    /// twelve measured payloads, then every Ps, Pe, Po, Pi and Pf character in front of one, in
    /// UTF-8 and, where it fits, Latin-1.
    #[test]
    fn idn_hosts_after_unicode_punctuation_ask() {
        let p = bnet();
        let asks = |bytes: &[u8]| {
            let s = format!(
                "https://account.battle.net/login?state={}",
                base64url(bytes, false)
            );
            verdict(Some(&p), &s) == Verdict::Prompt
        };
        let latin1 = |s: &str| s.chars().map(|c| c as u32 as u8).collect::<Vec<u8>>();
        for t in [
            "「пример.рф」",
            "x「пример.рф」",
            "x【пример.рф】",
            "x《пример.рф》",
            "x、пример.рф",
            "x・пример.рф",
            "x।пример.рф",
            "x﹁пример.рф﹂",
            "x«пример.рф»",
        ] {
            assert!(asks(t.as_bytes()), "{t}");
        }
        for t in ["x«é.io»", "x¡é.io", "x·é.io"] {
            assert!(asks(&latin1(t)), "{t} (Latin-1)");
        }
        let mut n = 0;
        for &(a, b) in crate::punct::RANGES {
            for c in (a..=b).filter_map(char::from_u32) {
                assert!(
                    asks(format!("x{c}пример.рф").as_bytes()),
                    "U+{:04X}",
                    c as u32
                );
                if (c as u32) < 0x100 {
                    assert!(
                        asks(&latin1(&format!("x{c}é.io"))),
                        "U+{:04X} Latin-1",
                        c as u32
                    );
                }
                n += 1;
            }
        }
        assert!(n > 700, "{n} punctuation characters");
    }

    #[test]
    fn rate_opens() {
        let t0 = Instant::now();
        let mut l = Limiter::new(t0);
        for _ in 0..5 {
            assert!(l.admit_open(t0));
        }
        assert!(!l.admit_open(t0));
        assert!(!l.admit_open(t0 + Duration::from_millis(1900)));
        assert!(l.admit_open(t0 + Duration::from_millis(2100)));
        assert!(!l.admit_open(t0 + Duration::from_millis(2200)));
        // the bucket never holds more than its burst
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..5 {
            assert!(l.admit_open(later));
        }
        assert!(!l.admit_open(later));
    }

    #[test]
    fn rate_requests_and_notices() {
        let t0 = Instant::now();
        let mut l = Limiter::new(t0);
        for _ in 0..20 {
            assert!(l.admit_request(t0));
        }
        assert!(!l.admit_request(t0));
        assert!(l.admit_request(t0 + Duration::from_millis(260)));
        assert!(l.admit_notice(t0));
        assert!(!l.admit_notice(t0 + Duration::from_secs(599)));
        assert!(l.admit_notice(t0 + Duration::from_secs(601)));
    }

    #[test]
    fn rate_prompts() {
        let t0 = Instant::now();
        let mut l = Limiter::new(t0);
        assert!(l.admit_prompt(t0));
        // one on screen at a time, whatever the time
        assert!(!l.admit_prompt(t0 + Duration::from_secs(60)));
        l.prompt_done();
        assert!(!l.admit_prompt(t0 + Duration::from_secs(5)), "1 per 10 s");
        assert!(l.admit_prompt(t0 + Duration::from_secs(11)));
        // a clock that goes backwards adds nothing
        l.prompt_done();
        assert!(!l.admit_prompt(t0));
    }
}

//! URL parse and normalise for the broker: https only, read exactly as a browser (WHATWG URL)
//! reads the same bytes, everything ambiguous refused. The string that is opened is rebuilt from
//! the parsed parts ([`Url::to_open`]), never passed through as it came.

/// The longest URL accepted, in bytes.
pub const MAX_URL: usize = 8192;
/// At most this many query parameter names are kept for the log, each cut to [`MAX_PARAM_NAME`].
pub const MAX_PARAMS_LOGGED: usize = 32;
pub const MAX_PARAM_NAME: usize = 32;

/// Why a URL is refused (the wire reply's reason code and the log's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not `https://`.
    Scheme,
    /// Not a URL this parser reads the way a browser does (controls, userinfo, backslash, ...).
    Syntax,
    /// A host that is not a public DNS name: IP forms, single labels, local names, IDN.
    Host,
    /// Longer than [`MAX_URL`].
    Length,
}

impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Refusal::Scheme => "scheme",
            Refusal::Syntax => "syntax",
            Refusal::Host => "host",
            Refusal::Length => "length",
        }
    }
}

/// A parsed https URL (or, in a debug build under the test profile, the fake OAuth page:
/// [`parse_test_page`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// `http` instead of `https`: only [`parse_test_page`] sets it.
    http: bool,
    host: String,
    port: Option<u16>,
    /// Path, query and fragment, starting with `/`, printable ASCII.
    rest: String,
}

/// Host names that resolve to this Mac or its LAN, never opened from a guest.
const LOCAL_SUFFIXES: &[&str] = &["localhost", "local", "internal", "home.arpa", "lan"];

/// Where a byte of the path, query or fragment is.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    Path,
    Query,
    Fragment,
}

/// Bytes kept as they are, per WHATWG's percent-encode sets for a special scheme (path, special
/// query, fragment); every other byte, non-ASCII and space included, is percent-encoded, as
/// browsers send them (review 2026-11-05, M4).
fn keep_in_rest(part: Part, b: u8) -> bool {
    b.is_ascii_graphic()
        && match part {
            Part::Path => !matches!(b, b'"' | b'<' | b'>' | b'`' | b'{' | b'}'),
            Part::Query => !matches!(b, b'"' | b'<' | b'>' | b'\''),
            Part::Fragment => !matches!(b, b'"' | b'<' | b'>' | b'`'),
        }
}

/// The scheme a refused URL names (for the log): lowercase letters, digits, `+`, `-`, `.`, at
/// most 32 bytes; None when there is none.
pub fn scheme_of(input: &[u8]) -> Option<String> {
    let end = input.iter().position(|&b| b == b':')?;
    let s = &input[..end];
    (!s.is_empty()
        && s.len() <= 32
        && s[0].is_ascii_alphabetic()
        && s.iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then(|| String::from_utf8_lossy(s).to_ascii_lowercase())
}

/// Parse `input` (UTF-8) as an https URL.
pub fn parse(input: &[u8]) -> Result<Url, Refusal> {
    if input.len() > MAX_URL {
        return Err(Refusal::Length);
    }
    let s = std::str::from_utf8(input).map_err(|_| Refusal::Syntax)?;
    // WHATWG strips tab, LF and CR anywhere and C0/space at the ends: a URL holding any of them
    // reads differently there, so none is accepted. A backslash is a path separator to a browser
    // in special schemes; refused rather than translated.
    if s.bytes().any(|b| b < 0x21 || b == 0x7f || b == b'\\') {
        return Err(Refusal::Syntax);
    }
    let Some(colon) = s.find(':') else {
        return Err(Refusal::Syntax);
    };
    if !s[..colon].eq_ignore_ascii_case("https") {
        return Err(if scheme_of(input).is_some() {
            Refusal::Scheme
        } else {
            Refusal::Syntax
        });
    }
    // Browsers also read `https:host`, `https:/host` and `https:///host` as `https://host`;
    // only the plain form is taken.
    let after = s[colon + 1..].strip_prefix("//").ok_or(Refusal::Syntax)?;
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(end);
    if authority.is_empty() || authority.contains('@') {
        return Err(Refusal::Syntax);
    }
    if !authority.is_ascii() || authority.contains(['%', '[', ']']) {
        return Err(Refusal::Host);
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, parse_port(p)?),
        None => (authority, None),
    };
    let host = normalise_host(host)?;
    bounded(Url {
        http: false,
        host,
        port,
        rest: rebuild_rest(rest),
    })
}

/// The URL when what is opened stays within [`MAX_URL`] too (percent-encoding a byte triples it:
/// a fuzz find, 3975 bytes of `<` rebuilt to more than 8192).
fn bounded(u: Url) -> Result<Url, Refusal> {
    if u.to_open().len() > MAX_URL {
        return Err(Refusal::Length);
    }
    Ok(u)
}

/// Path, query and fragment as a browser sends them: `/` first, every byte outside WHATWG's
/// sets percent-encoded.
fn rebuild_rest(rest: &str) -> String {
    // an empty path is "/" to a browser (also before "?" and "#")
    let mut out = String::with_capacity(rest.len() + 1);
    if !rest.starts_with('/') {
        out.push('/');
    }
    let mut part = Part::Path;
    for &b in rest.as_bytes() {
        match (part, b) {
            (Part::Path, b'?') => part = Part::Query,
            (Part::Path | Part::Query, b'#') => part = Part::Fragment,
            _ => {}
        }
        if keep_in_rest(part, b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The test profile's page (docs/designs/url-broker.md §13): exactly `http://127.0.0.1:<port>`
/// followed by `/`, with the other rules of [`parse`] (length, no control, space or backslash,
/// UTF-8). Debug builds (or the `test-profile` feature) only; nothing else ever reads an http URL
/// or an IP host.
#[cfg(any(debug_assertions, feature = "test-profile"))]
pub fn parse_test_page(input: &[u8], port: u16) -> Result<Url, Refusal> {
    if input.len() > MAX_URL {
        return Err(Refusal::Length);
    }
    let s = std::str::from_utf8(input).map_err(|_| Refusal::Syntax)?;
    if s.bytes().any(|b| b < 0x21 || b == 0x7f || b == b'\\') {
        return Err(Refusal::Syntax);
    }
    let rest = s
        .strip_prefix(&format!("http://127.0.0.1:{port}"))
        .filter(|r| r.starts_with('/'))
        .ok_or(Refusal::Host)?;
    bounded(Url {
        http: true,
        host: "127.0.0.1".into(),
        port: Some(port),
        rest: rebuild_rest(rest),
    })
}

/// A port: digits only (leading zeros allowed, as in browsers), 1-65535; empty or 443 is the
/// default (None).
fn parse_port(p: &str) -> Result<Option<u16>, Refusal> {
    if p.is_empty() {
        return Ok(None);
    }
    if p.len() > 5 || !p.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::Host);
    }
    match p.parse::<u32>() {
        Ok(443) => Ok(None),
        Ok(n @ 1..=65535) => Ok(Some(n as u16)),
        _ => Err(Refusal::Host),
    }
}

/// A public DNS name: LDH labels, lowercased, one trailing dot dropped; no IPv4 form, no single
/// label, no local name.
fn normalise_host(h: &str) -> Result<String, Refusal> {
    let h = h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        return Err(Refusal::Host);
    }
    let labels: Vec<&str> = h.split('.').collect();
    if labels.len() < 2 {
        return Err(Refusal::Host);
    }
    for l in &labels {
        let b = l.as_bytes();
        if b.is_empty()
            || b.len() > 63
            || b[0] == b'-'
            || b[b.len() - 1] == b'-'
            || !b
                .iter()
                .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(Refusal::Host);
        }
    }
    // WHATWG reads a host whose last label is a number (decimal, or 0x hex) as an IPv4 address.
    let last = labels[labels.len() - 1];
    let hex = last.strip_prefix("0x");
    if last.bytes().all(|c| c.is_ascii_digit())
        || hex.is_some_and(|x| x.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(Refusal::Host);
    }
    if LOCAL_SUFFIXES.iter().any(|s| label_suffix(&h, s)) {
        return Err(Refusal::Host);
    }
    Ok(h)
}

/// True when `host` is `suffix` or ends with `.suffix` (whole labels: `localbattle.net` is not
/// under `battle.net`).
pub fn label_suffix(host: &str, suffix: &str) -> bool {
    host == suffix || host.strip_suffix(suffix).is_some_and(|p| p.ends_with('.'))
}

impl Url {
    pub fn host(&self) -> &str {
        &self.host
    }
    /// The port when it is not 443.
    pub fn port(&self) -> Option<u16> {
        self.port
    }
    /// The URL to open: `https://<host>[:<port>]<rest>` (`http` for the test page), printable
    /// ASCII.
    pub fn to_open(&self) -> String {
        let port = self.port.map(|p| format!(":{p}")).unwrap_or_default();
        let scheme = if self.http { "http" } else { "https" };
        format!("{scheme}://{}{port}{}", self.host, self.rest)
    }
    /// True for the test profile's page only ([`parse_test_page`]).
    pub fn is_test_page(&self) -> bool {
        self.http
    }
    /// The path, raw (up to the query or fragment).
    pub fn path(&self) -> &str {
        let end = self.rest.find(['?', '#']).unwrap_or(self.rest.len());
        &self.rest[..end]
    }
    /// The fragment without its `#`, raw; empty when there is none.
    pub fn fragment(&self) -> &str {
        self.rest.split_once('#').map_or("", |(_, f)| f)
    }
    /// The query's `name=value` pairs, raw (not decoded).
    pub fn query_pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        let q = match self.rest.split_once('?') {
            Some((_, q)) => q.split('#').next().unwrap_or(""),
            None => "",
        };
        q.split('&')
            .filter(|p| !p.is_empty())
            .map(|p| p.split_once('=').unwrap_or((p, "")))
    }
    /// The query parameter names for the log (never the values: they carry codes and tokens).
    pub fn param_names(&self) -> Vec<String> {
        self.query_pairs()
            .take(MAX_PARAMS_LOGGED)
            .map(|(n, _)| {
                let d = percent_decode(n);
                let d: String = d
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                            c
                        } else {
                            '_'
                        }
                    })
                    .take(MAX_PARAM_NAME)
                    .collect();
                d
            })
            .collect()
    }
}

/// Percent-decode once (`+` stays `+`); invalid escapes are kept; the bytes are read as UTF-8,
/// lossy.
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2]))
        {
            out.push(h << 4 | l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|v| v as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> String {
        parse(s.as_bytes())
            .unwrap_or_else(|e| panic!("{s}: {e:?}"))
            .to_open()
    }
    fn no(s: &str) -> Refusal {
        match parse(s.as_bytes()) {
            Ok(u) => panic!("{s} accepted as {}", u.to_open()),
            Err(e) => e,
        }
    }

    #[test]
    fn accepts_and_normalises() {
        assert_eq!(
            ok("https://www.EpicGames.com"),
            "https://www.epicgames.com/"
        );
        assert_eq!(
            ok("HTTPS://battle.net./login?x=1#f"),
            "https://battle.net/login?x=1#f"
        );
        assert_eq!(ok("https://a.b.com:443/p"), "https://a.b.com/p");
        assert_eq!(ok("https://a.b.com:0443/p"), "https://a.b.com/p");
        assert_eq!(ok("https://a.b.com:/p"), "https://a.b.com/p");
        assert_eq!(ok("https://a.b.com:8443/p"), "https://a.b.com:8443/p");
        assert_eq!(
            ok("https://a.com?q={\"a\":1}"),
            "https://a.com/?q={%22a%22:1}"
        );
        assert_eq!(ok("https://a.com/caf\u{e9}"), "https://a.com/caf%C3%A9");
        assert_eq!(
            ok("https://xn--bcher-kva.example/"),
            "https://xn--bcher-kva.example/"
        );
        assert_eq!(ok("https://a.com#@evil.com"), "https://a.com/#@evil.com");
        // per-part encode sets, as browsers send them
        assert_eq!(
            ok("https://a.com/p|^{x}`?q='|^{}`#f'{}`|"),
            "https://a.com/p|^%7Bx%7D%60?q=%27|^{}`#f'{}%60|"
        );
        // the rebuilt URL parses to itself
        for s in [
            "https://a.com",
            "https://a.com?x",
            "https://a.com:8443#f",
            "https://a.com/caf\u{e9}",
        ] {
            let u = parse(s.as_bytes()).unwrap();
            assert_eq!(parse(u.to_open().as_bytes()).unwrap(), u);
        }
        assert_eq!(parse(b"https://a.com:8443/").unwrap().port(), Some(8443));
    }

    #[test]
    fn refuses_other_schemes() {
        for s in [
            "http://epicgames.com/",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,x",
            "mailto:a@b.com",
            "com.epicgames.launcher://store",
            "battlenet://x",
            "ftp://a.com/",
        ] {
            assert_eq!(no(s), Refusal::Scheme, "{s}");
        }
        assert_eq!(scheme_of(b"Battlenet://x").as_deref(), Some("battlenet"));
        assert_eq!(scheme_of(b"://x"), None);
    }

    #[test]
    fn refuses_what_browsers_read_differently() {
        for s in [
            "https:epicgames.com",
            "https:/epicgames.com",
            "https:///epicgames.com",
            "https://evil.com\\@epicgames.com",
            "https://epicgames.com\\evil",
            "https://user@epicgames.com/",
            "https://epicgames.com:443@evil.com/",
            "https://evil\t.com/",
            "https://evil\n.com/",
            " https://a.com/",
            "https://a.com/ x",
            "https://a.com/\u{7f}",
            "https:",
            "https://",
            "https:///",
            "",
        ] {
            assert_eq!(no(s), Refusal::Syntax, "{s:?}");
        }
        assert_eq!(parse(&[b'h', 0xff]), Err(Refusal::Syntax));
    }

    #[test]
    fn refuses_non_public_hosts() {
        for s in [
            "https://127.0.0.1/",
            "https://3232235777/",
            "https://0x7f.1/",
            "https://a.0x7f/",
            "https://1.2.3.4.5/",
            "https://a.b.12/",
            "https://[::1]/",
            "https://localhost/",
            "https://foo.localhost/",
            "https://printer.local/",
            "https://intranet/",
            "https://router.home.arpa/",
            "https://x.internal/",
            "https://epicgames.com%2eevil.io/",
            "https://b\u{fc}cher.example/",
            "https://evil.com:99999/",
            "https://evil.com:0/",
            "https://evil.com:1a/",
            "https://a.com:1:2/",
            "https://-a.com/",
            "https://a-.com/",
            "https://a..com/",
            "https://a_b.com/",
            "https://.a.com/",
        ] {
            assert_eq!(no(s), Refusal::Host, "{s:?}");
        }
        let long = format!("https://{}.com/", "a".repeat(64));
        assert_eq!(no(&long), Refusal::Host);
        let long = format!("https://{}com/", "a.".repeat(130));
        assert_eq!(no(&long), Refusal::Host);
    }

    #[test]
    fn length_limit() {
        let base = "https://a.com/";
        let at = format!("{base}{}", "x".repeat(MAX_URL - base.len()));
        assert!(parse(at.as_bytes()).is_ok());
        let over = format!("{at}x");
        assert_eq!(no(&over), Refusal::Length);
        // what is opened is bounded too: < is sent as %3C (fuzz find, U3)
        let grows = format!("{base}{}", "<".repeat(3000));
        assert_eq!(no(&grows), Refusal::Length);
        let fits = format!("{base}{}", "<".repeat((MAX_URL - base.len()) / 3));
        assert!(parse(fits.as_bytes()).unwrap().to_open().len() <= MAX_URL);
    }

    #[test]
    fn suffix_is_label_based() {
        assert!(label_suffix("battle.net", "battle.net"));
        assert!(label_suffix("eu.account.battle.net", "battle.net"));
        assert!(!label_suffix("localbattle.net", "battle.net"));
        assert!(!label_suffix("battle.net.evil.io", "battle.net"));
        assert!(!label_suffix("net", "battle.net"));
    }

    #[test]
    fn query_and_names() {
        let u = parse(b"https://a.com/p?redirect_uri=http%3A%2F%2F127.0.0.1%3A5000%2Fcb&code=SECRET&&x#frag?y=1")
            .unwrap();
        let pairs: Vec<_> = u.query_pairs().collect();
        assert_eq!(
            pairs,
            [
                ("redirect_uri", "http%3A%2F%2F127.0.0.1%3A5000%2Fcb"),
                ("code", "SECRET"),
                ("x", "")
            ]
        );
        assert_eq!(u.param_names(), ["redirect_uri", "code", "x"]);
        assert_eq!(percent_decode(pairs[0].1), "http://127.0.0.1:5000/cb");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        let many: String = (0..40).map(|i| format!("p{i}=1&")).collect();
        let u = parse(format!("https://a.com/?{many}").as_bytes()).unwrap();
        assert_eq!(u.param_names().len(), MAX_PARAMS_LOGGED);
        let u =
            parse(format!("https://a.com/?{}=1&a%20b%3Cc=2", "n".repeat(50)).as_bytes()).unwrap();
        let names = u.param_names();
        assert_eq!(names[0].len(), MAX_PARAM_NAME);
        assert_eq!(names[1], "a_b_c");
        assert!(!names.concat().contains("SECRET"));
    }
}

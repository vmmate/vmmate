//! The signed update feed (docs/designs/updater.md, "Feed").
//!
//! One small JSON file at the feed URL, the envelope:
//!
//! ```json
//! {"vmmate_feed": 1, "key_id": "<16 hex>", "signature": "<DER ECDSA, hex>", "payload": "<JSON text>"}
//! ```
//!
//! `payload` is the signed text itself (a JSON string), so what was signed is exactly what is
//! parsed: no canonical form is needed. Inside it:
//!
//! ```json
//! {"format": 1, "product": "vmmate", "channel": "release", "sequence": 7,
//!  "issued_at": 1792000000, "expires_at": 1807552000,
//!  "release": {"version": "0.2.0", "build": 202611011200, "url": "vmmate-0.2.0.zip",
//!              "size": 176000000, "sha256": "<64 hex>", "installed_size": 661000000,
//!              "bundle_id": "com.oleg.vmmate", "team_id": "FK4W6G9MQH",
//!              "min_macos": "27.0", "notes": "plain text"},
//!  "security_build": 202610150900,
//!  "earlier": [{"version": "0.1.9", "build": 202610150900, ...}],
//!  "revoked_keys": ["<16 hex key id>"]}
//! ```
//!
//! `earlier` (optional) lists older versions, newest first, each with the same fields as
//! `release`: a license key with 12 months of new versions is offered the newest one it includes.
//! `security_build` (optional, 0 = none) is the newest build with a needed security fix: an app
//! older than it gets a version with the fix whatever its key includes.
//!
//! `revoked_keys` (optional, signed like the rest) retires feed keys: a Mac that accepted a feed
//! naming a key remembers it (`Remembered::revoked_keys`, its own file too) and from then on
//! trusts no feed signed by it, even one that does not mention the revocation. Only a key in
//! `keys::REVOKER_KEYS` (the offline recovery key) may sign a revocation, and never of itself,
//! so a stolen everyday key cannot lock out the key that replaces it.
//!
//! Checked, in this order, before anything else is fetched: envelope size and shape, a key the
//! app trusts and has not seen revoked, the signature over `crypto::DOMAIN || payload`, then the payload: product and
//! channel, the sequence against the highest one this Mac has seen (replay of an older feed) and
//! against now + `MAX_SKEW_S` (sequences are Unix times; a future one would end replay protection),
//! issue and expiry times (a frozen feed stops being served as current), and the release's
//! bundle id, team, size limits, hash shape and URL.

use serde::Deserialize;

use crate::crypto::PublicKey;
use crate::version::{AppVersion, build_day, parse_build, parse_short};

/// Largest feed file accepted (bytes).
pub const MAX_FEED_BYTES: u64 = 64 * 1024;
/// Largest update archive accepted (bytes).
pub const MAX_ARCHIVE_BYTES: u64 = 4 << 30;
/// Largest unpacked app accepted (bytes).
pub const MAX_INSTALLED_BYTES: u64 = 16 << 30;
/// Clock skew allowed for `issued_at` in the future (seconds).
pub const MAX_SKEW_S: u64 = 24 * 3600;
/// Longest validity a feed may claim (seconds).
/// 45 days (security audit L2): a network attacker who keeps serving the last feed this Mac saw
/// can hold back an update at most this long; releases re-sign the feed every 14 days
/// (`package.sh feed`'s default validity).
pub const MAX_VALIDITY_S: u64 = 45 * 24 * 3600;
/// Most key ids one feed may revoke.
pub const MAX_REVOKED: usize = 8;
/// Most earlier versions one feed may list (they fit in [`MAX_FEED_BYTES`]).
pub const MAX_EARLIER: usize = 48;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedError {
    /// Not a feed, or malformed.
    Malformed(String),
    /// Signed by a key this app does not trust.
    UnknownKey(String),
    /// The signature does not verify.
    BadSignature,
    /// Product, channel, bundle or team not this app's.
    WrongTarget(String),
    /// Older than a feed this Mac has already seen.
    Replayed { sequence: u64, floor: u64 },
    /// Past its expiry, or issued in the future.
    Stale(String),
    /// Signed by a key a feed this Mac accepted earlier revoked.
    RevokedKey(String),
}

impl std::fmt::Display for FeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FeedError::Malformed(m) => write!(f, "the update feed is malformed: {m}"),
            FeedError::UnknownKey(k) => {
                write!(f, "the update feed is signed by an unknown key {k}")
            }
            FeedError::BadSignature => write!(f, "the update feed's signature is not valid"),
            FeedError::WrongTarget(m) => write!(f, "the update feed is not for this app: {m}"),
            FeedError::Replayed { sequence, floor } => write!(
                f,
                "the update feed is older than one already seen (sequence {sequence} < {floor})"
            ),
            FeedError::Stale(m) => write!(f, "the update feed is out of date: {m}"),
            FeedError::RevokedKey(k) => {
                write!(f, "the update feed is signed by the revoked key {k}")
            }
        }
    }
}

/// What the app expects a feed to be for.
#[derive(Debug, Clone)]
pub struct Expect {
    pub product: String,
    pub channel: String,
    pub bundle_id: String,
    pub team_id: String,
    /// Local test transports: plain `http://` to 127.0.0.1 / localhost / [::1], and `file:///`
    /// absolute paths (a feed and archive on this Mac: scripts/test-update-rc.sh). Never on in
    /// the shipped app (only a `VMMATE_UPDATE_FEED` override sets it, which release builds ignore).
    pub allow_loopback_http: bool,
}

/// A verified feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    pub sequence: u64,
    pub issued_at: u64,
    pub expires_at: u64,
    pub key_id: String,
    /// The newest version.
    pub release: Release,
    /// Older versions, newest first.
    pub earlier: Vec<Release>,
    /// The newest build with a needed security fix, or 0.
    pub security_build: u64,
    /// Key ids this feed revokes (lowercase 16 hex), for the caller to remember.
    pub revoked_keys: Vec<String>,
}

/// Which keys may revoke and which are revoked (by key id).
#[derive(Debug, Clone, Default)]
pub struct KeyTrust {
    /// Key ids allowed to sign a feed that carries `revoked_keys` (`keys::REVOKER_KEYS`).
    pub revokers: Vec<String>,
    /// Key ids this Mac has seen revoked: never trusted again.
    pub revoked: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: AppVersion,
    /// Absolute URL of the archive.
    pub url: String,
    pub size: u64,
    pub sha256: [u8; 32],
    pub installed_size: u64,
    pub bundle_id: String,
    pub team_id: String,
    pub min_macos: (u32, u32),
    pub notes: String,
}

/// Which signed envelope a file is: its tag field (`{"<tag>": 1, …}`). One envelope type for all
/// of them, so both tags are fields of it: a file carrying the other kind's tag, or both, is
/// refused before any key is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    /// The app feed (`appcast.json`): `vmmate_feed`.
    Feed,
    /// The compat DB update (`compatdb.json`, compatdb.rs): `vmmate_compatdb`.
    CompatDb,
}

/// A kind of signed envelope: the one verifier ([`open`]) is parametrised by it (no-bottles 3.8,
/// review Q3). The signature covers `crypto::DOMAIN || domain || payload`: a kind's `domain`
/// line keeps its signatures from ever verifying as another kind's. The app feed's domain is
/// empty (its payload is JSON and starts with `{`; every other kind's domain starts with a
/// letter), so feeds signed before kinds existed still verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kind {
    pub tag: Tag,
    /// The second domain line under `crypto::DOMAIN` (empty for the app feed); must not start
    /// with `{`, `[` or whitespace (no JSON payload of another kind can begin with it).
    pub domain: &'static [u8],
    /// Largest envelope file accepted (bytes).
    pub max_bytes: u64,
}

/// The app feed.
pub const APPCAST: Kind = Kind {
    tag: Tag::Feed,
    domain: b"",
    max_bytes: MAX_FEED_BYTES,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(default)]
    vmmate_feed: Option<u32>,
    #[serde(default)]
    vmmate_compatdb: Option<u32>,
    key_id: String,
    signature: String,
    payload: String,
}

/// An envelope whose signature verified: the signer's key id and the signed payload text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub key_id: String,
    pub payload: String,
}

/// The bytes a `kind` signature covers after `crypto::DOMAIN` (which `PublicKey::verify` and
/// `TestSigner::sign` add themselves): `kind.domain || payload`.
pub fn signed_message(kind: &Kind, payload: &str) -> Vec<u8> {
    let mut m = Vec::with_capacity(kind.domain.len() + payload.len());
    m.extend_from_slice(kind.domain);
    m.extend_from_slice(payload.as_bytes());
    m
}

/// The one envelope check for every kind: size, shape, this kind's tag (version 1) and no other,
/// a key among `keys` that is not in `revoked`, and the signature over
/// `crypto::DOMAIN || kind.domain || payload`. The payload is returned unparsed: only signed
/// bytes go on to the kind's own checks.
pub fn open(
    bytes: &[u8],
    kind: &Kind,
    keys: &[PublicKey],
    revoked: &[String],
) -> Result<Opened, FeedError> {
    if bytes.len() as u64 > kind.max_bytes {
        return Err(bad(format!("larger than {} KiB", kind.max_bytes >> 10)));
    }
    let env: Envelope = serde_json::from_slice(bytes).map_err(|e| bad(format!("envelope: {e}")))?;
    let (mine, other) = match kind.tag {
        Tag::Feed => (env.vmmate_feed, env.vmmate_compatdb),
        Tag::CompatDb => (env.vmmate_compatdb, env.vmmate_feed),
    };
    if other.is_some() {
        return Err(bad("another kind of signed file"));
    }
    match mine {
        Some(1) => {}
        Some(v) => return Err(bad(format!("envelope version {v}"))),
        None => return Err(bad("not this kind of signed file")),
    }
    let key = keys
        .iter()
        .find(|k| k.id() == env.key_id)
        .ok_or_else(|| FeedError::UnknownKey(env.key_id.chars().take(32).collect()))?;
    // before the signature is even looked at: a revoked key is not trusted
    if revoked.contains(&env.key_id) {
        return Err(FeedError::RevokedKey(env.key_id));
    }
    let sig = crate::sys::unhex(&env.signature).ok_or_else(|| bad("signature is not hex"))?;
    if !key.verify(&signed_message(kind, &env.payload), &sig) {
        return Err(FeedError::BadSignature);
    }
    Ok(Opened {
        key_id: env.key_id,
        payload: env.payload,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    format: u32,
    product: String,
    channel: String,
    sequence: u64,
    issued_at: u64,
    expires_at: u64,
    release: RawRelease,
    #[serde(default)]
    earlier: Vec<RawRelease>,
    #[serde(default)]
    security_build: u64,
    #[serde(default)]
    revoked_keys: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRelease {
    version: String,
    build: u64,
    url: String,
    size: u64,
    sha256: String,
    installed_size: u64,
    bundle_id: String,
    team_id: String,
    min_macos: String,
    #[serde(default)]
    notes: String,
}

fn bad(m: impl Into<String>) -> FeedError {
    FeedError::Malformed(m.into())
}

/// Verify a feed file's bytes. `feed_url` resolves a relative archive URL; `floor` is the
/// highest sequence this Mac accepted before; `now` is Unix seconds. No key revoked, none may
/// revoke (`verify_with` takes them).
pub fn verify(
    bytes: &[u8],
    keys: &[PublicKey],
    expect: &Expect,
    feed_url: &str,
    floor: u64,
    now: u64,
) -> Result<Feed, FeedError> {
    verify_with(
        bytes,
        keys,
        &KeyTrust::default(),
        expect,
        feed_url,
        floor,
        now,
    )
}

/// `verify` with the revocation state: a key in `trust.revoked` is not trusted, and a feed that
/// revokes keys must be signed by one of `trust.revokers` and not revoke its own signer.
pub fn verify_with(
    bytes: &[u8],
    keys: &[PublicKey],
    trust: &KeyTrust,
    expect: &Expect,
    feed_url: &str,
    floor: u64,
    now: u64,
) -> Result<Feed, FeedError> {
    let env = open(bytes, &APPCAST, keys, &trust.revoked)?;
    // Only signed bytes from here on.
    let p: Payload =
        serde_json::from_str(&env.payload).map_err(|e| bad(format!("payload: {e}")))?;
    if p.format != 1 {
        return Err(bad(format!("payload format {}", p.format)));
    }
    if p.revoked_keys.len() > MAX_REVOKED
        || p.revoked_keys
            .iter()
            .any(|k| k.len() != 16 || !k.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
    {
        return Err(bad(
            "revoked_keys: at most 8 key ids of 16 lowercase hex digits",
        ));
    }
    if !p.revoked_keys.is_empty() {
        if !trust.revokers.contains(&env.key_id) {
            return Err(bad("revoked_keys in a feed not signed by the recovery key"));
        }
        if p.revoked_keys.contains(&env.key_id) {
            return Err(bad("revoked_keys names the key that signed the feed"));
        }
    }
    if p.product != expect.product || p.channel != expect.channel {
        return Err(FeedError::WrongTarget(format!(
            "{}/{} (this app: {}/{})",
            p.product, p.channel, expect.product, expect.channel
        )));
    }
    if p.sequence == 0 {
        return Err(bad("sequence 0"));
    }
    if p.sequence < floor {
        return Err(FeedError::Replayed {
            sequence: p.sequence,
            floor,
        });
    }
    // Sequences are Unix times (package.sh step_feed). A feed from the future would raise this
    // Mac's floor past every honest feed: one signed with sequence u64::MAX by a leaked key would
    // end replay protection for good (it outlives the key's revocation).
    if p.sequence > now.saturating_add(MAX_SKEW_S) {
        return Err(FeedError::Stale(
            "sequence in the future (check the Mac's clock)".into(),
        ));
    }
    if p.expires_at <= p.issued_at || p.expires_at - p.issued_at > MAX_VALIDITY_S {
        return Err(bad("validity period"));
    }
    if p.issued_at > now.saturating_add(MAX_SKEW_S) {
        return Err(FeedError::Stale(
            "issued in the future (check the Mac's clock)".into(),
        ));
    }
    if p.expires_at <= now {
        return Err(FeedError::Stale("expired".into()));
    }
    let release = release(p.release, expect, feed_url)?;
    if p.security_build > release.version.build {
        return Err(bad("security_build is newer than the release"));
    }
    if p.earlier.len() > MAX_EARLIER {
        return Err(bad(format!("more than {MAX_EARLIER} earlier versions")));
    }
    let mut earlier: Vec<Release> = Vec::with_capacity(p.earlier.len());
    for r in p.earlier {
        let r = self::release(r, expect, feed_url)?;
        if !earlier
            .last()
            .unwrap_or(&release)
            .version
            .newer_than(&r.version)
        {
            return Err(bad("earlier versions must be listed newest first"));
        }
        earlier.push(r);
    }
    Ok(Feed {
        sequence: p.sequence,
        issued_at: p.issued_at,
        expires_at: p.expires_at,
        key_id: env.key_id,
        release,
        earlier,
        security_build: p.security_build,
        revoked_keys: p.revoked_keys,
    })
}

/// Check one version a signed feed names, the newest or an earlier one, by the same rules.
fn release(r: RawRelease, expect: &Expect, feed_url: &str) -> Result<Release, FeedError> {
    if r.bundle_id != expect.bundle_id {
        return Err(FeedError::WrongTarget(format!("bundle {}", r.bundle_id)));
    }
    if r.team_id != expect.team_id {
        return Err(FeedError::WrongTarget(format!("team {}", r.team_id)));
    }
    parse_short(&r.version).ok_or_else(|| bad("version"))?;
    let version = AppVersion::parse(&r.version, &r.build.to_string())
        .filter(|v| parse_build(&v.build.to_string()).is_some())
        .ok_or_else(|| bad("version or build"))?;
    if r.size == 0 || r.size > MAX_ARCHIVE_BYTES {
        return Err(bad("archive size"));
    }
    if r.installed_size < r.size || r.installed_size > MAX_INSTALLED_BYTES {
        return Err(bad("installed size"));
    }
    if r.sha256.len() != 64 || !r.sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return Err(bad("sha256 must be 64 lowercase hex digits"));
    }
    let mut sha = [0u8; 32];
    sha.copy_from_slice(&crate::sys::unhex(&r.sha256).ok_or_else(|| bad("sha256"))?);
    let min_macos = crate::sys::parse_major_minor(&r.min_macos)
        .filter(|_| r.min_macos.len() <= 8)
        .ok_or_else(|| bad("min_macos"))?;
    if r.notes.chars().count() > 2000 || r.notes.chars().any(|c| c.is_control() && c != '\n') {
        return Err(bad("notes"));
    }
    let url = resolve(feed_url, &r.url, expect.allow_loopback_http).map_err(bad)?;
    Ok(Release {
        version,
        url,
        size: r.size,
        sha256: sha,
        installed_size: r.installed_size,
        bundle_id: r.bundle_id,
        team_id: r.team_id,
        min_macos,
        notes: r.notes,
    })
}

impl Release {
    /// The UTC day this version was built (days since 1970-01-01), from its build number: signing
    /// the feed again never moves it. `None`: the build number is no date.
    pub fn day(&self) -> Option<u16> {
        build_day(self.version.build)
    }
}

impl Feed {
    /// The newest version that is an update for `current` on macOS `macos`.
    pub fn offer(&self, current: &AppVersion, macos: (u32, u32)) -> Option<&Release> {
        self.offers(current, macos).next()
    }

    /// Every version that is an update for `current` on macOS `macos`, newest first.
    pub fn offers(
        &self,
        current: &AppVersion,
        macos: (u32, u32),
    ) -> impl Iterator<Item = &Release> {
        std::iter::once(&self.release)
            .chain(&self.earlier)
            .filter(move |r| r.version.newer_than(current) && macos >= r.min_macos)
    }

    /// Whether `r` brings the app at `current` a needed security fix it doesn't have.
    pub fn security_fix(&self, r: &Release, current: &AppVersion) -> bool {
        current.build < self.security_build && r.version.build >= self.security_build
    }
}

/// A URL the updater may fetch: `https://host[:port]/path` with a plain host name, or, when
/// `allow_loopback_http` (local tests), `http://` to a loopback address or a `file:///` absolute
/// path. No user info, no query tricks: only characters a static file host needs.
pub fn check_url(url: &str, allow_loopback_http: bool) -> Result<(), String> {
    if url.len() > 2048 {
        return Err("URL too long".into());
    }
    if let Some(path) = url.strip_prefix("file://") {
        if !allow_loopback_http {
            return Err(format!("not an https URL: {url}"));
        }
        // file:///abs/path only: no host part, no empty, `.` or `..` components
        let comps = path
            .strip_prefix('/')
            .ok_or_else(|| format!("bad file URL {url}"))?;
        if comps
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        {
            return Err(format!("bad file URL {url}"));
        }
        if !path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-~+".contains(c))
        {
            return Err(format!("unexpected characters in {url}"));
        }
        return Ok(());
    }
    let (rest, https) = if let Some(r) = url.strip_prefix("https://") {
        (r, true)
    } else if let Some(r) = url.strip_prefix("http://") {
        (r, false)
    } else {
        return Err(format!("not an https URL: {url}"));
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("bad host in {url}"));
    }
    let host = if let Some(h) = authority.strip_prefix('[') {
        let (h, port) = h.split_once(']').ok_or("bad IPv6 host")?;
        check_port(port)?;
        format!("[{h}]")
    } else {
        let (h, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, format!(":{p}")),
            None => (authority, String::new()),
        };
        check_port(&port)?;
        if h.is_empty()
            || !h
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            return Err(format!("bad host in {url}"));
        }
        h.to_ascii_lowercase()
    };
    if !https {
        let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
        if !(allow_loopback_http && loopback) {
            return Err(format!("not an https URL: {url}"));
        }
    }
    if !path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-~%+".contains(c))
    {
        return Err(format!("unexpected characters in {url}"));
    }
    Ok(())
}

fn check_port(p: &str) -> Result<(), String> {
    match p.strip_prefix(':') {
        None if p.is_empty() => Ok(()),
        Some(n) if !n.is_empty() && n.len() <= 5 && n.chars().all(|c| c.is_ascii_digit()) => Ok(()),
        _ => Err("bad port".into()),
    }
}

/// The archive URL: absolute (checked like the feed URL), or a plain file name next to the
/// feed.
pub fn resolve(feed_url: &str, url: &str, allow_loopback_http: bool) -> Result<String, String> {
    if url.contains("://") {
        check_url(url, allow_loopback_http)?;
        return Ok(url.to_string());
    }
    if url.is_empty()
        || url.len() > 255
        || url.starts_with('.')
        || !url
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))
    {
        return Err(format!("bad archive file name {url:?}"));
    }
    check_url(feed_url, allow_loopback_http)?;
    let after_scheme = feed_url.split_once("://").map_or("", |x| x.1);
    if !after_scheme.contains('/') {
        return Err(format!("the feed URL {feed_url} has no path"));
    }
    let base = &feed_url[..feed_url.rfind('/').unwrap_or(feed_url.len())];
    let joined = format!("{base}/{url}");
    check_url(&joined, allow_loopback_http)?;
    Ok(joined)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::crypto::TestSigner;
    use serde_json::{Value, json};

    pub const NOW: u64 = 1_792_000_000;
    pub const FEED: &str = "https://downloads.example.invalid/vmmate/feed.json";

    pub fn expect() -> Expect {
        Expect {
            product: "vmmate".into(),
            channel: "release".into(),
            bundle_id: "com.oleg.vmmate".into(),
            team_id: "FK4W6G9MQH".into(),
            allow_loopback_http: false,
        }
    }

    pub fn payload() -> Value {
        json!({
            "format": 1, "product": "vmmate", "channel": "release", "sequence": 5,
            "issued_at": NOW - 3600, "expires_at": NOW + 14 * 86400,
            "release": {
                "version": "0.2.0", "build": 202611011200u64, "url": "vmmate-0.2.0.zip",
                "size": 1000, "sha256": "ab".repeat(32), "installed_size": 5000,
                "bundle_id": "com.oleg.vmmate", "team_id": "FK4W6G9MQH",
                "min_macos": "27.0", "notes": "Fixes."
            }
        })
    }

    pub fn envelope(s: &TestSigner, payload: &str) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "vmmate_feed": 1, "key_id": s.public.id(),
            "signature": crate::sys::hex(&s.sign(payload.as_bytes())), "payload": payload
        }))
        .unwrap()
    }

    fn check(s: &TestSigner, p: &Value) -> Result<Feed, FeedError> {
        verify(
            &envelope(s, &p.to_string()),
            std::slice::from_ref(&s.public),
            &expect(),
            FEED,
            5,
            NOW,
        )
    }

    #[test]
    fn a_good_feed_verifies_and_offers() {
        let s = TestSigner::generate().unwrap();
        let f = check(&s, &payload()).unwrap();
        assert_eq!(f.sequence, 5);
        assert_eq!(
            f.release.url,
            "https://downloads.example.invalid/vmmate/vmmate-0.2.0.zip"
        );
        assert_eq!(f.release.sha256, [0xab; 32]);
        let cur = AppVersion::parse("0.1.0", "202610210632").unwrap();
        assert!(f.offer(&cur, (27, 2)).is_some());
        assert!(f.offer(&cur, (26, 4)).is_none(), "macOS too old");
        let same = AppVersion::parse("0.2.0", "202611011200").unwrap();
        assert!(f.offer(&same, (27, 2)).is_none(), "already installed");
    }

    #[test]
    fn tampered_or_foreign_signatures_fail() {
        let s = TestSigner::generate().unwrap();
        let p = payload().to_string();
        let mut env: Value = serde_json::from_slice(&envelope(&s, &p)).unwrap();
        // payload edited after signing (a bigger size, a different hash, …)
        env["payload"] = json!(p.replace("\"size\":1000", "\"size\":1001"));
        let r = verify(
            env.to_string().as_bytes(),
            std::slice::from_ref(&s.public),
            &expect(),
            FEED,
            0,
            NOW,
        );
        assert_eq!(r, Err(FeedError::BadSignature));
        // signed by another key that claims the trusted key's id
        let other = TestSigner::generate().unwrap();
        let mut env2: Value = serde_json::from_slice(&envelope(&other, &p)).unwrap();
        env2["key_id"] = json!(s.public.id());
        let r = verify(
            env2.to_string().as_bytes(),
            std::slice::from_ref(&s.public),
            &expect(),
            FEED,
            0,
            NOW,
        );
        assert_eq!(r, Err(FeedError::BadSignature));
        // signed by a key the app does not know
        let r = verify(
            &envelope(&other, &p),
            std::slice::from_ref(&s.public),
            &expect(),
            FEED,
            0,
            NOW,
        );
        assert!(matches!(r, Err(FeedError::UnknownKey(_))));
        // no keys compiled in: nothing verifies
        let r = verify(&envelope(&s, &p), &[], &expect(), FEED, 0, NOW);
        assert!(matches!(r, Err(FeedError::UnknownKey(_))));
        // garbage
        for junk in [
            &b""[..],
            b"{}",
            b"[1]",
            b"\xff\xfe",
            b"{\"vmmate_feed\":2,\"key_id\":\"\",\"signature\":\"\",\"payload\":\"\"}",
        ] {
            assert!(matches!(
                verify(
                    junk,
                    std::slice::from_ref(&s.public),
                    &expect(),
                    FEED,
                    0,
                    NOW
                ),
                Err(FeedError::Malformed(_)) | Err(FeedError::UnknownKey(_))
            ));
        }
        // unknown envelope fields are refused (nothing unsigned rides along)
        let mut env3: Value = serde_json::from_slice(&envelope(&s, &p)).unwrap();
        env3["url"] = json!("https://evil.invalid/x.zip");
        assert!(matches!(
            verify(
                env3.to_string().as_bytes(),
                std::slice::from_ref(&s.public),
                &expect(),
                FEED,
                0,
                NOW
            ),
            Err(FeedError::Malformed(_))
        ));
        // oversized
        let big = vec![b' '; MAX_FEED_BYTES as usize + 1];
        assert!(matches!(
            verify(
                &big,
                std::slice::from_ref(&s.public),
                &expect(),
                FEED,
                0,
                NOW
            ),
            Err(FeedError::Malformed(_))
        ));
    }

    #[test]
    fn wrong_team_bundle_product_or_channel() {
        let s = TestSigner::generate().unwrap();
        for (ptr, val) in [
            ("/release/team_id", json!("ABCDE12345")),
            ("/release/bundle_id", json!("com.example.other")),
            ("/product", json!("other")),
            ("/channel", json!("beta")),
        ] {
            let mut p = payload();
            *p.pointer_mut(ptr).unwrap() = val;
            assert!(
                matches!(check(&s, &p), Err(FeedError::WrongTarget(_))),
                "{ptr}"
            );
        }
    }

    #[test]
    fn replay_and_freshness() {
        let s = TestSigner::generate().unwrap();
        let mut p = payload();
        p["sequence"] = json!(4);
        assert_eq!(
            check(&s, &p),
            Err(FeedError::Replayed {
                sequence: 4,
                floor: 5
            })
        );
        let mut p = payload();
        p["expires_at"] = json!(NOW - 1);
        p["issued_at"] = json!(NOW - 100);
        assert!(matches!(check(&s, &p), Err(FeedError::Stale(_))), "expired");
        let mut p = payload();
        p["issued_at"] = json!(NOW + 2 * 86400);
        p["expires_at"] = json!(NOW + 30 * 86400);
        assert!(matches!(check(&s, &p), Err(FeedError::Stale(_))), "future");
        let mut p = payload();
        p["expires_at"] = json!(NOW + 500 * 86400);
        assert!(
            matches!(check(&s, &p), Err(FeedError::Malformed(_))),
            "too long"
        );
    }

    /// A sequence (a Unix time) beyond now + skew is refused, so a leaked key cannot
    /// raise the floor to u64::MAX; up to now + skew is accepted.
    #[test]
    fn sequence_in_the_future_is_refused() {
        let s = TestSigner::generate().unwrap();
        for bad_seq in [u64::MAX, NOW + MAX_SKEW_S + 1, NOW + 365 * 86400] {
            let mut p = payload();
            p["sequence"] = json!(bad_seq);
            assert!(
                matches!(check(&s, &p), Err(FeedError::Stale(_))),
                "sequence {bad_seq}"
            );
        }
        for ok_seq in [NOW, NOW + MAX_SKEW_S] {
            let mut p = payload();
            p["sequence"] = json!(ok_seq);
            assert_eq!(check(&s, &p).unwrap().sequence, ok_seq);
        }
    }

    /// Security audit L2: at most 45 days of validity (a frozen feed holds an update back no longer).
    #[test]
    fn validity_is_at_most_45_days() {
        let s = TestSigner::generate().unwrap();
        let mut p = payload();
        p["issued_at"] = json!(NOW - 60);
        p["expires_at"] = json!(NOW - 60 + 45 * 86400);
        assert!(check(&s, &p).is_ok(), "45 days");
        p["expires_at"] = json!(NOW - 60 + 45 * 86400 + 1);
        assert!(
            matches!(check(&s, &p), Err(FeedError::Malformed(_))),
            "a second more"
        );
        p["expires_at"] = json!(NOW + 120 * 86400);
        assert!(
            matches!(check(&s, &p), Err(FeedError::Malformed(_))),
            "the old 120-day default"
        );
    }

    /// Security audit H1: `revoked_keys`, signed, honoured only from the recovery key, never of
    /// itself; a revoked key is refused before its signature is checked.
    #[test]
    fn revocations_come_only_from_the_recovery_key() {
        let primary = TestSigner::generate().unwrap();
        let backup = TestSigner::generate().unwrap();
        let keys = [primary.public.clone(), backup.public.clone()];
        let (pid, bid) = (primary.public.id(), backup.public.id());
        let trust = KeyTrust {
            revokers: vec![bid.clone()],
            revoked: vec![],
        };
        let run = |s: &TestSigner, p: &Value, t: &KeyTrust| {
            verify_with(
                &envelope(s, &p.to_string()),
                &keys,
                t,
                &expect(),
                FEED,
                5,
                NOW,
            )
        };
        let mut p = payload();
        p["revoked_keys"] = json!([pid]);
        // the recovery key retires the primary
        let f = run(&backup, &p, &trust).unwrap();
        assert_eq!(f.revoked_keys, vec![pid.clone()]);
        // the primary cannot revoke (the backup, or anything)
        let mut q = payload();
        q["revoked_keys"] = json!([bid]);
        assert!(matches!(
            run(&primary, &q, &trust),
            Err(FeedError::Malformed(_))
        ));
        // nor can the recovery key revoke itself
        q["revoked_keys"] = json!([bid]);
        assert!(matches!(
            run(&backup, &q, &trust),
            Err(FeedError::Malformed(_))
        ));
        // malformed ids, too many
        q["revoked_keys"] = json!(["ABCDEF0123456789"]);
        assert!(matches!(
            run(&backup, &q, &trust),
            Err(FeedError::Malformed(_))
        ));
        q["revoked_keys"] = json!(vec!["0123456789abcdef"; MAX_REVOKED + 1]);
        assert!(matches!(
            run(&backup, &q, &trust),
            Err(FeedError::Malformed(_))
        ));
        // once remembered, a feed from the primary is refused even without the field
        let after = KeyTrust {
            revokers: vec![bid.clone()],
            revoked: vec![pid.clone()],
        };
        assert_eq!(
            run(&primary, &payload(), &after),
            Err(FeedError::RevokedKey(pid))
        );
        assert!(run(&backup, &payload(), &after).is_ok());
        // `verify` (no revokers) refuses any revocation
        assert!(matches!(
            verify(
                &envelope(&backup, &p.to_string()),
                &keys,
                &expect(),
                FEED,
                5,
                NOW
            ),
            Err(FeedError::Malformed(_))
        ));
    }

    #[test]
    fn release_fields_are_checked() {
        let s = TestSigner::generate().unwrap();
        for (ptr, val) in [
            ("/release/sha256", json!("AB".repeat(32))),
            ("/release/sha256", json!("ab".repeat(31))),
            ("/release/size", json!(0)),
            ("/release/size", json!(MAX_ARCHIVE_BYTES + 1)),
            ("/release/installed_size", json!(10)),
            ("/release/version", json!("0.2")),
            ("/release/url", json!("../vmmate.zip")),
            (
                "/release/url",
                json!("http://downloads.example.invalid/x.zip"),
            ),
            ("/release/url", json!("https://user@host.invalid/x.zip")),
            ("/release/url", json!("file:///etc/passwd")),
            ("/release/url", json!("https://host.invalid/a b.zip")),
            ("/release/min_macos", json!("x")),
            ("/release/notes", json!("a\u{7}b")),
            ("/sequence", json!(0)),
            ("/format", json!(2)),
        ] {
            let mut p = payload();
            *p.pointer_mut(ptr).unwrap() = val.clone();
            assert!(
                matches!(check(&s, &p), Err(FeedError::Malformed(_))),
                "{ptr} = {val}"
            );
        }
        let mut p = payload();
        p["release"]["extra"] = json!(1);
        assert!(
            matches!(check(&s, &p), Err(FeedError::Malformed(_))),
            "unknown field"
        );
    }

    fn earlier(version: &str, build: u64, min_macos: &str) -> Value {
        let mut r = payload()["release"].clone();
        r["version"] = json!(version);
        r["build"] = json!(build);
        r["url"] = json!(format!("vmmate-{version}.zip"));
        r["min_macos"] = json!(min_macos);
        r["notes"] = json!("");
        r
    }

    #[test]
    fn earlier_versions_are_offered_newest_first() {
        let s = TestSigner::generate().unwrap();
        let mut p = payload();
        p["release"]["min_macos"] = json!("28.0");
        p["earlier"] = json!([
            earlier("0.1.9", 202_610_150_900, "27.0"),
            earlier("0.1.8", 202_610_010_900, "27.0"),
        ]);
        let f = check(&s, &p).unwrap();
        assert_eq!(f.security_build, 0);
        assert_eq!(f.release.day(), build_day(202_611_011_200));
        assert!(
            f.earlier[0]
                .day()
                .is_some_and(|d| Some(d) < f.release.day())
        );
        let builds = |cur: &str, macos| -> Vec<u64> {
            let cur = AppVersion::parse("0.1.0", cur).unwrap();
            f.offers(&cur, macos).map(|r| r.version.build).collect()
        };
        assert_eq!(
            builds("202609010000", (28, 0)),
            [202_611_011_200, 202_610_150_900, 202_610_010_900]
        );
        assert_eq!(
            builds("202610010900", (28, 0)),
            [202_611_011_200, 202_610_150_900],
            "never the installed or an older version"
        );
        assert_eq!(
            builds("202609010000", (27, 0)),
            [202_610_150_900, 202_610_010_900],
            "an older macOS gets the last version it can run"
        );
        let old = AppVersion::parse("0.1.0", "202609010000").unwrap();
        assert_eq!(
            f.offer(&old, (27, 0)).unwrap().url,
            "https://downloads.example.invalid/vmmate/vmmate-0.1.9.zip"
        );
        // a feed without the fields is one without earlier versions or a needed fix
        let plain = check(&s, &payload()).unwrap();
        assert!(plain.earlier.is_empty() && plain.security_build == 0);
    }

    #[test]
    fn security_build_marks_the_versions_with_the_fix() {
        let s = TestSigner::generate().unwrap();
        let mut p = payload();
        p["security_build"] = json!(202_610_150_900u64);
        p["earlier"] = json!([
            earlier("0.1.9", 202_610_150_900, "27.0"),
            earlier("0.1.8", 202_610_010_900, "27.0"),
        ]);
        let f = check(&s, &p).unwrap();
        let fixes = |cur: &str| -> Vec<bool> {
            let cur = AppVersion::parse("0.1.0", cur).unwrap();
            std::iter::once(&f.release)
                .chain(&f.earlier)
                .map(|r| f.security_fix(r, &cur))
                .collect()
        };
        assert_eq!(fixes("202610150859"), [true, true, false]);
        assert_eq!(fixes("202610150900"), [false, false, false], "has the fix");
        p["security_build"] = json!(202_611_011_200u64);
        assert!(check(&s, &p).is_ok(), "the newest version is the fix");
        for bad_build in [
            json!(202_611_011_201u64),
            json!(null),
            json!("0"),
            json!(-1),
        ] {
            p["security_build"] = bad_build.clone();
            assert!(
                matches!(check(&s, &p), Err(FeedError::Malformed(_))),
                "{bad_build}"
            );
        }
    }

    #[test]
    fn earlier_versions_are_checked_like_the_release() {
        let s = TestSigner::generate().unwrap();
        let good = earlier("0.1.9", 202_610_150_900, "27.0");
        for (field, val) in [
            ("sha256", json!("AB".repeat(32))),
            ("size", json!(0)),
            ("installed_size", json!(10)),
            ("url", json!("http://downloads.example.invalid/x.zip")),
            ("min_macos", json!("x")),
            ("extra", json!(1)),
        ] {
            let mut p = payload();
            let mut e = good.clone();
            e[field] = val;
            p["earlier"] = json!([e]);
            assert!(
                matches!(check(&s, &p), Err(FeedError::Malformed(_))),
                "{field}"
            );
        }
        for (field, val) in [
            ("team_id", "ABCDE12345"),
            ("bundle_id", "com.example.other"),
        ] {
            let mut p = payload();
            let mut e = good.clone();
            e[field] = json!(val);
            p["earlier"] = json!([e]);
            assert!(
                matches!(check(&s, &p), Err(FeedError::WrongTarget(_))),
                "{field}"
            );
        }
        let older = earlier("0.1.8", 202_610_010_900, "27.0");
        for (name, list) in [
            ("oldest first", json!([older, good])),
            ("twice", json!([good, good])),
            ("the release itself", json!([payload()["release"]])),
            (
                "newer build",
                json!([earlier("0.1.9", 202_612_010_000, "27.0")]),
            ),
            (
                "higher version",
                json!([earlier("0.3.0", 202_610_150_900, "27.0")]),
            ),
            ("too many", json!(vec![good.clone(); MAX_EARLIER + 1])),
        ] {
            let mut p = payload();
            p["earlier"] = list;
            assert!(
                matches!(check(&s, &p), Err(FeedError::Malformed(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn urls() {
        assert!(check_url("https://a.example/x/feed.json", false).is_ok());
        assert!(check_url("https://a.example:8443/feed.json", false).is_ok());
        assert!(check_url("http://127.0.0.1:8080/feed.json", true).is_ok());
        assert!(check_url("http://[::1]:8080/feed.json", true).is_ok());
        assert!(check_url("http://127.0.0.1:8080/feed.json", false).is_err());
        assert!(check_url("http://example.com/feed.json", true).is_err());
        assert!(check_url("https://a.example/x?y=1", false).is_err());
        assert!(check_url("https://a.example:99999999/x", false).is_err());
        assert!(check_url("https:///x", false).is_err());
        assert!(check_url("file:///Users/t/feed/appcast.json", true).is_ok());
        assert!(check_url("file:///Users/t/feed/appcast.json", false).is_err());
        assert!(check_url("file://host/x/appcast.json", true).is_err());
        assert!(check_url("file:///x/../etc/appcast.json", true).is_err());
        assert!(check_url("file:///x//appcast.json", true).is_err());
        assert!(check_url("file:///x/a%2e%2e/appcast.json", true).is_err());
        assert!(check_url("file:///", true).is_err());
        assert_eq!(
            resolve("file:///Users/t/feed/appcast.json", "v.zip", true).unwrap(),
            "file:///Users/t/feed/v.zip"
        );
        assert!(resolve("file:///Users/t/feed/appcast.json", "v.zip", false).is_err());
        assert_eq!(
            resolve("http://127.0.0.1:9/u/feed.json", "v.zip", true).unwrap(),
            "http://127.0.0.1:9/u/v.zip"
        );
        assert!(resolve(FEED, ".hidden.zip", false).is_err());
        assert!(
            resolve("https://host.example", "v.zip", false).is_err(),
            "no path"
        );
    }
}

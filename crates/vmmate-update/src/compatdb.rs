//! Signed "Will it run?" database updates between app updates (docs/designs/no-bottles.md 3.8,
//! milestone M6; docs/designs/will-it-run.md, "Integrity and updates").
//!
//! The compat DB (`crates/vmmate-compatdb/data/compatdb.json`) is compiled into the app. A newer
//! one may be published next to the update feed as `compatdb.json` (same host, same directory as
//! `FEED_URL`, fetched with the same curl hardening), in the feed's envelope shape:
//!
//! ```json
//! {"vmmate_compatdb": 1, "key_id": "<16 hex>", "signature": "<DER ECDSA, hex>", "payload": "<JSON text>"}
//! ```
//!
//! checked by the app feed's own verifier (`feed::open` with [`KIND`]: one verifier, no copy,
//! review Q3) against **its own key set** (`keys::COMPATDB_KEYS`, never the release keys), over
//! `crypto::DOMAIN || DB_DOMAIN || payload`. The extra domain line means an appcast signature
//! never verifies as a DB and a DB signature never as an appcast (an appcast payload starts with
//! `{`), and the envelope tags differ too. The payload is data only:
//!
//! ```json
//! {"format": 1, "product": "vmmate", "channel": "release", "sequence": 2026110500,
//!  "expires": 1795000000, "min_app_build": 202611011200, "db": {...}}
//! ```
//!
//! Nothing else is accepted (no URL, hash or environment field). Rules, each a reason to keep
//! the DB built into the app (a bad file never replaces a good answer):
//! - `format` other than 1: ignored (a later format is for a later app).
//! - `sequence`: never 0; the DB's own `version` must equal it; above the built-in DB's version;
//!   not below the highest one this Mac accepted (`<home>/compat/sequence` and its copy
//!   `sequence.copy`, the higher of the two that verify; replay refused); and
//!   not above [`max_sequence`]`(now)`. DB versions are `YYYYMMDDnn` (scripts/build-compatdb.py
//!   writes the newest result's UTC date followed by `00`, or `--version N`), so the bound is
//!   the UTC date of now + `feed::MAX_SKEW_S`, followed by `99`: a sequence from the future would
//!   otherwise raise the floor past every honest DB for good.
//!   Re-signing a DB (a new expiry, say) needs a new sequence (`nn` + 1).
//! - `expires` (Unix seconds): at or after it the DB is not used, downloaded or stored; more
//!   than [`crate::feed::MAX_VALIDITY_S`] ahead is refused.
//! - `min_app_build` (`CFBundleVersion`, YYYYMMDDHHMM, [`app_build`]): an older app keeps its
//!   built-in DB and does not store the update (its floor is not raised by a DB it cannot use).
//! - At most [`MAX_DB_BYTES`] of DB, [`MAX_ENVELOPE_BYTES`] of envelope.
//!
//! The accepted envelope is kept as `<home>/compat/db.json` and verified again (signature,
//! sequence, expiry, app build) each time it is loaded. An empty `keys::COMPATDB_KEYS` (until the
//! key ceremony) means DB updates are off: [`load`] returns `None` and [`refresh`]
//! makes no request.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::crypto::PublicKey;
use crate::feed::{self, FeedError, Kind, Tag};
use crate::{Config, fetch, fsio, private_dir};

/// The second domain line under `crypto::DOMAIN` for DB signatures.
pub const DB_DOMAIN: &[u8] = b"vmmate-compatdb-v1\n";
/// Largest envelope accepted (the payload is JSON inside a JSON string, so escaping grows it).
pub const MAX_ENVELOPE_BYTES: u64 = 10 << 20;
/// Largest DB accepted (the same cap as `vmmate_compatdb::MAX_DB_BYTES`).
pub const MAX_DB_BYTES: usize = 8 << 20;
/// The published file's name, next to the feed.
pub const FILE_NAME: &str = "compatdb.json";
/// The payload format this app reads.
pub const FORMAT: u32 = 1;
/// The DB envelope for `feed::open`.
pub const KIND: Kind = Kind {
    tag: Tag::CompatDb,
    domain: DB_DOMAIN,
    max_bytes: MAX_ENVELOPE_BYTES,
};
const STORED: &str = "db.json";
/// The floor: the highest sequence this Mac accepted, kept as two copies (as the updater keeps
/// its own in `state.json` and `sequence`): one deleted or damaged copy no longer drops the floor
/// and reopens replay of an older signed DB.
const FLOOR: &str = "sequence";
const FLOOR_COPY: &str = "sequence.copy";
/// The lock file [`store`] holds while it writes the floor and the DB.
const LOCK: &str = ".lock";

#[derive(Deserialize)]
struct Head {
    format: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    format: u32,
    product: String,
    channel: String,
    sequence: u64,
    expires: u64,
    min_app_build: u64,
    db: serde_json::Value,
}

/// A verified DB update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub sequence: u64,
    pub expires: u64,
    pub min_app_build: u64,
    /// The DB file's bytes (for `vmmate_compatdb::Db::use_update`).
    pub db: Vec<u8>,
}

/// Why a DB update is not used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbError {
    /// The envelope: size, shape, key or signature (the feed verifier's answer).
    Envelope(FeedError),
    /// A signed payload that is not a format-1 DB update.
    Malformed(String),
    /// A payload format this app does not read (ignored).
    UnknownFormat(u32),
    /// Another product or channel.
    WrongTarget(String),
    /// Not newer than the DB built into the app (ignored).
    NotNewer { sequence: u64, built_in: u64 },
    /// Older than one this Mac accepted.
    Replayed { sequence: u64, floor: u64 },
    /// A sequence above `max_sequence(now)`.
    Future { sequence: u64, max: u64 },
    /// Past its `expires` (ignored).
    Expired { expires: u64 },
    /// For a newer app than this one (ignored).
    AppTooOld { min_app_build: u64, app_build: u64 },
}

impl DbError {
    /// A file that is fine but not for now: nothing to report, the built-in (or stored) DB stays.
    pub fn ignored(&self) -> bool {
        matches!(
            self,
            DbError::UnknownFormat(_)
                | DbError::NotNewer { .. }
                | DbError::Expired { .. }
                | DbError::AppTooOld { .. }
        )
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let w = "the compat database update";
        match self {
            DbError::Envelope(FeedError::Malformed(m)) => write!(f, "{w} is malformed: {m}"),
            DbError::Envelope(FeedError::UnknownKey(k)) => {
                write!(f, "{w} is signed by an unknown key {k}")
            }
            DbError::Envelope(FeedError::BadSignature) => {
                write!(f, "{w}'s signature is not valid")
            }
            DbError::Envelope(e) => write!(f, "{w}: {e}"),
            DbError::Malformed(m) => write!(f, "{w} is malformed: {m}"),
            DbError::UnknownFormat(n) => write!(f, "{w} has format {n}, this app reads {FORMAT}"),
            DbError::WrongTarget(m) => write!(f, "{w} is for {m}"),
            DbError::NotNewer { sequence, built_in } => write!(
                f,
                "{w} is not newer than the built-in database ({sequence} <= {built_in})"
            ),
            DbError::Replayed { sequence, floor } => write!(
                f,
                "{w} is older than one already accepted ({sequence} < {floor})"
            ),
            DbError::Future { sequence, max } => write!(
                f,
                "{w}'s sequence {sequence} is in the future (above {max}; check the Mac's clock)"
            ),
            DbError::Expired { expires } => write!(f, "{w} expired at {expires}"),
            DbError::AppTooOld {
                min_app_build,
                app_build,
            } => write!(
                f,
                "{w} needs app build {min_app_build} or later (this is {app_build})"
            ),
        }
    }
}

/// The bytes a DB envelope's signature covers after `crypto::DOMAIN` (which `PublicKey::verify`
/// and `TestSigner::sign` add themselves): `DB_DOMAIN || payload`.
pub fn signed_message(payload: &str) -> Vec<u8> {
    feed::signed_message(&KIND, payload)
}

/// The highest sequence accepted at Unix time `now`: the UTC date of `now + feed::MAX_SKEW_S` as
/// `YYYYMMDD`, followed by `99` (DB versions are `YYYYMMDDnn`, scripts/build-compatdb.py).
pub fn max_sequence(now: u64) -> u64 {
    let days = now.saturating_add(feed::MAX_SKEW_S) / 86_400;
    let (y, m, d) = civil_from_days(days);
    (y * 10_000 + m * 100 + d) * 100 + 99
}

/// (year, month, day) of the day `days` after 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d)
}

/// What a DB update is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Against<'a> {
    pub product: &'a str,
    pub channel: &'a str,
    /// The version of the DB built into the app (`vmmate_compatdb::Db::bundled().version`).
    pub built_in: u64,
    /// The highest sequence this Mac accepted (equal is accepted: it is the stored file).
    pub floor: u64,
    /// The running app's `CFBundleVersion` ([`app_build`]).
    pub app_build: u64,
    /// Unix seconds.
    pub now: u64,
    /// Key ids this Mac remembers as revoked (`Remembered::revoked_keys`, from the app feed):
    /// a DB signed by one is refused before its signature is looked at, as a feed is.
    pub revoked: &'a [String],
}

/// Verify a DB envelope: `feed::open` (size, shape, a key among `keys`, the signature), then the
/// signed payload against `a`.
pub fn verify(bytes: &[u8], keys: &[PublicKey], a: &Against) -> Result<Verified, DbError> {
    let env = feed::open(bytes, &KIND, keys, a.revoked).map_err(DbError::Envelope)?;
    // only signed bytes from here on; the format first, so a later format's fields are not an error
    let head: Head = serde_json::from_str(&env.payload)
        .map_err(|e| DbError::Malformed(format!("payload: {e}")))?;
    if head.format != FORMAT {
        return Err(DbError::UnknownFormat(head.format));
    }
    let p: Payload = serde_json::from_str(&env.payload)
        .map_err(|e| DbError::Malformed(format!("payload: {e}")))?;
    if p.format != head.format {
        return Err(DbError::Malformed("payload format".into()));
    }
    if p.product != a.product || p.channel != a.channel {
        return Err(DbError::WrongTarget(format!("{}/{}", p.product, p.channel)));
    }
    if p.sequence == 0 {
        return Err(DbError::Malformed("sequence 0".into()));
    }
    if p.db.get("version").and_then(serde_json::Value::as_u64) != Some(p.sequence) {
        return Err(DbError::Malformed(
            "the database's own version differs from the signed sequence".into(),
        ));
    }
    let max = max_sequence(a.now);
    if p.sequence > max {
        return Err(DbError::Future {
            sequence: p.sequence,
            max,
        });
    }
    if p.sequence <= a.built_in {
        return Err(DbError::NotNewer {
            sequence: p.sequence,
            built_in: a.built_in,
        });
    }
    if p.sequence < a.floor {
        return Err(DbError::Replayed {
            sequence: p.sequence,
            floor: a.floor,
        });
    }
    if p.expires <= a.now {
        return Err(DbError::Expired { expires: p.expires });
    }
    // the app feed's validity cap: someone withholding newer DBs cannot keep an old one in
    // use for longer than that
    if p.expires - a.now > crate::feed::MAX_VALIDITY_S {
        return Err(DbError::Malformed(format!(
            "expires {} is more than {} days ahead",
            p.expires,
            crate::feed::MAX_VALIDITY_S / 86_400
        )));
    }
    if a.app_build < p.min_app_build {
        return Err(DbError::AppTooOld {
            min_app_build: p.min_app_build,
            app_build: a.app_build,
        });
    }
    let db = serde_json::to_vec(&p.db).map_err(|e| DbError::Malformed(e.to_string()))?;
    if db.len() > MAX_DB_BYTES {
        return Err(DbError::Malformed(
            "the database is larger than 8 MiB".into(),
        ));
    }
    Ok(Verified {
        sequence: p.sequence,
        expires: p.expires,
        min_app_build: p.min_app_build,
        db,
    })
}

#[cfg(target_os = "macos")]
/// The running app's build (`CFBundleVersion` of the bundle the executable is in), or 0 outside
/// an app bundle (a development build): then only DB updates with `min_app_build` 0 apply.
pub fn app_build() -> u64 {
    crate::install::running_app()
        .and_then(|a| crate::AppVersion::of_bundle(&a).ok())
        .map_or(0, |v| v.build)
}

/// Where the DB update is published: `compatdb.json` in the feed's directory.
pub fn url(feed_url: &str) -> Option<String> {
    let (dir, _) = feed_url.rsplit_once('/')?;
    (dir.contains("://") && !dir.ends_with('/')).then(|| format!("{dir}/{FILE_NAME}"))
}

/// `<home>/compat`, beside the updater's `<home>/update` (`cfg.state_dir`).
pub fn dir(cfg: &Config) -> PathBuf {
    cfg.state_dir
        .parent()
        .unwrap_or(&cfg.state_dir)
        .join("compat")
}

/// Longest floor file read (a decimal u64 and a newline fit in 21 bytes).
const FLOOR_MAX: u64 = 64;
/// The highest floor a copy may hold (2100-01-01, `YYYYMMDDnn`): a damaged copy that still
/// parses (a flipped digit, `u64::MAX`) would otherwise pin the floor on both copies through
/// [`repair_floor`] and refuse every later DB update. A fixed date, not the clock, so
/// a Mac whose clock went back keeps its floor.
const FLOOR_CEILING: u64 = 2_100_010_100;

/// One floor copy, when it verifies: a regular file (not a link), bounded, holding one non-zero
/// decimal sequence no higher than [`FLOOR_CEILING`] and a newline. Missing or damaged: `None`.
fn floor_copy(dir: &Path, name: &str) -> Option<u64> {
    let b = read_bounded(&dir.join(name), FLOOR_MAX)?;
    let digits = b.strip_suffix(b"\n")?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let s: u64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    (s != 0 && s <= FLOOR_CEILING).then_some(s)
}

/// Both floor copies.
fn floor_copies(dir: &Path) -> [Option<u64>; 2] {
    [floor_copy(dir, FLOOR), floor_copy(dir, FLOOR_COPY)]
}

/// The highest DB sequence this Mac accepted: the higher of the floor copies that verify; 0 when
/// neither does (the built-in DB's version is then the floor: [`against`]).
fn floor(dir: &Path) -> u64 {
    floor_copies(dir).into_iter().flatten().max().unwrap_or(0)
}

/// Rewrite a floor copy that is missing, damaged or lower than the other from the other, under
/// the store lock. Nothing to do when neither verifies (nothing to repair from). `stored`: the
/// verified sequence of the stored DB when it equals one copy and the other is higher: that
/// higher copy is the damaged one (a flipped digit below [`FLOOR_CEILING`]), so both become
/// `stored`.
fn repair_floor(dir: &Path, stored: Option<u64>) -> Result<(), String> {
    let _lock = lock(dir, libc::LOCK_EX)?;
    let copies = floor_copies(dir);
    let Some(top) = stored
        .filter(|s| copies.contains(&Some(*s)))
        .or_else(|| copies.into_iter().flatten().max())
    else {
        return Ok(());
    };
    for (name, c) in [FLOOR, FLOOR_COPY].into_iter().zip(copies) {
        if c != Some(top) {
            fsio::write_atomic(&dir.join(name), format!("{top}\n").as_bytes())?;
        }
    }
    Ok(())
}

/// Read a state file: a regular file, bounded; O_NOFOLLOW refuses a link as the final component
/// only (the state folder itself is vmmate's own).
fn read_bounded(p: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > max {
        return None;
    }
    let mut v = Vec::new();
    f.take(max + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= max).then_some(v)
}

fn against<'a>(
    cfg: &'a Config,
    dir: &Path,
    built_in: u64,
    app_build: u64,
    now: u64,
    revoked: &'a [String],
) -> Against<'a> {
    Against {
        product: &cfg.expect.product,
        channel: &cfg.expect.channel,
        built_in,
        floor: floor(dir).max(built_in),
        app_build,
        now,
        revoked,
    }
}

/// The stored DB update, verified again now. `built_in`: the version of the DB built into the
/// app; `app_build`: [`app_build`]; `now`: Unix seconds. `None`: use the built-in DB (DB updates
/// off, none stored, or it does not verify, is not newer, expired or needs a newer app; or, for
/// now, a store holds the lock or the state is unreadable: [`try_load`] tells these apart).
pub fn load(cfg: &Config, built_in: u64, app_build: u64, now: u64) -> Option<Verified> {
    match try_load(cfg, built_in, app_build, now) {
        Loaded::Update(v) => Some(v),
        Loaded::BuiltIn | Loaded::Busy => None,
    }
}

/// What [`try_load`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    /// A stored update that verifies now.
    Update(Verified),
    /// The built-in DB, for good until the stored files change: DB updates off, none stored, or
    /// the stored one does not verify, is not newer, expired or needs a newer app.
    BuiltIn,
    /// Not decided this time: a store held the lock past [`LOAD_LOCK_WAIT`], or the lock or the
    /// revocations could not be read. Worth trying again.
    Busy,
}

/// How long a load waits for a store's exclusive lock: a load never blocks its caller (the
/// controller's DB cache holds its mutex across it) behind a hung store.
pub const LOAD_LOCK_WAIT: Duration = Duration::from_millis(250);

/// [`load`], telling a definite answer from one worth retrying.
pub fn try_load(cfg: &Config, built_in: u64, app_build: u64, now: u64) -> Loaded {
    if cfg.compatdb_keys.is_empty() {
        return Loaded::BuiltIn;
    }
    let dir = dir(cfg);
    // the revocations unreadable: no update is trusted (the built-in DB)
    let Ok(revoked) = crate::Remembered::revoked_keys_in(&cfg.state_dir) else {
        return Loaded::Busy;
    };
    // the DB and its floor read as one pair: a store between the two reads would otherwise show
    // an older DB against a newer floor
    let Ok(Some(shared)) = lock_shared_within(&dir, LOAD_LOCK_WAIT) else {
        return Loaded::Busy;
    };
    let [a, b] = floor_copies(&dir);
    let bytes = read_bounded(&dir.join(STORED), MAX_ENVELOPE_BYTES);
    let against = against(cfg, &dir, built_in, app_build, now, &revoked);
    let check = |a: &Against| {
        bytes
            .as_deref()
            .and_then(|bytes| verify(bytes, &cfg.compatdb_keys, a).ok())
    };
    let mut v = check(&against);
    // the copies differ and the stored DB is under the higher one: it may be exactly what the
    // lower copy holds, the higher copy damaged; a DB under both stays refused
    let mut stored = None;
    if let (Some(lo), Some(hi)) = (a.min(b), a.max(b))
        && v.is_none()
        && lo < hi
    {
        v = check(&Against {
            floor: lo.max(built_in),
            ..against
        })
        .filter(|x| x.sequence == lo);
        stored = v.as_ref().map(|x| x.sequence);
    }
    drop(shared);
    // one copy lost or damaged (or a store cut short between the two writes): repaired from
    // the other, so the next loss still leaves one
    if a != b {
        let _ = repair_floor(&dir, stored);
    }
    v.map_or(Loaded::BuiltIn, Loaded::Update)
}

/// What the stored DB update's files look like on disk (size, modification time, inode of
/// `db.json`, both floor copies and the updater's revocation files; never through a link): a
/// running controller loads the DB again when this changes, rather than once per process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    files: Vec<Option<(u64, i64, i64, u64)>>,
    /// `db.json` is there (a load that kept nothing is then worth retrying).
    pub stored: bool,
}

/// The [`Stamp`] of `cfg`'s stored DB update now.
pub fn stamp(cfg: &Config) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let d = dir(cfg);
    let files: Vec<_> = [
        d.join(STORED),
        d.join(FLOOR),
        d.join(FLOOR_COPY),
        cfg.state_dir.join("state.json"),
        cfg.state_dir.join(crate::REVOKED_FILE),
    ]
    .iter()
    .map(|p| {
        std::fs::symlink_metadata(p)
            .ok()
            .map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.ino()))
    })
    .collect();
    let stored = files.first().is_some_and(Option::is_some);
    Stamp { files, stored }
}

/// Fetch the published DB update and keep it when it verifies and is newer than both the
/// built-in DB and the stored one. `Ok(None)`: DB updates off (no request is made), or nothing
/// newer that this app can use. On any error the stored file stays as it was. `usable` is
/// the caller's parse of the DB (the compat-DB crate): a signed DB this app cannot read is
/// neither stored nor allowed to raise the sequence floor (it would pin out every honest DB
/// below it).
pub fn refresh(
    cfg: &Config,
    built_in: u64,
    app_build: u64,
    now: u64,
    usable: &dyn Fn(&[u8]) -> bool,
) -> Result<Option<Verified>, String> {
    if cfg.compatdb_keys.is_empty() {
        return Ok(None);
    }
    cfg.configured()?;
    let url = url(&cfg.feed_url).ok_or("no compat database address")?;
    let dir = dir(cfg);
    private_dir(&dir)?;
    let revoked = crate::Remembered::revoked_keys_in(&cfg.state_dir)?;
    let tmp = dir.join(format!(
        "compatdb-{}-{}.json.part",
        std::process::id(),
        crate::unique()
    ));
    let _ = std::fs::remove_file(&tmp);
    let req = fetch::Request {
        url: &url,
        max_bytes: MAX_ENVELOPE_BYTES,
        timeout: Duration::from_secs(60),
        allow_loopback_http: cfg.expect.allow_loopback_http,
    };
    let got = fetch::fetch(&req, &tmp, &|_| {}, &|| false)
        .and_then(|_| read_bounded(&tmp, MAX_ENVELOPE_BYTES).ok_or("unreadable download".into()));
    let _ = std::fs::remove_file(&tmp);
    let bytes = got?;
    let v = match verify(
        &bytes,
        &cfg.compatdb_keys,
        &against(cfg, &dir, built_in, app_build, now, &revoked),
    ) {
        Ok(v) => v,
        Err(e) if e.ignored() => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    // the same DB as the stored one (or an older one still at the floor): nothing to do
    if load(cfg, built_in, app_build, now).is_some_and(|h| h.sequence >= v.sequence) {
        return Ok(None);
    }
    if !usable(&v.db) {
        return Err(format!(
            "compat database {} is signed but this app cannot read it",
            v.sequence
        ));
    }
    // a newer DB stored meanwhile (another refresher): this one is not the update
    if !store(&dir, &bytes, v.sequence)? {
        return Ok(None);
    }
    Ok(Some(v))
}

/// Keep a verified envelope in `dir` (`<home>/compat`): both floor copies first (a crash between
/// the writes leaves the higher one; [`load`] repairs a copy left behind). One writer at a time,
/// in this process (a mutex) and across
/// processes (`flock` on [`LOCK`], opened without following a link): the controller and the
/// status-bar app both refresh. A sequence below the floor read under the lock (a
/// newer DB was stored meanwhile) writes nothing and returns false, so the stored DB is never
/// older than the floor and the caller does not report a DB it did not keep. [`load`]
/// reads under the same lock, shared.
pub fn store(dir: &Path, envelope: &[u8], sequence: u64) -> Result<bool, String> {
    static WRITERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = WRITERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    private_dir(dir)?;
    let _lock = lock(dir, libc::LOCK_EX)?;
    if sequence < floor(dir) {
        return Ok(false);
    }
    fsio::write_atomic(&dir.join(FLOOR), format!("{sequence}\n").as_bytes())?;
    fsio::write_atomic(&dir.join(FLOOR_COPY), format!("{sequence}\n").as_bytes())?;
    fsio::write_atomic(&dir.join(STORED), envelope)?;
    Ok(true)
}

/// `dir`'s [`LOCK`], held (`op`: `LOCK_EX` or `LOCK_SH`) until the returned file closes. Opened
/// without following a link, in a folder that must already exist.
fn open_lock(dir: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock_path = dir.join(LOCK);
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))
}

/// A shared lock taken within `wait` (`None`: an exclusive holder kept it that long).
fn lock_shared_within(dir: &Path, wait: Duration) -> Result<Option<std::fs::File>, String> {
    use std::os::unix::io::AsRawFd as _;
    let lock = open_lock(dir)?;
    let until = std::time::Instant::now() + wait;
    loop {
        // SAFETY: flock on a descriptor this function owns; released when the file closes
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            return Ok(Some(lock));
        }
        let e = std::io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EWOULDBLOCK | libc::EINTR)) {
            return Err(format!("{}: {e}", dir.join(LOCK).display()));
        }
        if std::time::Instant::now() >= until {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn lock(dir: &Path, op: libc::c_int) -> Result<std::fs::File, String> {
    use std::os::unix::io::AsRawFd as _;
    let lock = open_lock(dir)?;
    let lock_path = dir.join(LOCK);
    // SAFETY: flock on a descriptor this function owns; released when the file closes
    if unsafe { libc::flock(lock.as_raw_fd(), op) } != 0 {
        return Err(format!(
            "{}: {}",
            lock_path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(lock)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::TestSigner;
    use serde_json::{Value, json};

    /// 2026-11-03 12:00 UTC.
    const NOW: u64 = 1_793_707_200;
    const SEQ: u64 = 2026110300;
    const APP: u64 = 202611031200;

    fn payload(seq: u64) -> Value {
        json!({
            "format": 1, "product": "vmmate", "channel": "release", "sequence": seq,
            "expires": NOW + 30 * 86_400, "min_app_build": APP,
            "db": {"format": 1, "version": seq, "entries": []}
        })
    }

    fn wrap(tag: &str, key_id: &str, sig: &[u8], payload: &str) -> Vec<u8> {
        let mut m = serde_json::Map::new();
        m.insert(tag.into(), json!(1));
        m.insert("key_id".into(), json!(key_id));
        m.insert("signature".into(), json!(crate::sys::hex(sig)));
        m.insert("payload".into(), json!(payload));
        serde_json::to_vec(&Value::Object(m)).unwrap()
    }

    fn envelope_of(s: &TestSigner, p: &Value) -> Vec<u8> {
        let p = p.to_string();
        wrap(
            "vmmate_compatdb",
            &s.public.id(),
            &s.sign(&signed_message(&p)),
            &p,
        )
    }

    fn envelope(s: &TestSigner, seq: u64) -> Vec<u8> {
        envelope_of(s, &payload(seq))
    }

    fn at(built_in: u64, floor: u64) -> Against<'static> {
        Against {
            product: "vmmate",
            channel: "release",
            built_in,
            floor,
            app_build: APP,
            now: NOW,
            revoked: &[],
        }
    }

    fn cfg(home: &Path, key: Option<&TestSigner>) -> Config {
        let mut c = Config::release_with(home, None, false);
        c.compatdb_keys = key.map(|k| vec![k.public.clone()]).unwrap_or_default();
        c
    }

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let p = std::env::temp_dir().join(format!(
                "vmmate-compatdb-{tag}-{}-{}",
                std::process::id(),
                crate::unique()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_good_database_verifies() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        let v = verify(&envelope(&s, SEQ), &keys, &at(SEQ - 100, 0)).unwrap();
        assert_eq!(v.sequence, SEQ);
        assert_eq!(v.min_app_build, APP);
        let db: Value = serde_json::from_slice(&v.db).unwrap();
        assert_eq!(db["version"], json!(SEQ));
        // equal to the floor: the accepted (stored) file itself
        assert!(verify(&envelope(&s, SEQ), &keys, &at(SEQ - 100, SEQ)).is_ok());
    }

    #[test]
    fn bad_signatures_and_unknown_keys_fail() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        let p = payload(SEQ).to_string();
        // the payload edited after signing
        let sig = s.sign(&signed_message(&p));
        let edited = p.replace("\"entries\":[]", "\"entries\":[{}]");
        assert_ne!(edited, p);
        let r = verify(
            &wrap("vmmate_compatdb", &s.public.id(), &sig, &edited),
            &keys,
            &at(0, 0),
        );
        assert_eq!(r, Err(DbError::Envelope(FeedError::BadSignature)));
        // another key claiming the trusted key's id, and an unknown key
        let other = TestSigner::generate().unwrap();
        let forged = wrap(
            "vmmate_compatdb",
            &s.public.id(),
            &other.sign(&signed_message(&p)),
            &p,
        );
        assert_eq!(
            verify(&forged, &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::BadSignature))
        );
        assert!(matches!(
            verify(&envelope(&other, SEQ), &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::UnknownKey(_)))
        ));
        // no keys: nothing verifies
        assert!(matches!(
            verify(&envelope(&s, SEQ), &[], &at(0, 0)),
            Err(DbError::Envelope(FeedError::UnknownKey(_)))
        ));
        // unknown envelope fields, both tags, a later envelope version
        let mut extra: Value = serde_json::from_slice(&envelope(&s, SEQ)).unwrap();
        extra["url"] = json!("https://evil.invalid/db.json");
        assert!(matches!(
            verify(extra.to_string().as_bytes(), &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::Malformed(_)))
        ));
        let mut both: Value = serde_json::from_slice(&envelope(&s, SEQ)).unwrap();
        both["vmmate_feed"] = json!(1);
        assert!(matches!(
            verify(both.to_string().as_bytes(), &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::Malformed(_)))
        ));
        let mut v2: Value = serde_json::from_slice(&envelope(&s, SEQ)).unwrap();
        v2["vmmate_compatdb"] = json!(2);
        assert!(matches!(
            verify(v2.to_string().as_bytes(), &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::Malformed(_)))
        ));
    }

    /// Domain separation both ways: an appcast signature never verifies as a DB, a DB signature
    /// never as an appcast, whatever the envelope tag says.
    #[test]
    fn appcast_and_database_signatures_never_cross() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        let id = s.public.id();
        // a DB payload signed the appcast way (no DB domain line)
        let p = payload(SEQ).to_string();
        let feed_sig = s.sign(feed::signed_message(&feed::APPCAST, &p).as_slice());
        assert_eq!(
            verify(
                &wrap("vmmate_compatdb", &id, &feed_sig, &p),
                &keys,
                &at(0, 0)
            ),
            Err(DbError::Envelope(FeedError::BadSignature))
        );
        // ... or in an appcast envelope: the wrong tag
        assert!(matches!(
            verify(&wrap("vmmate_feed", &id, &feed_sig, &p), &keys, &at(0, 0)),
            Err(DbError::Envelope(FeedError::Malformed(_)))
        ));
        // the reverse: an appcast payload signed as a DB does not verify as an appcast
        let fp = feed::tests::payload().to_string();
        let db_sig = s.sign(&signed_message(&fp));
        let ex = feed::tests::expect();
        let r = feed::verify(
            &wrap("vmmate_feed", &id, &db_sig, &fp),
            &keys,
            &ex,
            feed::tests::FEED,
            0,
            feed::tests::NOW,
        );
        assert_eq!(r, Err(FeedError::BadSignature));
        // ... and a DB envelope is not a feed (tag), even with an appcast signature inside
        let fsig = s.sign(fp.as_bytes());
        let r = feed::verify(
            &wrap("vmmate_compatdb", &id, &fsig, &fp),
            &keys,
            &ex,
            feed::tests::FEED,
            0,
            feed::tests::NOW,
        );
        assert!(matches!(r, Err(FeedError::Malformed(_))));
        // the same appcast, properly signed, is a feed (the harness itself is sound)
        assert!(
            feed::verify(
                &wrap("vmmate_feed", &id, &fsig, &fp),
                &keys,
                &ex,
                feed::tests::FEED,
                0,
                feed::tests::NOW
            )
            .is_ok()
        );
        // the DB domain line cannot begin a JSON payload of another kind
        assert!(!matches!(DB_DOMAIN[0], b'{' | b'[' | b' ' | b'\n'));
    }

    #[test]
    fn sequence_rules() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        // replay: below the floor
        assert_eq!(
            verify(&envelope(&s, SEQ), &keys, &at(0, SEQ + 1)),
            Err(DbError::Replayed {
                sequence: SEQ,
                floor: SEQ + 1
            })
        );
        // older than or as old as the built-in DB: ignored
        for b in [SEQ, SEQ + 1] {
            let e = verify(&envelope(&s, SEQ), &keys, &at(b, 0)).unwrap_err();
            assert!(matches!(e, DbError::NotNewer { .. }) && e.ignored());
        }
        // 0, and a DB whose own version differs from the signed one
        assert!(matches!(
            verify(&envelope(&s, 0), &keys, &at(0, 0)),
            Err(DbError::Malformed(_))
        ));
        let mut p = payload(SEQ);
        p["db"]["version"] = json!(SEQ - 1);
        assert!(matches!(
            verify(&envelope_of(&s, &p), &keys, &at(0, 0)),
            Err(DbError::Malformed(_))
        ));
        // in the future: tomorrow (within the skew) is fine, the day after is not, u64::MAX never
        assert_eq!(max_sequence(NOW), 2026110499);
        assert!(verify(&envelope(&s, 2026110499), &keys, &at(0, 0)).is_ok());
        for seq in [2026110500, 2026120100, u64::MAX] {
            let mut p = payload(seq);
            p["db"]["version"] = json!(seq);
            let e = verify(&envelope_of(&s, &p), &keys, &at(0, 0)).unwrap_err();
            assert!(matches!(e, DbError::Future { .. }) && !e.ignored(), "{seq}");
        }
        // the calendar
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(max_sequence(0), 1970010299);
    }

    #[test]
    fn expiry_app_build_format_and_size() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        // expired: ignored
        let mut p = payload(SEQ);
        p["expires"] = json!(NOW);
        let e = verify(&envelope_of(&s, &p), &keys, &at(0, 0)).unwrap_err();
        assert!(matches!(e, DbError::Expired { .. }) && e.ignored());
        // for a newer app: ignored; this build and later apply
        let mut older = at(0, 0);
        older.app_build = APP - 1;
        let e = verify(&envelope(&s, SEQ), &keys, &older).unwrap_err();
        assert!(matches!(e, DbError::AppTooOld { .. }) && e.ignored());
        older.app_build = 0;
        assert!(verify(&envelope(&s, SEQ), &keys, &older).is_err());
        let mut any = payload(SEQ);
        any["min_app_build"] = json!(0);
        assert!(verify(&envelope_of(&s, &any), &keys, &older).is_ok());
        // an unknown format: ignored, whatever its other fields are
        let later = json!({"format": 2, "something": "new"});
        let e = verify(&envelope_of(&s, &later), &keys, &at(0, 0)).unwrap_err();
        assert_eq!(e, DbError::UnknownFormat(2));
        assert!(e.ignored());
        // data only: no other payload field rides along (a URL, a hash, an environment)
        for (k, v) in [
            ("url", json!("https://evil.invalid/x")),
            ("sha256", json!("ab")),
            ("env", json!({"WINEDLLOVERRIDES": "x"})),
            ("version", json!(SEQ)),
        ] {
            let mut p = payload(SEQ);
            p[k] = v;
            assert!(
                matches!(
                    verify(&envelope_of(&s, &p), &keys, &at(0, 0)),
                    Err(DbError::Malformed(_))
                ),
                "{k}"
            );
        }
        // another product or channel
        let mut p = payload(SEQ);
        p["channel"] = json!("beta");
        assert!(matches!(
            verify(&envelope_of(&s, &p), &keys, &at(0, 0)),
            Err(DbError::WrongTarget(_))
        ));
        // oversize: the envelope, and a DB over 8 MiB inside an envelope under the cap
        assert!(matches!(
            verify(
                &vec![b' '; MAX_ENVELOPE_BYTES as usize + 1],
                &keys,
                &at(0, 0)
            ),
            Err(DbError::Envelope(FeedError::Malformed(_)))
        ));
        let mut big = payload(SEQ);
        big["db"]["pad"] = json!("x".repeat(MAX_DB_BYTES));
        let env = envelope_of(&s, &big);
        assert!((env.len() as u64) < MAX_ENVELOPE_BYTES);
        assert!(matches!(
            verify(&env, &keys, &at(0, 0)),
            Err(DbError::Malformed(_))
        ));
    }

    /// load/refresh over the file:// transport (as scripts/test-update-rc.sh): good, replay,
    /// expiry at load time, a damaged store, an older app, and no keys = off.
    #[test]
    fn refresh_and_load_over_a_file_url() {
        let s = TestSigner::generate().unwrap();
        let t = Tmp::new("refresh");
        let home = t.0.join("home");
        let www = t.0.join("www");
        std::fs::create_dir_all(&www).unwrap();
        let mut c = cfg(&home, Some(&s));
        c.keys = vec![s.public.clone()];
        c.feed_url = format!("file://{}/appcast.json", www.display());
        c.expect.allow_loopback_http = true;
        let built_in = SEQ - 100;
        let publish = |seq: u64| std::fs::write(www.join(FILE_NAME), envelope(&s, seq)).unwrap();

        // nothing published yet: an error, nothing stored
        assert!(refresh(&c, built_in, APP, NOW, &|_| true).is_err());
        assert_eq!(load(&c, built_in, APP, NOW), None);
        // good
        publish(SEQ);
        assert_eq!(
            refresh(&c, built_in, APP, NOW, &|_| true)
                .unwrap()
                .map(|v| v.sequence),
            Some(SEQ)
        );
        assert_eq!(load(&c, built_in, APP, NOW).map(|v| v.sequence), Some(SEQ));
        assert_eq!(floor(&dir(&c)), SEQ);
        // the same one again: nothing to do
        assert_eq!(refresh(&c, built_in, APP, NOW, &|_| true).unwrap(), None);
        // an app whose built-in DB is as new: the built-in one
        assert_eq!(load(&c, SEQ, APP, NOW), None);
        // an app older than min_app_build: the built-in one, and a refresh stores nothing
        assert_eq!(load(&c, built_in, APP - 1, NOW), None);
        publish(SEQ + 1);
        assert_eq!(
            refresh(&c, built_in, APP - 1, NOW, &|_| true).unwrap(),
            None
        );
        assert_eq!(floor(&dir(&c)), SEQ);
        // newer
        assert_eq!(
            refresh(&c, built_in, APP, NOW, &|_| true)
                .unwrap()
                .map(|v| v.sequence),
            Some(SEQ + 1)
        );
        // replay of the older one: refused, the stored one stays
        publish(SEQ);
        assert!(
            refresh(&c, built_in, APP, NOW, &|_| true)
                .unwrap_err()
                .contains("older")
        );
        fsio::write_atomic(&dir(&c).join(STORED), &envelope(&s, SEQ)).unwrap();
        assert_eq!(
            load(&c, built_in, APP, NOW),
            None,
            "rolled back under the floor"
        );
        // damaged: the built-in one
        fsio::write_atomic(&dir(&c).join(STORED), b"{not json").unwrap();
        assert_eq!(load(&c, built_in, APP, NOW), None);
        // expired since it was stored: the built-in one
        publish(SEQ + 2);
        assert!(
            refresh(&c, built_in, APP, NOW, &|_| true)
                .unwrap()
                .is_some()
        );
        assert_eq!(load(&c, built_in, APP, NOW + 31 * 86_400), None);
        // a downloaded DB that is already expired is not stored
        let mut p = payload(SEQ + 3);
        p["expires"] = json!(NOW - 1);
        std::fs::write(www.join(FILE_NAME), envelope_of(&s, &p)).unwrap();
        assert_eq!(refresh(&c, built_in, APP, NOW, &|_| true).unwrap(), None);
        assert_eq!(floor(&dir(&c)), SEQ + 2);
        // a bad signature is an error; the stored DB stays
        let mut bad: Value = serde_json::from_slice(&envelope(&s, SEQ + 3)).unwrap();
        bad["signature"] = json!(crate::sys::hex(&s.sign(b"other")));
        std::fs::write(www.join(FILE_NAME), bad.to_string()).unwrap();
        assert!(refresh(&c, built_in, APP, NOW, &|_| true).is_err());
        assert_eq!(
            load(&c, built_in, APP, NOW).map(|v| v.sequence),
            Some(SEQ + 2)
        );
        // signed but unreadable by this app: an error, neither stored nor raising the floor
        publish(SEQ + 4);
        assert!(refresh(&c, built_in, APP, NOW, &|_| false).is_err());
        assert_eq!(floor(&dir(&c)), SEQ + 2);
        assert_eq!(
            load(&c, built_in, APP, NOW).map(|v| v.sequence),
            Some(SEQ + 2)
        );
        // valid for longer than the app feed's cap: refused
        let mut p = payload(SEQ + 5);
        p["expires"] = json!(NOW + crate::feed::MAX_VALIDITY_S + 1);
        std::fs::write(www.join(FILE_NAME), envelope_of(&s, &p)).unwrap();
        assert!(refresh(&c, built_in, APP, NOW, &|_| true).is_err());
        assert_eq!(floor(&dir(&c)), SEQ + 2);

        // no DB key built in: off. No request (an unreachable address would fail), nothing loads.
        let mut off = c.clone();
        off.compatdb_keys.clear();
        off.feed_url = "https://downloads.vmmate.invalid/vmmate/appcast.json".into();
        assert_eq!(refresh(&off, built_in, APP, NOW, &|_| true), Ok(None));
        assert_eq!(load(&off, built_in, APP, NOW), None);
        // the shipped configuration today: COMPATDB_KEYS is empty
        let shipped = Config::release_with(&home, None, false);
        assert_eq!(
            shipped.compatdb_keys.is_empty(),
            crate::keys::COMPATDB_KEYS.is_empty()
        );
        // the release keys never sign DBs: a DB signed by a release-key-only config is unknown
        let mut rel_only = c.clone();
        rel_only.compatdb_keys = vec![TestSigner::generate().unwrap().public];
        publish(SEQ + 4);
        assert!(
            refresh(&rel_only, built_in, APP, NOW, &|_| true)
                .unwrap_err()
                .contains("unknown key")
        );
        // without the local-test flag a file URL is refused
        let mut https_only = c.clone();
        https_only.expect.allow_loopback_http = false;
        assert!(refresh(&https_only, built_in, APP, NOW, &|_| true).is_err());
    }

    /// A load gives up on a store's exclusive lock after LOAD_LOCK_WAIT (Busy, worth
    /// retrying) instead of blocking its caller; a definite rejection is BuiltIn.
    #[test]
    fn a_load_never_waits_long_for_a_store() {
        let s = TestSigner::generate().unwrap();
        let t = Tmp::new("busy");
        let c = cfg(&t.0.join("home"), Some(&s));
        let d = dir(&c);
        assert!(store(&d, &envelope(&s, SEQ + 2), SEQ + 2).unwrap());
        let built_in = SEQ - 100;
        let held = lock(&d, libc::LOCK_EX).unwrap();
        let t0 = std::time::Instant::now();
        assert_eq!(try_load(&c, built_in, APP, NOW), Loaded::Busy);
        assert!(t0.elapsed() < LOAD_LOCK_WAIT * 8, "{:?}", t0.elapsed());
        drop(held);
        assert!(matches!(
            try_load(&c, built_in, APP, NOW),
            Loaded::Update(_)
        ));
        fsio::write_atomic(&d.join(STORED), b"not an envelope").unwrap();
        assert_eq!(try_load(&c, built_in, APP, NOW), Loaded::BuiltIn);
    }

    #[test]
    fn the_floor_is_read_bounded_and_never_through_a_link() {
        let t = Tmp::new("floor");
        let dir = &t.0;
        assert_eq!(floor(dir), 0);
        std::fs::write(dir.join(FLOOR), b"42\n").unwrap();
        assert_eq!(floor(dir), 42);
        // a store never lowers it
        store(dir, b"{}", 7).unwrap();
        assert_eq!(floor(dir), 42);
        // too big: not read
        std::fs::write(dir.join(FLOOR), vec![b'1'; 4096]).unwrap();
        assert_eq!(floor(dir), 0);
        // a link (here to a file that says 99): not followed
        std::fs::remove_file(dir.join(FLOOR)).unwrap();
        std::fs::write(dir.join("elsewhere"), b"99\n").unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join(FLOOR)).unwrap();
        assert_eq!(floor(dir), 0);
    }

    /// The floor is two copies: a store writes both; the higher one that verifies counts; one
    /// deleted, damaged, linked or left behind by a cut-short store is repaired from the other at
    /// the next load; both gone leaves the built-in DB's version as the floor (never 0).
    #[test]
    fn the_floor_has_two_copies_and_one_repairs_the_other() {
        let s = TestSigner::generate().unwrap();
        let t = Tmp::new("floor2");
        let c = cfg(&t.0.join("home"), Some(&s));
        let d = dir(&c);
        let built_in = SEQ - 100;
        let read = |n: &str| std::fs::read_to_string(d.join(n)).ok();
        assert!(store(&d, &envelope(&s, SEQ + 2), SEQ + 2).unwrap());
        let want = format!("{}\n", SEQ + 2);
        assert_eq!(read(FLOOR).as_deref(), Some(want.as_str()));
        assert_eq!(read(FLOOR_COPY).as_deref(), Some(want.as_str()));

        // an older signed DB put back in place of the stored one, with one copy gone or damaged
        // each way: still a replay, and the next load repairs the copy
        let damage: [&dyn Fn(&Path); 7] = [
            &|p| std::fs::remove_file(p).unwrap(),
            &|p| std::fs::write(p, b"not a number\n").unwrap(),
            &|p| std::fs::write(p, format!("{SEQ}")).unwrap(),
            &|p| std::fs::write(p, vec![b'7'; 4096]).unwrap(),
            // A flipped digit or u64::MAX that still parses never pins the floor
            &|p| std::fs::write(p, format!("{}\n", SEQ + 7_000_000_000)).unwrap(),
            &|p| std::fs::write(p, format!("{}\n", u64::MAX)).unwrap(),
            &|p| {
                std::fs::remove_file(p).unwrap();
                std::fs::write(d.join("elsewhere"), format!("{}\n", SEQ + 9)).unwrap();
                std::os::unix::fs::symlink(d.join("elsewhere"), p).unwrap();
            },
        ];
        for (i, hurt) in damage.iter().enumerate() {
            for name in [FLOOR, FLOOR_COPY] {
                fsio::write_atomic(&d.join(STORED), &envelope(&s, SEQ)).unwrap();
                hurt(&d.join(name));
                assert_eq!(floor(&d), SEQ + 2, "damage {i} to {name}");
                assert_eq!(load(&c, built_in, APP, NOW), None, "damage {i} to {name}");
                assert_eq!(read(FLOOR).as_deref(), Some(want.as_str()), "{i} {name}");
                assert_eq!(
                    read(FLOOR_COPY).as_deref(),
                    Some(want.as_str()),
                    "{i} {name}"
                );
                assert!(!d.join(name).is_symlink());
                let _ = std::fs::remove_file(d.join("elsewhere"));
            }
        }
        // a store cut short between the two writes: the higher copy counts and is copied over
        fsio::write_atomic(&d.join(STORED), &envelope(&s, SEQ + 3)).unwrap();
        fsio::write_atomic(&d.join(FLOOR), format!("{}\n", SEQ + 3).as_bytes()).unwrap();
        assert_eq!(
            load(&c, built_in, APP, NOW).map(|v| v.sequence),
            Some(SEQ + 3)
        );
        assert_eq!(read(FLOOR_COPY), Some(format!("{}\n", SEQ + 3)));
        // A copy damaged to a value between the stored DB's sequence and the
        // ceiling (a flipped year digit) is repaired back to the stored DB's, which still loads
        for name in [FLOOR, FLOOR_COPY] {
            fsio::write_atomic(&d.join(name), b"2096110300\n").unwrap();
            assert_eq!(
                load(&c, built_in, APP, NOW).map(|v| v.sequence),
                Some(SEQ + 3),
                "{name}"
            );
            assert_eq!(read(FLOOR), Some(format!("{}\n", SEQ + 3)), "{name}");
            assert_eq!(read(FLOOR_COPY), Some(format!("{}\n", SEQ + 3)), "{name}");
        }
        // a store below either copy writes nothing
        fsio::write_atomic(&d.join(FLOOR), format!("{}\n", SEQ + 1).as_bytes()).unwrap();
        assert!(!store(&d, &envelope(&s, SEQ + 2), SEQ + 2).unwrap());
        // both gone: the floor is the built-in DB's version, not 0
        std::fs::remove_file(d.join(FLOOR)).unwrap();
        std::fs::remove_file(d.join(FLOOR_COPY)).unwrap();
        assert_eq!(floor(&d), 0);
        let revoked = Vec::new();
        assert_eq!(
            against(&c, &d, built_in, APP, NOW, &revoked).floor,
            built_in
        );
        fsio::write_atomic(&d.join(STORED), &envelope(&s, built_in)).unwrap();
        assert_eq!(load(&c, built_in, APP, NOW), None);
        assert!(!d.join(FLOOR).exists() && !d.join(FLOOR_COPY).exists());
    }

    /// The stamp changes with every store and with the revocation files, and never follows a
    /// link.
    #[test]
    fn the_stamp_follows_the_stored_files() {
        let s = TestSigner::generate().unwrap();
        let t = Tmp::new("stamp");
        let c = cfg(&t.0.join("home"), Some(&s));
        let d = dir(&c);
        let a = stamp(&c);
        assert!(!a.stored);
        assert!(store(&d, &envelope(&s, SEQ), SEQ).unwrap());
        let b = stamp(&c);
        assert!(b.stored && b != a);
        assert_eq!(stamp(&c), b);
        assert!(store(&d, &envelope(&s, SEQ + 1), SEQ + 1).unwrap());
        let c2 = stamp(&c);
        assert_ne!(c2, b);
        std::fs::create_dir_all(&c.state_dir).unwrap();
        std::fs::write(c.state_dir.join("revoked"), b"x\n").unwrap();
        assert_ne!(stamp(&c), c2);
    }

    /// A DB signed by a key this Mac remembers as revoked (from the app feed) is
    /// refused, in verify and at load, before its signature is looked at.
    #[test]
    fn a_database_signed_by_a_revoked_key_is_refused() {
        let s = TestSigner::generate().unwrap();
        let keys = [s.public.clone()];
        let revoked = vec![s.public.id()];
        let a = Against {
            revoked: &revoked,
            ..at(0, 0)
        };
        assert!(matches!(
            verify(&envelope(&s, SEQ), &keys, &a),
            Err(DbError::Envelope(FeedError::RevokedKey(_)))
        ));
        // stored, then the key revoked (in either of the updater's files): load falls back
        let t = Tmp::new("revoked");
        let c = cfg(&t.0.join("home"), Some(&s));
        store(&dir(&c), &envelope(&s, SEQ), SEQ).unwrap();
        let built_in = SEQ - 100;
        assert_eq!(load(&c, built_in, APP, NOW).map(|v| v.sequence), Some(SEQ));
        std::fs::create_dir_all(&c.state_dir).unwrap();
        std::fs::write(c.state_dir.join("revoked"), format!("{}\n", s.public.id())).unwrap();
        assert_eq!(load(&c, built_in, APP, NOW), None);
        std::fs::remove_file(c.state_dir.join("revoked")).unwrap();
        let mem = crate::Remembered {
            revoked_keys: revoked.clone(),
            ..Default::default()
        };
        std::fs::write(
            c.state_dir.join("state.json"),
            serde_json::to_vec(&mem).unwrap(),
        )
        .unwrap();
        assert_eq!(load(&c, built_in, APP, NOW), None);
        // the read never rewrites the updater's files
        assert!(!c.state_dir.join("revoked").exists());
        // A state.json that does not parse (or is too big) may have held revocations:
        // no update is trusted
        std::fs::write(c.state_dir.join("state.json"), b"{not json").unwrap();
        assert!(crate::Remembered::revoked_keys_in(&c.state_dir).is_err());
        assert_eq!(load(&c, built_in, APP, NOW), None);
        std::fs::write(c.state_dir.join("state.json"), vec![b' '; 70 << 10]).unwrap();
        assert!(crate::Remembered::revoked_keys_in(&c.state_dir).is_err());
        std::fs::remove_file(c.state_dir.join("state.json")).unwrap();
        assert_eq!(load(&c, built_in, APP, NOW).map(|v| v.sequence), Some(SEQ));
    }

    /// Load reads the DB and its floor under the store lock (shared), so a store landing
    /// between the two reads never makes a newer stored DB look replayed (`BuiltIn`). A load
    /// may say `Busy` when a store's three fsyncs outlast [`LOAD_LOCK_WAIT`] (seen on a cloud
    /// Linux disk, 1 run in 60): that is the retry answer, not the race.
    #[test]
    fn a_load_during_stores_always_sees_a_matching_database_and_floor() {
        let s = TestSigner::generate().unwrap();
        let t = Tmp::new("loadrace");
        let c = cfg(&t.0.join("home"), Some(&s));
        let d = dir(&c);
        let envs: Vec<Vec<u8>> = (0..40).map(|k| envelope(&s, SEQ + k)).collect();
        assert!(store(&d, &envs[0], SEQ).unwrap());
        let built_in = SEQ - 100;
        std::thread::scope(|sc| {
            sc.spawn(|| {
                for (k, e) in envs.iter().enumerate().skip(1) {
                    assert!(store(&d, e, SEQ + k as u64).unwrap());
                }
            });
            let mut updates = 0;
            for _ in 0..200 {
                match try_load(&c, built_in, APP, NOW) {
                    Loaded::Update(_) => updates += 1,
                    Loaded::Busy => {}
                    Loaded::BuiltIn => panic!("a load during stores fell back to the built-in DB"),
                }
            }
            assert!(updates > 0);
        });
        assert_eq!(
            load(&c, built_in, APP, NOW).map(|v| v.sequence),
            Some(SEQ + 39)
        );
    }

    /// The floor and the DB are written under one lock, and a store older than the
    /// floor (a newer DB stored meanwhile) writes nothing: the stored DB always matches the floor.
    #[test]
    fn stores_are_serialised_and_never_put_an_older_database_under_the_floor() {
        let t = Tmp::new("store");
        let dir = &t.0;
        assert!(store(dir, b"11", 11).unwrap());
        assert!(!store(dir, b"10", 10).unwrap());
        assert_eq!(floor(dir), 11);
        assert_eq!(std::fs::read(dir.join(STORED)).unwrap(), b"11");
        std::thread::scope(|s| {
            for i in 0..8u64 {
                s.spawn(move || {
                    for j in 0..20u64 {
                        let seq = 100 + (i * 37 + j * 11) % 160;
                        store(dir, seq.to_string().as_bytes(), seq).unwrap();
                    }
                });
            }
        });
        let stored = String::from_utf8(std::fs::read(dir.join(STORED)).unwrap()).unwrap();
        assert_eq!(stored.parse::<u64>().unwrap(), floor(dir));
        // a link as the lock file: refused
        std::fs::remove_file(dir.join(LOCK)).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), dir.join(LOCK)).unwrap();
        assert!(store(dir, b"999", 999).is_err());
        assert!(!dir.join("elsewhere").exists());
    }

    #[test]
    fn the_database_sits_next_to_the_feed() {
        assert_eq!(
            url("https://dl.example.com/vmmate/appcast.json").as_deref(),
            Some("https://dl.example.com/vmmate/compatdb.json")
        );
        assert_eq!(url("appcast.json"), None);
        assert_eq!(url("https://"), None);
        let c = cfg(Path::new("/h"), None);
        assert_eq!(dir(&c), Path::new("/h/compat"));
    }
}

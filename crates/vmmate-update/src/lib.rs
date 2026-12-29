//! vmmate's app updater (release blocker G3, TODOS D10; design: docs/designs/updater.md).
//!
//! Trust chain, each link checked before the next step runs:
//! 1. the feed's ECDSA P-256 signature against a public key compiled into the app
//!    (`keys::RELEASE_KEYS`), its product/channel/bundle/team, its sequence against the highest
//!    one seen on this Mac (replay) and its expiry (a frozen feed);
//! 2. a release strictly newer than the running app (build and version), for this macOS;
//! 3. the downloaded archive's exact size and sha256 from the signed feed;
//! 4. a strict unpack (`zip`) into a private directory next to the app;
//! 5. the unpacked app's code signature: vmmate's Developer ID team, notarized, hardened
//!    runtime, everything sealed, and the version and build the feed named (`codesign`);
//! 6. after the atomic swap, the same check again on the installed app plus a run of the new
//!    controller; any failure swaps the old app back (`install`).
//!
//! No crypto, archive or HTTP crates: Security.framework, CommonCrypto, libcompression, libz
//! and /usr/bin/curl, all part of macOS.

//!
//! Platforms: the feed and compat DB parsing, the compat DB store, its floor and lock, and the
//! version code build on every Unix, so their tests run on Linux too. Signature checks
//! (Security), the zip extractor (libcompression), code signing and the installer are macOS
//! only; elsewhere [`crypto::PublicKey::verify`] accepts nothing outside this crate's tests.

#![cfg(unix)]

#[cfg(target_os = "macos")]
pub mod codesign;
pub mod compatdb;
pub mod crypto;
pub mod feed;
pub mod fetch;
pub mod fsio;
#[cfg(target_os = "macos")]
pub mod install;
pub mod keys;
pub mod policy;
pub mod sys;
pub mod version;
#[cfg(target_os = "macos")]
pub mod zip;

#[cfg(target_os = "macos")]
use std::fs::File;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub use crypto::PublicKey;
pub use feed::{Expect, Feed, Release};
#[cfg(target_os = "macos")]
pub use install::{Journal, Launch, Staged, Startup, State, Timing};
pub use policy::Policy;
pub use version::AppVersion;

/// Everything the updater needs to know, fixed at build time for the shipped app.
#[derive(Debug, Clone)]
pub struct Config {
    pub feed_url: String,
    pub keys: Vec<PublicKey>,
    /// Compat DB signing keys (`keys::COMPATDB_KEYS`); empty: DB updates off (compatdb.rs).
    pub compatdb_keys: Vec<PublicKey>,
    pub expect: Expect,
    pub policy: Policy,
    /// `<data home>/update`: state, journal, downloads.
    pub state_dir: PathBuf,
}

impl Config {
    /// The shipped app's configuration: the compiled-in feed URL and keys, the release policy.
    /// Debug builds, test copies (`keys::feed_keys`) and builds with the `test-feed` feature also
    /// take a local test feed from `VMMATE_UPDATE_FEED` (still signature-checked; loopback HTTP
    /// allowed for it); a release build doesn't read the variable (fix-ctl U2: test plumbing never ships).
    pub fn release(home: &Path) -> Config {
        let over = if TEST_FEED_ALLOWED {
            std::env::var("VMMATE_UPDATE_FEED")
                .ok()
                .filter(|u| !u.is_empty())
        } else {
            None
        };
        Config::release_with(home, over, TEST_FEED_ALLOWED)
    }

    /// `release` with the override and whether this build honours it given explicitly.
    pub fn release_with(home: &Path, over: Option<String>, allow_override: bool) -> Config {
        let over = over.filter(|_| allow_override);
        let local_test = over.is_some();
        let feed_url = over.unwrap_or_else(|| keys::FEED_URL.to_string());
        Config {
            feed_url,
            keys: keys::feed_keys(),
            compatdb_keys: keys::compatdb_keys(),
            expect: Expect {
                product: keys::PRODUCT.into(),
                channel: keys::CHANNEL.into(),
                bundle_id: keys::BUNDLE_ID.into(),
                team_id: keys::TEAM_ID.into(),
                // loopback HTTP only for a local test feed named in the environment
                allow_loopback_http: local_test,
            },
            policy: Policy::release(keys::BUNDLE_ID, keys::TEAM_ID),
            state_dir: home.join("update"),
        }
    }

    /// Updates can work: a key is compiled in and the feed URL is a real one.
    pub fn configured(&self) -> Result<(), String> {
        if self.keys.is_empty() {
            return Err("no update signing key is built in".into());
        }
        if self.feed_url.contains(".invalid/") || self.feed_url.ends_with(".invalid") {
            return Err("no update address is set".into());
        }
        feed::check_url(&self.feed_url, self.expect.allow_loopback_http)
    }

    pub fn journal_path(&self) -> PathBuf {
        self.state_dir.join("journal.json")
    }
}

/// `VMMATE_UPDATE_FEED` is honoured (local test feeds): debug builds, test copies and the
/// `test-feed` feature.
const TEST_FEED_ALLOWED: bool =
    cfg!(any(debug_assertions, feature = "test-feed")) || keys::TEST_BUILD;

/// What this Mac remembers between checks (`<home>/update/state.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Remembered {
    /// The highest feed sequence accepted: an older feed is a replay.
    pub sequence: u64,
    /// Unix seconds of the last successful check.
    pub last_check: u64,
    /// Feed key ids a verified feed revoked (feed.rs `revoked_keys`): never trusted again. Kept in
    /// its own file too (`REVOKED_FILE`), so losing `state.json` does not bring a key back.
    pub revoked_keys: Vec<String>,
}

/// Longest `state.json` [`Remembered::revoked_keys_in`] reads (a sequence, a time and at most a
/// few revoked ids fit in well under this).
const STATE_MAX: u64 = 64 << 10;

/// The revoked key ids' own file next to `state.json`, one per line.
pub(crate) const REVOKED_FILE: &str = "revoked";

/// The replay floor's own file next to `state.json` (fix-ctl U1): losing or damaging
/// `state.json` does not reset the floor.
const FLOOR_FILE: &str = "sequence";

impl Remembered {
    /// The remembered state. A missing `state.json` is a first check (sequence 0, raised to the
    /// floor file and the compiled-in floor). A damaged one is rebuilt from the floor file, and a
    /// damaged floor file from `state.json` (fix-ctl U1, review): the replay floor survives losing
    /// either. Only when both are damaged does the floor fall back to the one compiled into the
    /// build. Each recovery rewrites the files and says so on stderr; update checks never stop
    /// for good.
    pub fn load(state_dir: &Path) -> Result<Remembered, String> {
        let state = state_dir.join("state.json");
        // None: damaged
        let parsed: Option<Remembered> = match std::fs::read(&state) {
            Ok(b) => serde_json::from_slice::<Remembered>(&b).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Remembered::default()),
            Err(e) => return Err(format!("{}: {e}", state.display())),
        };
        let floor = state_dir.join(FLOOR_FILE);
        let stored: Option<u64> = match std::fs::read(&floor) {
            Ok(b) => std::str::from_utf8(&b)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0),
            Err(e) => return Err(format!("{}: {e}", floor.display())),
        };
        // revocations only add up: the union of both files (an unreadable line is dropped, never
        // the file: a damaged file cannot un-revoke what the other one holds)
        let revoked_file = Remembered::revoked_file(state_dir)?;
        let damaged = parsed.is_none() || stored.is_none();
        let mut mem = parsed.clone().unwrap_or_default();
        let missing = revoked_file.iter().any(|r| !mem.revoked_keys.contains(r))
            || mem.revoked_keys.iter().any(|r| !revoked_file.contains(r));
        mem.add_revoked(&revoked_file);
        mem.sequence = Remembered::effective_floor(mem.sequence.max(stored.unwrap_or(0)));
        if damaged {
            let what = match (&parsed, stored) {
                (None, Some(_)) => format!("{} rebuilt from {}", state.display(), floor.display()),
                (Some(_), None) => format!("{} rebuilt from {}", floor.display(), state.display()),
                _ => format!(
                    "{} and {} rebuilt from the build's own floor",
                    state.display(),
                    floor.display()
                ),
            };
            use std::io::Write as _;
            let _ = writeln!(
                std::io::stderr(),
                "vmmate update: the update state was damaged: {what} (replay floor {})",
                mem.sequence
            );
            mem.save(state_dir)?;
        } else if missing {
            mem.save(state_dir)?;
        }
        Ok(mem)
    }

    /// The key ids in the `revoked` file (an unreadable line is dropped, never the file: a damaged
    /// file cannot un-revoke what `state.json` holds).
    fn revoked_file(state_dir: &Path) -> Result<Vec<String>, String> {
        match std::fs::read(state_dir.join(REVOKED_FILE)) {
            Ok(b) => Ok(String::from_utf8_lossy(&b)
                .lines()
                .map(str::trim)
                .filter(|l| l.len() == 16 && l.chars().all(|c| c.is_ascii_hexdigit()))
                .map(str::to_ascii_lowercase)
                .collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(format!("{}: {e}", state_dir.join(REVOKED_FILE).display())),
        }
    }

    /// The feed key ids this Mac remembers as revoked (`state.json`'s and the `revoked` file's
    /// union, as [`Remembered::load`] reads them), read only: nothing is rewritten, since the
    /// compat DB check (`compatdb::load`) runs in the controller beside the updater. Err: a file
    /// that exists but cannot be read (the caller then trusts no update).
    pub fn revoked_keys_in(state_dir: &Path) -> Result<Vec<String>, String> {
        use std::io::Read as _;
        use std::os::unix::fs::OpenOptionsExt;
        let state = state_dir.join("state.json");
        let bad = |e: String| format!("{}: {e}", state.display());
        // read bounded, never through a link; a state.json that does not parse may have held
        // revocations, so it trusts no update either
        let mut mem = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&state)
        {
            Ok(f) => {
                let mut b = Vec::new();
                f.take(STATE_MAX + 1)
                    .read_to_end(&mut b)
                    .map_err(|e| bad(e.to_string()))?;
                if b.len() as u64 > STATE_MAX {
                    return Err(bad(format!("larger than {STATE_MAX} bytes")));
                }
                serde_json::from_slice::<Remembered>(&b).map_err(|e| bad(e.to_string()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Remembered::default(),
            Err(e) => return Err(bad(e.to_string())),
        };
        mem.add_revoked(&Remembered::revoked_file(state_dir)?);
        Ok(mem.revoked_keys)
    }

    /// Remember `ids` as revoked (deduplicated, sorted).
    pub fn add_revoked(&mut self, ids: &[String]) {
        self.revoked_keys.extend(ids.iter().cloned());
        self.revoked_keys.sort();
        self.revoked_keys.dedup();
    }

    /// `stored` raised to the floor compiled into this build (`keys::SEQUENCE_FLOOR`).
    #[allow(
        clippy::unnecessary_min_or_max,
        reason = "the floor is 0 in builds made without VMMATE_UPDATE_SEQUENCE_FLOOR"
    )]
    pub fn effective_floor(stored: u64) -> u64 {
        stored.max(keys::SEQUENCE_FLOOR)
    }

    pub fn save(&self, state_dir: &Path) -> Result<(), String> {
        private_dir(state_dir)?;
        // the revocations and the floor first: a crash between the writes leaves the stricter state
        let mut rev = self.revoked_keys.join("\n");
        rev.push('\n');
        fsio::write_atomic(&state_dir.join(REVOKED_FILE), rev.as_bytes())?;
        fsio::write_atomic(
            &state_dir.join(FLOOR_FILE),
            format!("{}\n", self.sequence).as_bytes(),
        )?;
        fsio::write_atomic(
            &state_dir.join("state.json"),
            &serde_json::to_vec(self).map_err(|e| e.to_string())?,
        )
    }
}

/// A number no other call in this process gets.
fn unique() -> u64 {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn private_dir(p: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !p.is_dir() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let m = p.symlink_metadata().map_err(|e| e.to_string())?;
    if !m.file_type().is_dir() {
        return Err(format!("{} is not a directory", p.display()));
    }
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    UpToDate { feed: Box<Feed> },
    Available { feed: Box<Feed> },
}

#[cfg(target_os = "macos")]
/// Fetch and verify the feed; remember its sequence. `current` is the running app's version.
pub fn check(cfg: &Config, current: &AppVersion, now: u64) -> Result<Check, String> {
    cfg.configured()?;
    let _home_lease =
        install::acquire_shared_home_lease(&install::home_from_state_dir(&cfg.state_dir))?;
    private_dir(&cfg.state_dir)?;
    let mut mem = Remembered::load(&cfg.state_dir)?;
    let tmp = cfg.state_dir.join(format!(
        "feed-{}-{}.json.part",
        std::process::id(),
        unique()
    ));
    let _ = std::fs::remove_file(&tmp);
    let req = fetch::Request {
        url: &cfg.feed_url,
        max_bytes: feed::MAX_FEED_BYTES,
        timeout: Duration::from_secs(60),
        allow_loopback_http: cfg.expect.allow_loopback_http,
    };
    let fetched = fetch::fetch(&req, &tmp, &|_| {}, &|| false);
    let bytes = fetched.and_then(|_| std::fs::read(&tmp).map_err(|e| e.to_string()));
    let _ = std::fs::remove_file(&tmp);
    let bytes = bytes?;
    let trust = feed::KeyTrust {
        revokers: keys::revoker_ids(),
        revoked: mem.revoked_keys.clone(),
    };
    let feed = feed::verify_with(
        &bytes,
        &cfg.keys,
        &trust,
        &cfg.expect,
        &cfg.feed_url,
        mem.sequence,
        now,
    )
    .map_err(|e| e.to_string())?;
    mem.sequence = mem.sequence.max(feed.sequence);
    mem.add_revoked(&feed.revoked_keys);
    mem.last_check = now;
    mem.save(&cfg.state_dir)?;
    let macos = sys::macos_version().unwrap_or((0, 0));
    Ok(if feed.offer(current, macos).is_some() {
        Check::Available {
            feed: Box::new(feed),
        }
    } else {
        Check::UpToDate {
            feed: Box::new(feed),
        }
    })
}

#[cfg(target_os = "macos")]
/// A downloaded archive whose size and sha256 matched the signed feed, held open.
#[derive(Debug)]
pub struct Download {
    pub file: File,
    pub len: u64,
    pub path: PathBuf,
}

#[cfg(target_os = "macos")]
impl Download {
    pub fn discard(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(target_os = "macos")]
/// Download the release's archive into `<state>/download/` and check it against the feed.
pub fn download(
    cfg: &Config,
    rel: &Release,
    progress: &dyn Fn(u64, u64),
    cancelled: &dyn Fn() -> bool,
) -> Result<Download, String> {
    let _home_lease =
        install::acquire_shared_home_lease(&install::home_from_state_dir(&cfg.state_dir))?;
    let dir = cfg.state_dir.join("download");
    private_dir(&dir)?;
    // Leftovers of an earlier attempt (our own names only).
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("vmmate-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    if let Some(free) = install::free_bytes(&dir)
        && free < rel.size + (128 << 20)
    {
        return Err(format!(
            "not enough free space to download the update ({} MB needed)",
            (rel.size + (128 << 20)) / 1_000_000
        ));
    }
    let path = dir.join(format!("vmmate-{}.zip", rel.version.build));
    let total = rel.size;
    let req = fetch::Request {
        url: &rel.url,
        max_bytes: rel.size,
        // at least 15 min, about 100 kB/s at worst, at most 3 h
        timeout: Duration::from_secs((rel.size / 100_000).clamp(900, 3 * 3600)),
        allow_loopback_http: cfg.expect.allow_loopback_http,
    };
    fetch::fetch(&req, &path, &|n| progress(n, total), cancelled)?;
    // Hash through the descriptor we keep: what is unpacked is what was hashed.
    let mut file = File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (sha, len) = sys::sha256_reader(&mut file).map_err(|e| e.to_string())?;
    if len != rel.size || sha != rel.sha256 {
        let _ = std::fs::remove_file(&path);
        return Err(if len != rel.size {
            format!(
                "the download has {len} bytes, the signed feed says {}",
                rel.size
            )
        } else {
            "the download's sha256 does not match the signed feed".into()
        });
    }
    Ok(Download { file, len, path })
}

#[cfg(target_os = "macos")]
/// Unpack and verify next to `app` (nothing running is touched).
pub fn prepare(cfg: &Config, dl: &Download, rel: &Release, app: &Path) -> Result<Staged, String> {
    install::stage(
        &dl.file,
        dl.len,
        app,
        &rel.version,
        rel.installed_size,
        &cfg.policy,
    )
}

#[cfg(target_os = "macos")]
/// Swap in, check in place (signature again, the new controller runs), roll back on failure.
pub fn install(
    cfg: &Config,
    staged: Staged,
    app: &Path,
    from: &AppVersion,
    extra_check: Option<install::ExtraCheck>,
) -> Result<Journal, String> {
    install::install(
        staged,
        app,
        from,
        &cfg.journal_path(),
        &install::Checks {
            policy: &cfg.policy,
            run_controller: true,
            extra: extra_check,
        },
    )
}

#[cfg(all(test, target_os = "macos"))]
mod tests;

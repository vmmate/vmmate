//! Reading and writing the licence key and trial files in the VMMate data folder.

use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use vmmate_update::crypto::PublicKey;

use crate::format::{self, Key, KeyError, Versions};

/// Saved licence key file inside the data folder.
pub const KEY_FILE: &str = "licence-key.txt";

/// Saved trial start timestamp file inside the data folder.
pub const TRIAL_FILE: &str = "licence-trial.txt";

/// Made when the reminder of the trial's last days is shown.
pub const NOTICE_FILE: &str = "licence-notice.txt";

/// Length of the free trial in days.
pub const TRIAL_DAYS: u64 = 14;
/// The person hears about the end of the trial when this many days are left.
pub const NOTICE_DAYS: u64 = 3;

/// 1 December 2026, before the first version with a trial: a start before it came from a Mac whose
/// clock was wrong, and never counts.
pub const EARLIEST_START: u64 = 1_796_083_200;

const MAX_KEY_BYTES: u64 = 4096;
const MAX_TRIAL_BYTES: u64 = 64;
const SECS_PER_DAY: u64 = 86_400;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Result of reading [`KEY_FILE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedKey {
    /// No key file exists yet.
    None,
    /// A valid licence key was read.
    Good(Key),
    /// A key file exists but could not be read or verified.
    Unreadable,
}

/// Saved licence key and trial start time from the data folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Licence {
    /// State of the saved key file.
    pub key: SavedKey,
    /// Unix timestamp in seconds when the trial began, if recorded.
    pub trial_started: Option<u64>,
}

/// Effective licensing state at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No key is saved and no trial has started yet.
    NotStarted,
    /// The trial is active, with `days_left` whole days remaining (1 to 14).
    Trial { days_left: u64 },
    /// The trial has ended and no valid key is saved.
    Ended,
    /// A verified licence key is active.
    Licensed(Key),
    /// A saved key file exists but could not be read; programs still start.
    KeyUnreadable,
}

impl State {
    /// Whether Windows programs may start in this state.
    pub fn allows_start(&self) -> bool {
        !matches!(self, State::Ended)
    }
}

/// Error returned when saving a newly entered licence key.
#[derive(Debug)]
pub enum EnterError {
    /// The pasted text was not a valid key.
    Key(KeyError),
    /// Writing [`KEY_FILE`] failed.
    Save(io::Error),
}

fn read_key(home: &Path, trusted: &[PublicKey]) -> SavedKey {
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(KEY_FILE))
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return SavedKey::None,
        Err(_) => return SavedKey::Unreadable,
    };
    let Ok(meta) = f.metadata() else {
        return SavedKey::Unreadable;
    };
    if !meta.is_file() {
        return SavedKey::Unreadable;
    }
    let mut bytes = Vec::new();
    if f.take(MAX_KEY_BYTES + 1).read_to_end(&mut bytes).is_err() {
        return SavedKey::Unreadable;
    }
    if bytes.len() as u64 > MAX_KEY_BYTES {
        return SavedKey::Unreadable;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return SavedKey::Unreadable;
    };
    match format::read(text, trusted) {
        Ok(key) => SavedKey::Good(key),
        Err(_) => SavedKey::Unreadable,
    }
}

fn read_trial(home: &Path) -> Option<u64> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(TRIAL_FILE))
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(MAX_TRIAL_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_TRIAL_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

fn write_private(home: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    std::fs::create_dir_all(home)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = home.join(format!(".{name}.{}.{nanos}.{seq}.tmp", std::process::id()));
    let dest = home.join(name);
    let r = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

fn is_better(existing: Key, incoming: Key) -> bool {
    match (existing.versions, incoming.versions) {
        (Versions::Lifetime, Versions::Until(_)) => true,
        (Versions::Until(a), Versions::Until(b)) => a > b,
        _ => false,
    }
}

impl Licence {
    /// Load the licence key and trial start from `home`.
    pub fn load(home: &Path, trusted: &[PublicKey]) -> Licence {
        Licence {
            key: read_key(home, trusted),
            trial_started: read_trial(home),
        }
    }

    /// Compute the effective state at Unix timestamp `now_s`.
    pub fn state(&self, now_s: u64) -> State {
        match self.key {
            SavedKey::Good(key) => return State::Licensed(key),
            SavedKey::Unreadable => return State::KeyUnreadable,
            SavedKey::None => {}
        }
        let Some(start) = self.trial_started.filter(|s| *s >= EARLIEST_START) else {
            return State::NotStarted;
        };
        let end = start.saturating_add(TRIAL_DAYS * SECS_PER_DAY);
        if now_s >= end {
            return State::Ended;
        }
        if now_s <= start {
            return State::Trial {
                days_left: TRIAL_DAYS,
            };
        }
        let remaining = end - now_s;
        State::Trial {
            days_left: remaining.div_ceil(SECS_PER_DAY),
        }
    }
}

/// Record the start of the trial in [`TRIAL_FILE`]. Nothing is written while the clock is before
/// [`EARLIEST_START`]: the trial starts with a later program, when the clock is right.
pub fn begin_trial(home: &Path, now_s: u64) -> io::Result<()> {
    if now_s < EARLIEST_START {
        return Ok(());
    }
    write_private(home, TRIAL_FILE, format!("{now_s}\n").as_bytes())
}

/// Whether the caller is the one to show the reminder of the last days: true once per data folder,
/// for the menu-bar app and the launchers together. Who then can't show it calls
/// [`release_notice`].
pub fn claim_notice(home: &Path) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join(NOTICE_FILE))
        .is_ok()
}

/// The claimed reminder wasn't shown: the next one may try.
pub fn release_notice(home: &Path) {
    let _ = std::fs::remove_file(home.join(NOTICE_FILE));
}

/// Verify `text` and save it to [`KEY_FILE`] unless a better valid key is already saved.
pub fn enter(home: &Path, text: &str, trusted: &[PublicKey]) -> Result<Key, EnterError> {
    let key = format::read(text, trusted).map_err(EnterError::Key)?;
    let Some(cleaned) = format::clean(text) else {
        return Err(EnterError::Key(KeyError::Incomplete));
    };
    if let SavedKey::Good(existing) = read_key(home, trusted)
        && is_better(existing, key)
    {
        return Ok(existing);
    }
    write_private(home, KEY_FILE, format!("VMMATE-{cleaned}\n").as_bytes())
        .map_err(EnterError::Save)?;
    Ok(key)
}

/// Public keys trusted to sign licence keys.
///
/// Debug builds also accept a key from `VMMATE_LICENCE_TEST_KEY` for tests, and a test copy the one
/// it was built with.
pub fn trusted() -> Vec<PublicKey> {
    let mut keys = vmmate_update::keys::licence_keys();
    keys.extend(TEST_BUILD_KEY.and_then(PublicKey::from_hex));
    if cfg!(debug_assertions)
        && let Ok(raw) = std::env::var("VMMATE_LICENCE_TEST_KEY")
        && let Some(k) = PublicKey::from_hex(&raw)
    {
        keys.push(k);
    }
    keys
}

/// Whether licensing is on in this build.
///
/// Always in VMMate's own release and in a test copy ([`TEST_BUILD_KEY`]), whatever the environment
/// says. Never in a copy that somebody
/// builds from the source, unless a development build is run with `VMMATE_LICENCE=1`.
pub fn on() -> bool {
    on_for(
        vmmate_brand::LICENSED_BUILD || TEST_BUILD_KEY.is_some(),
        vmmate_brand::RELEASE_BUILD,
        |k| std::env::var(k).ok(),
    )
}

pub(crate) fn on_for(
    licensed: bool,
    release: bool,
    get: impl FnMut(&str) -> Option<String>,
) -> bool {
    licensed || (!release && vmmate_switches::LICENCE.on_in(get))
}

/// A licensed build without real keys would be unlicensed without a word: it doesn't compile.
const _: () = assert!(
    !vmmate_brand::LICENSED_BUILD || keys_listed(vmmate_update::keys::LICENCE_KEYS),
    "VMMATE_LICENSED_BUILD needs the real licence keys in crates/vmmate-update/src/keys.rs"
);

/// A throwaway public key compiled into a test copy of the app (`VMMATE_LICENCE_TEST_BUILD_KEY`,
/// hex), which has licensing on. Never in a release: that build stops.
const TEST_BUILD_KEY: Option<&str> = option_env!("VMMATE_LICENCE_TEST_BUILD_KEY");
const _: () = assert!(
    test_key_allowed(
        TEST_BUILD_KEY,
        vmmate_brand::LICENSED_BUILD || vmmate_brand::RELEASE_BUILD
    ),
    "VMMATE_LICENCE_TEST_BUILD_KEY is for test copies only and has to be a public key in hex"
);

pub(crate) const fn test_key_allowed(key: Option<&str>, release: bool) -> bool {
    match key {
        None => true,
        Some(k) => !release && keys_listed(&[k]),
    }
}

/// At least one key, and each as long as a P-256 public key in hex (the point, or DER).
pub(crate) const fn keys_listed(keys: &[&str]) -> bool {
    let mut i = 0;
    while i < keys.len() {
        if !matches!(keys[i].len(), 130 | 182) {
            return false;
        }
        i += 1;
    }
    !keys.is_empty()
}

/// Load the current licence state, or return `None` when licensing is off or no key is trusted.
pub fn current(on: bool, home: &Path) -> Option<Licence> {
    if !on {
        return None;
    }
    let keys = trusted();
    if keys.is_empty() {
        return None;
    }
    Some(Licence::load(home, &keys))
}

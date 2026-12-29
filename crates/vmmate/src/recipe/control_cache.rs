//! The control session's result, kept for the next run on the same input (v1-perf, G1).
//!
//! A run's control session opens the input and closes it with no edit: Rule 1 needs that
//! close to leave the file byte-identical, and the GUI check compares the settings it read
//! with the reopen's. Both are deterministic for one input, one app build, one engine and
//! one recipe, so a run whose every check passed keeps them here and the next run on the
//! same bytes skips the control fork: one app environment less at the peak, the same
//! verdicts.
//!
//! - Only a verified run (fingerprint, Rule 1, Rule 2, GUI all pass) writes an entry, and
//!   only one whose control session actually ran. A failed Rule 1 is never remembered.
//! - The key is everything the control result depends on: the recipe file's sha256 (its
//!   steps and windows), the field (the open steps wait for its label), the app exe's
//!   sha256, the base, the engine's identity, the controller build (its version and the
//!   sha256 of its executable: the step driver and the settings reader) and the input's
//!   sha256. A load compares the whole key stored in the entry, not just the file name.
//! - A run that used an entry and then failed any check removes it, so the next run forks
//!   a real control session (a stale entry can only fail closed, never stick).
//! - Entries live in `<home>/cache/recipe-control/`, a 0700 directory of ours, as 0600
//!   files (the settings read is the file's configuration). They are read with
//!   O_NOFOLLOW and a size cap, only if the opened file is ours and private, checked field
//!   by field, and the oldest go beyond `KEEP` entries or after `MAX_AGE_MS` (on every
//!   load and store).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Recipe;
use super::runner::Setting;

const SCHEMA: u32 = 1;
const KEEP: usize = 32;
const MAX_AGE_MS: u64 = 30 * 24 * 3600 * 1000;
const MAX_BYTES: u64 = 256 << 10;
const MAX_SETTINGS: usize = 4096;
const MAX_TEXT: usize = 1024;

/// What a control result depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub recipe: String,
    pub recipe_version: u32,
    pub recipe_sha256: String,
    pub field: String,
    pub exe_sha256: String,
    pub base: String,
    /// The engine's name, directory and identity (`Host::engine`), as compact JSON.
    pub engine: String,
    /// The controller's version and the sha256 of its executable.
    pub controller: String,
    pub input_sha256: String,
}

/// This controller's build: version and executable sha256 (computed once per process).
fn controller_build() -> Option<String> {
    static BUILD: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BUILD
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let sha = crate::util::sha256_file(&exe).ok()?;
            Some(format!("{} {sha}", env!("CARGO_PKG_VERSION")))
        })
        .clone()
}

impl Key {
    /// None when the engine reports no identity: an unknown engine is never trusted.
    pub fn new(
        recipe: &Recipe,
        field: &str,
        exe_sha256: &str,
        base: &str,
        engine: &Value,
        input_sha256: &str,
    ) -> Option<Key> {
        let identity = engine.get("identity")?;
        if identity.is_null() || identity.as_str().is_some_and(str::is_empty) {
            return None;
        }
        if recipe.sha256.is_empty() {
            return None;
        }
        let controller = controller_build()?;
        Some(Key {
            recipe: recipe.name.clone(),
            recipe_version: recipe.version,
            recipe_sha256: recipe.sha256.clone(),
            field: field.to_string(),
            exe_sha256: exe_sha256.to_string(),
            base: base.to_string(),
            engine: engine.to_string(),
            controller,
            input_sha256: input_sha256.to_string(),
        })
    }

    fn file_name(&self) -> String {
        let canon = serde_json::to_vec(self).unwrap_or_default();
        format!("{}.json", &crate::util::sha256_hex(&canon)[..32])
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    schema: u32,
    key: Key,
    /// The control close's sha256: always the input's (Rule 1 passed).
    control_sha256: String,
    read: Vec<Setting>,
    created_ms: u64,
}

fn dir(home: &Path) -> PathBuf {
    home.join("cache").join("recipe-control")
}

/// The control session's settings read for `key`, if a verified run kept it.
pub fn load(home: &Path, key: &Key) -> Option<Vec<Setting>> {
    let d = dir(home);
    // A directory that is not ours (another owner, writable by others, a link) is ignored.
    if !std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir()) || !crate::policy::private_dir(&d) {
        return None;
    }
    prune(&d, crate::run::now_ms());
    let bytes = read_private(&d.join(key.file_name()))?;
    let e: Entry = serde_json::from_slice(&bytes).ok()?;
    let now = crate::run::now_ms();
    let ok = e.schema == SCHEMA
        && e.key == *key
        && e.control_sha256 == key.input_sha256
        && now.saturating_sub(e.created_ms) <= MAX_AGE_MS
        && !e.read.is_empty()
        && e.read.len() <= MAX_SETTINGS
        && e.read
            .iter()
            .all(|s| !s.key.is_empty() && s.key.len() <= MAX_TEXT && s.value.len() <= MAX_TEXT);
    ok.then_some(e.read)
}

/// Drop the entry for `key` (a run that used it failed a check).
pub fn remove(home: &Path, key: &Key) {
    let _ = std::fs::remove_file(dir(home).join(key.file_name()));
}

/// An entry's bytes: not a link, a regular file of this user that no one else can read or
/// write, size-capped.
fn read_private(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    if !m.is_file() || m.uid() != uid || m.mode() & 0o077 != 0 || m.len() > MAX_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(m.len() as usize);
    f.take(MAX_BYTES).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Keep a verified run's control result (best effort: a failure only costs the next run
/// its control fork).
pub fn store(home: &Path, key: &Key, read: &[Setting]) {
    if read.is_empty() || read.len() > MAX_SETTINGS {
        return;
    }
    let d = dir(home);
    if !crate::policy::private_dir(&d) {
        return;
    }
    let e = Entry {
        schema: SCHEMA,
        key: key.clone(),
        control_sha256: key.input_sha256.clone(),
        read: read.to_vec(),
        created_ms: crate::run::now_ms(),
    };
    let Ok(bytes) = serde_json::to_vec(&e) else {
        return;
    };
    if bytes.len() as u64 > MAX_BYTES {
        return;
    }
    let path = d.join(key.file_name());
    if write_private(&path, &bytes).is_ok() {
        prune(&d, crate::run::now_ms());
    }
}

/// 0600, written to a fresh temporary name and renamed over the entry.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("tmp-{}", &crate::env::new_id()[..8]));
    let r = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Entries beyond the newest `KEEP`, and any older than `MAX_AGE_MS`, go.
fn prune(d: &Path, now_ms: u64) {
    let Ok(rd) = std::fs::read_dir(d) else {
        return;
    };
    let mut files: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let t = m
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            m.is_file().then(|| (t.as_millis() as u64, e.path()))
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (i, (t, p)) in files.into_iter().enumerate() {
        if i >= KEEP || now_ms.saturating_sub(t) > MAX_AGE_MS {
            let _ = std::fs::remove_file(p);
        }
    }
}

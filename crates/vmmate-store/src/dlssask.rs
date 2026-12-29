//! Per-game DLSS offer answers and seen keys.
//!
//! The menu-bar app writes [`FILE`] from the person's own click ([`set`]). The controller only
//! writes [`FILE`] through [`clear_on`] when the person chooses global `off` (changing `"on"` to
//! `"not_now"`, never writing `"on"`). A missing file means no answers; a damaged file reads as
//! [`Answer::Off`] for every game (never on, never asks), [`set`] refuses to overwrite it, and
//! [`clear_on`] leaves it untouched.
//!
//! [`SEEN_FILE`] records games whose NVIDIA identity was served through global `auto` or `on`
//! (`note_seen` / `seen`) so the menu-bar app can offer the per-game toggle even before an answer
//! exists. It is not an answer and never changes a decision.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::gamefile::{key, write_durable};

/// Per-game DLSS answers file inside the data folder (`home`).
pub const FILE: &str = "nvidia-games.json";

/// Games served through global `auto` or `on` (`note_seen` / `seen`), inside the data folder
/// (`home`). Not an answer; never changes a launch decision.
pub const SEEN_FILE: &str = "nvidia-seen.json";

/// Held (`flock`) around every read-change-write of [`FILE`]: the app ([`set`]) and the controller
/// ([`clear_on`]) both do one, and a lost write could bring back a yes the person took back.
const LOCK_FILE: &str = "nvidia-games.lock";

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

/// The person's recorded answer for one game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Serve the DLSS front ends and NVIDIA identity for this game, whatever the global mode.
    On,
    /// Never serve the NVIDIA identity for this game (beats the global mode).
    Off,
    /// Do not ask again for this game; a global Auto or On chosen later still covers it.
    NotNow,
}

impl Answer {
    fn as_str(self) -> &'static str {
        match self {
            Answer::On => "on",
            Answer::Off => "off",
            Answer::NotNow => "not_now",
        }
    }

    fn parse(s: &str) -> Option<Answer> {
        match s {
            "on" => Some(Answer::On),
            "off" => Some(Answer::Off),
            "not_now" => Some(Answer::NotNow),
            _ => None,
        }
    }
}

enum Loaded {
    Missing,
    Valid(BTreeMap<String, Answer>),
    Damaged(String),
}

fn load(home: &Path) -> Loaded {
    let path = home.join(FILE);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return Loaded::Damaged(e.to_string()),
    };
    let meta = match f.metadata() {
        Ok(m) => m,
        Err(e) => return Loaded::Damaged(e.to_string()),
    };
    if !meta.is_file() {
        return Loaded::Damaged("not a regular file".into());
    }
    let mut bytes = Vec::new();
    if let Err(e) = f.take(MAX_BYTES + 1).read_to_end(&mut bytes) {
        return Loaded::Damaged(e.to_string());
    }
    if bytes.len() as u64 > MAX_BYTES {
        return Loaded::Damaged(format!("over {MAX_BYTES} bytes"));
    }
    let val = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => v,
        Err(e) => return Loaded::Damaged(e.to_string()),
    };
    let Some(root) = val.as_object() else {
        return Loaded::Damaged("top-level value is not an object".into());
    };
    let Some(games) = root.get("games").and_then(Value::as_object) else {
        return Loaded::Damaged("missing games object".into());
    };
    if games.len() > MAX_ENTRIES {
        return Loaded::Damaged(format!("over {MAX_ENTRIES} entries"));
    }
    let mut out = BTreeMap::new();
    for (k, v) in games {
        let Some(a) = v.as_str().and_then(Answer::parse) else {
            return Loaded::Damaged(format!("invalid answer for {k:?}"));
        };
        out.insert(k.clone(), a);
    }
    Loaded::Valid(out)
}

/// Read the recorded answer for `(env, exe)` in `home`.
///
/// A missing file returns `None`. A damaged file (unreadable, symlink, non-regular file, oversize,
/// over 4096 entries, or invalid JSON/entry) returns `Some(Answer::Off)` for every game so it
/// never turns NVIDIA identity on and never prompts.
pub fn get(home: &Path, env: &str, exe: &str) -> Option<Answer> {
    match load(home) {
        Loaded::Missing => None,
        Loaded::Valid(map) => map.get(&key(env, exe)).copied(),
        Loaded::Damaged(_) => Some(Answer::Off),
    }
}

/// Read all recorded answers in `home`. Returns `Some(map)` for a valid or missing file, and
/// `None` when the file is damaged.
pub fn answers(home: &Path) -> Option<BTreeMap<String, Answer>> {
    match load(home) {
        Loaded::Missing => Some(BTreeMap::new()),
        Loaded::Valid(map) => Some(map),
        Loaded::Damaged(_) => None,
    }
}

fn write_map(home: &Path, map: &BTreeMap<String, Answer>) -> io::Result<()> {
    let games: Map<String, Value> = map
        .iter()
        .map(|(k, a)| (k.clone(), Value::String(a.as_str().to_string())))
        .collect();
    let bytes = serde_json::to_vec(&json!({ "games": games })).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(format!(
            "{FILE} exceeds {MAX_BYTES} bytes"
        )));
    }
    write_durable(home, FILE, &bytes)
}

const LOCK_WAIT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(5);

/// The exclusive lock on [`FILE`]'s changes, until the returned file is dropped.
fn lock_changes(home: &Path) -> io::Result<std::fs::File> {
    lock_changes_for(home, LOCK_WAIT)
}

fn lock_changes_for(home: &Path, limit: Duration) -> io::Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;
    std::fs::create_dir_all(home)?;
    let f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(LOCK_FILE))?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{LOCK_FILE} is not a regular file"),
        ));
    }
    let deadline = Instant::now() + limit;
    loop {
        // SAFETY: `f` is an open descriptor for the whole call.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if e.kind() != io::ErrorKind::WouldBlock {
            return Err(e);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the DLSS answers are being changed by another process",
            ));
        }
        std::thread::sleep(LOCK_POLL.min(deadline.saturating_duration_since(now)));
    }
}

/// Record `answer` for `(env, exe)` in `home`, writing durably with mode `0600`.
///
/// Refuses to overwrite a damaged file (including a symlink at [`FILE`]).
pub fn set(home: &Path, env: &str, exe: &str, answer: Answer) -> io::Result<()> {
    let _lock = lock_changes(home)?;
    let mut map = match load(home) {
        Loaded::Missing => BTreeMap::new(),
        Loaded::Valid(m) => m,
        Loaded::Damaged(why) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{FILE} is damaged ({why}); refusing to overwrite"),
            ));
        }
    };
    let k = key(env, exe);
    if !map.contains_key(&k) && map.len() >= MAX_ENTRIES {
        return Err(io::Error::other(format!(
            "{FILE} already has {MAX_ENTRIES} entries"
        )));
    }
    map.insert(k, answer);
    write_map(home, &map)
}

/// Change every [`Answer::On`] in [`FILE`] to [`Answer::NotNow`], leaving [`Answer::Off`] and
/// [`Answer::NotNow`] untouched, and return how many entries changed.
///
/// Called by the controller when the person chooses global `off`, before `nvidia-ident.json` is
/// written. A missing file does nothing (`Ok(0)`). A damaged file already reads as `Off` for every
/// game, so it is left untouched (`Ok(0)`). Any I/O error while writing is returned.
pub fn clear_on(home: &Path) -> io::Result<usize> {
    let _lock = lock_changes(home)?;
    let mut map = match load(home) {
        Loaded::Missing | Loaded::Damaged(_) => return Ok(0),
        Loaded::Valid(m) => m,
    };
    let mut changed = 0usize;
    for a in map.values_mut() {
        if *a == Answer::On {
            *a = Answer::NotNow;
            changed += 1;
        }
    }
    if changed == 0 {
        return Ok(0);
    }
    write_map(home, &map)?;
    Ok(changed)
}

enum LoadedSeen {
    Missing,
    Valid(BTreeSet<String>),
    Damaged(String),
}

fn load_seen(home: &Path) -> LoadedSeen {
    let path = home.join(SEEN_FILE);
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return LoadedSeen::Missing,
        Err(e) => return LoadedSeen::Damaged(e.to_string()),
    };
    let meta = match f.metadata() {
        Ok(m) => m,
        Err(e) => return LoadedSeen::Damaged(e.to_string()),
    };
    if !meta.is_file() {
        return LoadedSeen::Damaged("not a regular file".into());
    }
    let mut bytes = Vec::new();
    if let Err(e) = f.take(MAX_BYTES + 1).read_to_end(&mut bytes) {
        return LoadedSeen::Damaged(e.to_string());
    }
    if bytes.len() as u64 > MAX_BYTES {
        return LoadedSeen::Damaged(format!("over {MAX_BYTES} bytes"));
    }
    let val = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => v,
        Err(e) => return LoadedSeen::Damaged(e.to_string()),
    };
    let Some(root) = val.as_object() else {
        return LoadedSeen::Damaged("top-level value is not an object".into());
    };
    let Some(games) = root.get("games").and_then(Value::as_array) else {
        return LoadedSeen::Damaged("missing games array".into());
    };
    if games.len() > MAX_ENTRIES {
        return LoadedSeen::Damaged(format!("over {MAX_ENTRIES} entries"));
    }
    let mut out = BTreeSet::new();
    for v in games {
        let Some(s) = v.as_str() else {
            return LoadedSeen::Damaged("non-string game key".into());
        };
        out.insert(s.to_string());
    }
    LoadedSeen::Valid(out)
}

/// Read all seen game keys from [`SEEN_FILE`]. Missing or damaged returns an empty set.
pub fn seen(home: &Path) -> BTreeSet<String> {
    match load_seen(home) {
        LoadedSeen::Valid(set) => set,
        LoadedSeen::Missing | LoadedSeen::Damaged(_) => BTreeSet::new(),
    }
}

/// Record `(env, exe)` in [`SEEN_FILE`] when its NVIDIA identity was served through global `auto`
/// or `on`. Writes durably with mode `0600` only when the key is new (returns `Ok(true)` if
/// written, `Ok(false)` if already present). Refuses to overwrite a damaged file or exceed
/// 4096 keys.
pub fn note_seen(home: &Path, env: &str, exe: &str) -> io::Result<bool> {
    let mut set = match load_seen(home) {
        LoadedSeen::Missing => BTreeSet::new(),
        LoadedSeen::Valid(s) => s,
        LoadedSeen::Damaged(why) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{SEEN_FILE} is damaged ({why}); refusing to overwrite"),
            ));
        }
    };
    let k = key(env, exe);
    if set.contains(&k) {
        return Ok(false);
    }
    if set.len() >= MAX_ENTRIES {
        return Err(io::Error::other(format!(
            "{SEEN_FILE} already has {MAX_ENTRIES} entries"
        )));
    }
    set.insert(k);
    let bytes = serde_json::to_vec(&json!({ "games": set })).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(format!(
            "{SEEN_FILE} exceeds {MAX_BYTES} bytes"
        )));
    }
    write_durable(home, SEEN_FILE, &bytes)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn tmp_home(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vmmate-dlssask-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_and_mode_0600() {
        let home = tmp_home("roundtrip");
        let exe = "C:\\Games\\Control\\Control.exe";
        assert_eq!(get(&home, "e1", exe), None);
        assert_eq!(answers(&home), Some(BTreeMap::new()));

        for a in [Answer::On, Answer::Off, Answer::NotNow] {
            set(&home, "e1", exe, a).unwrap();
            assert_eq!(get(&home, "e1", exe), Some(a));
        }

        let mode = std::fs::metadata(home.join(FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let raw: Value = serde_json::from_slice(&std::fs::read(home.join(FILE)).unwrap()).unwrap();
        assert_eq!(
            raw["games"]["e1|c:\\games\\control\\control.exe"],
            "not_now"
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn key_case_and_slash_folding() {
        let home = tmp_home("fold");
        set(&home, "e1", "C:/Games/MyGame/Bin/Game.EXE", Answer::On).unwrap();
        assert_eq!(
            get(&home, "e1", "c:\\games\\mygame\\bin\\game.exe"),
            Some(Answer::On)
        );
        assert_eq!(
            get(&home, "e1", "C:\\GAMES\\MYGAME/BIN\\GAME.exe"),
            Some(Answer::On)
        );
        assert_eq!(key("e1", "C:/Games/A/B.EXE"), "e1|c:\\games\\a\\b.exe");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn two_games_apart() {
        let home = tmp_home("two");
        let g1 = "C:\\Games\\One\\one.exe";
        let g2 = "C:\\Games\\Two\\two.exe";
        set(&home, "e1", g1, Answer::On).unwrap();
        set(&home, "e1", g2, Answer::NotNow).unwrap();
        set(&home, "e2", g1, Answer::Off).unwrap();

        assert_eq!(get(&home, "e1", g1), Some(Answer::On));
        assert_eq!(get(&home, "e1", g2), Some(Answer::NotNow));
        assert_eq!(get(&home, "e2", g1), Some(Answer::Off));
        assert_eq!(get(&home, "e2", g2), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn damaged_reads_as_off_and_refuses_overwrite() {
        let home = tmp_home("damaged");
        let exe = "C:\\Games\\One\\one.exe";
        for bad in [
            b"not json".as_slice(),
            b"[]".as_slice(),
            b"{}".as_slice(),
            br#"{"games": []}"#.as_slice(),
            br#"{"games": {"e1|c:\\games\\one\\one.exe": "yes"}}"#.as_slice(),
        ] {
            std::fs::write(home.join(FILE), bad).unwrap();
            assert_eq!(get(&home, "e1", exe), Some(Answer::Off));
            assert_eq!(answers(&home), None);
            assert!(set(&home, "e1", exe, Answer::On).is_err());
            assert_eq!(std::fs::read(home.join(FILE)).unwrap(), bad);
        }

        // Oversize file is damaged too.
        let mut big = br#"{"games": {}}"#.to_vec();
        big.resize(MAX_BYTES as usize + 1, b' ');
        std::fs::write(home.join(FILE), &big).unwrap();
        assert_eq!(get(&home, "e1", exe), Some(Answer::Off));
        assert!(set(&home, "e1", exe, Answer::On).is_err());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn symlink_reads_as_off_and_refuses_overwrite() {
        let home = tmp_home("symlink");
        let exe = "C:\\Games\\One\\one.exe";
        let real = home.join("real.json");
        let content = br#"{"games":{"e1|c:\\games\\one\\one.exe":"on"}}"#;
        std::fs::write(&real, content).unwrap();
        std::os::unix::fs::symlink(&real, home.join(FILE)).unwrap();

        assert_eq!(get(&home, "e1", exe), Some(Answer::Off));
        assert_eq!(answers(&home), None);
        assert!(set(&home, "e1", exe, Answer::On).is_err());
        assert!(
            std::fs::symlink_metadata(home.join(FILE))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&real).unwrap(), content);

        // Dangling symlink is also damaged, never missing.
        std::fs::remove_file(home.join(FILE)).unwrap();
        std::os::unix::fs::symlink(home.join("no-such-file"), home.join(FILE)).unwrap();
        assert_eq!(get(&home, "e1", exe), Some(Answer::Off));
        assert!(set(&home, "e1", exe, Answer::On).is_err());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn clear_on_changes_only_on_and_handles_missing_damaged_and_io_error() {
        let home = tmp_home("clear-on");
        let g1 = "C:\\Games\\One\\one.exe";
        let g2 = "C:\\Games\\Two\\two.exe";
        let g3 = "C:\\Games\\Three\\three.exe";

        // Missing file: nothing created, returns 0.
        assert_eq!(clear_on(&home).unwrap(), 0);
        assert!(!home.join(FILE).exists());

        set(&home, "e1", g1, Answer::On).unwrap();
        set(&home, "e1", g2, Answer::Off).unwrap();
        set(&home, "e1", g3, Answer::NotNow).unwrap();
        assert_eq!(clear_on(&home).unwrap(), 1);
        assert_eq!(get(&home, "e1", g1), Some(Answer::NotNow));
        assert_eq!(get(&home, "e1", g2), Some(Answer::Off));
        assert_eq!(get(&home, "e1", g3), Some(Answer::NotNow));

        // Second clear_on changes nothing.
        assert_eq!(clear_on(&home).unwrap(), 0);

        // Damaged file is left untouched and does not fail.
        let bad = b"{not json";
        std::fs::write(home.join(FILE), bad).unwrap();
        assert_eq!(clear_on(&home).unwrap(), 0);
        assert_eq!(std::fs::read(home.join(FILE)).unwrap(), bad);

        // Symlink is damaged: left untouched and does not fail.
        let real = home.join("real.json");
        let content = br#"{"games":{"e1|c:\\games\\one\\one.exe":"on"}}"#;
        std::fs::write(&real, content).unwrap();
        std::fs::remove_file(home.join(FILE)).unwrap();
        std::os::unix::fs::symlink(&real, home.join(FILE)).unwrap();
        assert_eq!(clear_on(&home).unwrap(), 0);
        assert!(
            std::fs::symlink_metadata(home.join(FILE))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&real).unwrap(), content);
        std::fs::remove_file(home.join(FILE)).unwrap();

        // I/O error on write fails clear_on and keeps the original file.
        set(&home, "e1", g1, Answer::On).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o500)).unwrap();
        let res = clear_on(&home);
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(res.is_err());
        assert_eq!(get(&home, "e1", g1), Some(Answer::On));

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn seen_round_trip_dedup_cap_and_damaged_handling() {
        use std::os::unix::fs::MetadataExt;

        let home = tmp_home("seen");
        let g1 = "C:\\Games\\One\\One.EXE";
        let g2 = "C:\\Games\\Two\\two.exe";

        assert!(seen(&home).is_empty());
        assert!(note_seen(&home, "e1", g1).unwrap());
        let p = home.join(SEEN_FILE);
        let meta1 = std::fs::metadata(&p).unwrap();
        assert_eq!(meta1.permissions().mode() & 0o777, 0o600);

        // Same key (folded case/slashes): no write, returns false, inode unchanged.
        assert!(!note_seen(&home, "e1", "c:/games/one/one.exe").unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), meta1.ino());

        assert!(note_seen(&home, "e1", g2).unwrap());
        let s = seen(&home);
        assert_eq!(s.len(), 2);
        assert!(s.contains(&key("e1", g1)));
        assert!(s.contains(&key("e1", g2)));

        // Damaged file returns empty and note_seen refuses to overwrite.
        std::fs::write(&p, b"not json").unwrap();
        assert!(seen(&home).is_empty());
        assert!(note_seen(&home, "e1", g1).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"not json");

        // Symlink returns empty and note_seen refuses to overwrite.
        let real = home.join("real-seen.json");
        std::fs::write(&real, br#"{"games":["e1|a.exe"]}"#).unwrap();
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();
        assert!(seen(&home).is_empty());
        assert!(note_seen(&home, "e1", g1).is_err());
        std::fs::remove_file(&p).unwrap();

        // Cap at MAX_ENTRIES (4096).
        let full: Vec<String> = (0..MAX_ENTRIES).map(|i| format!("e|g{i}.exe")).collect();
        std::fs::write(&p, serde_json::to_vec(&json!({ "games": full })).unwrap()).unwrap();
        assert_eq!(seen(&home).len(), MAX_ENTRIES);
        assert!(!note_seen(&home, "e", "g0.exe").unwrap());
        assert!(note_seen(&home, "e", "overflow.exe").is_err());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn changes_by_app_and_controller_at_once_lose_nothing() {
        let home = tmp_home("lock");
        assert!(!home.join(FILE).exists());
        std::thread::scope(|s| {
            for t in 0..4 {
                let home = &home;
                s.spawn(move || {
                    for i in 0..10 {
                        set(home, &format!("e{t}"), &format!("g{i}.exe"), Answer::On).unwrap();
                    }
                });
            }
            for _ in 0..2 {
                s.spawn(|| {
                    for _ in 0..10 {
                        clear_on(&home).unwrap();
                    }
                });
            }
        });
        assert_eq!(answers(&home).unwrap().len(), 40);
        clear_on(&home).unwrap();
        assert!(answers(&home).unwrap().values().all(|a| *a != Answer::On));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn lock_changes_fails_with_would_block_when_held() {
        let home = tmp_home("lock-held");
        let held = lock_changes_for(&home, Duration::from_millis(50)).unwrap();
        let err = lock_changes_for(&home, Duration::from_millis(20)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(
            err.to_string().contains("another process"),
            "unexpected error: {err}"
        );
        drop(held);
        let _again = lock_changes_for(&home, Duration::from_millis(50)).unwrap();

        // A non-regular lock file (symlink) is refused.
        let sym_home = tmp_home("lock-sym");
        let target = sym_home.join("real.lock");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, sym_home.join(LOCK_FILE)).unwrap();
        assert!(lock_changes_for(&sym_home, Duration::from_millis(20)).is_err());

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&sym_home);
    }
}

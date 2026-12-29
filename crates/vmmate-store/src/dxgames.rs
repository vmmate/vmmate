//! Per-game "Not Now" answers for Microsoft DirectX Runtime (June 2010).
//!
//! Only the menu-bar app writes [`FILE`], from the person's own click ([`record_not_now`]). A
//! missing or damaged file reads as an empty set (fail closed: never agreed, still asks), and
//! [`record_not_now`] keeps a damaged file or symlink under another name and starts a new one.

use std::collections::BTreeSet;
use std::io::{self, Read as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Value, json};

/// Per-game component answers file inside the data folder (`home`).
pub const FILE: &str = "component-games.json";

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 4096;

enum Loaded {
    Missing,
    Valid(BTreeSet<String>),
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
    let Some(directx) = root.get("directx").and_then(Value::as_object) else {
        return Loaded::Damaged("missing directx object".into());
    };
    let Some(arr) = directx.get("not_now").and_then(Value::as_array) else {
        return Loaded::Damaged("missing directx.not_now array".into());
    };
    if arr.len() > MAX_ENTRIES {
        return Loaded::Damaged(format!("over {MAX_ENTRIES} entries"));
    }
    let mut out = BTreeSet::new();
    for v in arr {
        let Some(s) = v.as_str() else {
            return Loaded::Damaged("non-string game key".into());
        };
        out.insert(s.to_string());
    }
    Loaded::Valid(out)
}

/// Game keys for which the person chose "Not Now" on DirectX. Missing or damaged returns an empty
/// set.
pub fn not_now(home: &Path) -> BTreeSet<String> {
    match load(home) {
        Loaded::Valid(set) => set,
        Loaded::Missing | Loaded::Damaged(_) => BTreeSet::new(),
    }
}

/// Record "Not Now" on DirectX for every `(env, exe)` in `games` in `home`, writing all keys in
/// one durable write (mode `0600`) or none.
///
/// Only the menu-bar app calls this, from the person's own click. A damaged file
/// (including a symlink at [`FILE`]) is kept under another name. Refuses to exceed 4096 entries.
pub fn record_not_now<E: AsRef<str>, P: AsRef<str>>(
    home: &Path,
    games: &[(E, P)],
) -> io::Result<()> {
    if games.is_empty() {
        return Ok(());
    }
    let mut set = match load(home) {
        Loaded::Missing => BTreeSet::new(),
        Loaded::Valid(s) => s,
        Loaded::Damaged(why) => {
            crate::gamefile::set_aside(home, FILE, &why)?;
            BTreeSet::new()
        }
    };
    let mut changed = false;
    for (env, exe) in games {
        let k = crate::gamefile::key(env.as_ref(), exe.as_ref());
        if set.insert(k) {
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    if set.len() > MAX_ENTRIES {
        return Err(io::Error::other(format!(
            "{FILE} would exceed {MAX_ENTRIES} entries"
        )));
    }
    let bytes =
        serde_json::to_vec(&json!({ "directx": { "not_now": set } })).map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(format!(
            "{FILE} exceeds {MAX_BYTES} bytes"
        )));
    }
    crate::gamefile::write_durable(home, FILE, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn tmp_home(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vmmate-dxgames-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The damaged files kept in `home`, taken away.
    fn kept(home: &Path) -> Vec<Vec<u8>> {
        let mut out = vec![];
        for e in std::fs::read_dir(home).unwrap() {
            let e = e.unwrap();
            if e.file_name()
                .to_string_lossy()
                .starts_with("component-games.json.damaged-")
            {
                out.push(std::fs::read(e.path()).unwrap());
                std::fs::remove_file(e.path()).unwrap();
            }
        }
        out
    }

    #[test]
    fn round_trip_dedup_mode_0600_and_cap() {
        let home = tmp_home("roundtrip");
        let g1 = "C:\\Games\\Orbiter\\go.cmd";
        let g2 = "C:\\Games\\Other\\game.exe";
        assert!(not_now(&home).is_empty());

        record_not_now(&home, &[("e1", g1)]).unwrap();
        let p = home.join(FILE);
        let meta1 = std::fs::metadata(&p).unwrap();
        assert_eq!(meta1.permissions().mode() & 0o777, 0o600);

        let raw: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(
            raw["directx"]["not_now"],
            json!(["e1|c:\\games\\orbiter\\go.cmd"])
        );

        // Same game with different case/slashes deduplicates without rewriting.
        record_not_now(&home, &[("e1", "c:/games/orbiter/GO.CMD")]).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), meta1.ino());
        assert_eq!(not_now(&home).len(), 1);

        // Multiple games written in one call, including duplicates in the batch.
        let g3 = "C:\\Games\\Third\\third.exe";
        record_not_now(&home, &[("e1", g2), ("e1", g3), ("e1", g2)]).unwrap();
        let set = not_now(&home);
        assert_eq!(set.len(), 3);
        assert!(set.contains(&crate::gamefile::key("e1", g1)));
        assert!(set.contains(&crate::gamefile::key("e1", g2)));
        assert!(set.contains(&crate::gamefile::key("e1", g3)));

        // Cap at MAX_ENTRIES (4096): a multi-game batch that crosses the cap writes none.
        let almost_full: Vec<String> = (0..MAX_ENTRIES - 1)
            .map(|i| format!("e|g{i}.exe"))
            .collect();
        std::fs::write(
            &p,
            serde_json::to_vec(&json!({ "directx": { "not_now": almost_full } })).unwrap(),
        )
        .unwrap();
        let meta_before = std::fs::metadata(&p).unwrap();
        assert!(record_not_now(&home, &[("e", "fit.exe"), ("e", "overflow.exe")]).is_err());
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), meta_before.ino());
        let after_fail = not_now(&home);
        assert_eq!(after_fail.len(), MAX_ENTRIES - 1);
        assert!(!after_fail.contains(&crate::gamefile::key("e", "fit.exe")));
        assert!(!after_fail.contains(&crate::gamefile::key("e", "overflow.exe")));

        // One new entry plus an existing entry fits at MAX_ENTRIES.
        record_not_now(&home, &[("e", "g0.exe"), ("e", "fit.exe")]).unwrap();
        assert_eq!(not_now(&home).len(), MAX_ENTRIES);
        // Existing entry is fine; new entry past the cap fails.
        record_not_now(&home, &[("e", "g0.exe")]).unwrap();
        assert!(record_not_now(&home, &[("e", "overflow.exe")]).is_err());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn damaged_reads_empty_and_is_kept_aside_for_a_new_file() {
        let home = tmp_home("damaged");
        let p = home.join(FILE);
        for bad in [
            b"not json".as_slice(),
            b"[]".as_slice(),
            b"{}".as_slice(),
            br#"{"directx": []}"#.as_slice(),
            br#"{"directx": {}}"#.as_slice(),
            br#"{"directx": {"not_now": {}}}"#.as_slice(),
            br#"{"directx": {"not_now": [123]}}"#.as_slice(),
        ] {
            std::fs::write(&p, bad).unwrap();
            assert!(not_now(&home).is_empty());
            record_not_now(&home, &[("e1", "C:\\a.exe")]).unwrap();
            assert_eq!(not_now(&home).len(), 1);
            assert_eq!(kept(&home), [bad.to_vec()]);
        }

        let mut big = br#"{"directx": {"not_now": []}}"#.to_vec();
        big.resize(MAX_BYTES as usize + 1, b' ');
        std::fs::write(&p, &big).unwrap();
        assert!(not_now(&home).is_empty());
        record_not_now(&home, &[("e1", "C:\\a.exe")]).unwrap();
        assert_eq!(not_now(&home).len(), 1);
        assert_eq!(kept(&home), [big]);

        // The answers file can't be replaced: an error, and nothing is read as an answer.
        std::fs::write(&p, b"not json").unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(record_not_now(&home, &[("e1", "C:\\a.exe")]).is_err());
        assert!(not_now(&home).is_empty());
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn symlink_reads_empty_and_is_never_written_through() {
        let home = tmp_home("symlink");
        let p = home.join(FILE);
        let real = home.join("real.json");
        let content = br#"{"directx":{"not_now":["e1|c:\\a.exe"]}}"#;
        std::fs::write(&real, content).unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();

        assert!(not_now(&home).is_empty());
        record_not_now(&home, &[("e1", "C:\\b.exe")]).unwrap();
        assert!(std::fs::symlink_metadata(&p).unwrap().is_file());
        assert_eq!(
            not_now(&home).into_iter().collect::<Vec<_>>(),
            [crate::gamefile::key("e1", "C:\\b.exe")]
        );
        assert_eq!(std::fs::read(&real).unwrap(), content);

        // Dangling symlink is damaged too, never missing.
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(home.join("no-such-file"), &p).unwrap();
        assert!(not_now(&home).is_empty());
        record_not_now(&home, &[("e1", "C:\\b.exe")]).unwrap();
        assert_eq!(not_now(&home).len(), 1);
        assert!(!home.join("no-such-file").exists());

        let _ = std::fs::remove_dir_all(&home);
    }
}

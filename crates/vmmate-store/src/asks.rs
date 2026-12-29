//! Pending consent and DLSS questions recorded while the menu-bar app is closed.
//!
//! `vmmate apps open` records here as well as posting a distributed notification (a launcher
//! cannot know whether VMMate is running and never starts it). The menu-bar app calls [`take`]
//! when it handles either notification (so nothing is asked twice) and once at startup when it is
//! ready for questions.

use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::consent::Component;

/// Pending asks file inside the data folder (`home`).
pub const FILE: &str = "pending-asks.json";

const MAX_BYTES: u64 = 64 * 1024;
const MAX_IDS: usize = 64;
const MAX_ID_BYTES: usize = 128;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Questions recorded while VMMate was closed, drained the next time it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pending {
    pub components: Vec<Component>,
    pub dlss: Vec<String>,
    pub directx: Vec<String>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.components.is_empty() && self.dlss.is_empty() && self.directx.is_empty()
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_BYTES && !id.chars().any(char::is_control)
}

fn read_pending(home: &Path) -> Option<Pending> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join(FILE))
        .ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    f.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let val = serde_json::from_slice::<Value>(&bytes).ok()?;
    let map = val.as_object()?;
    let mut out = Pending::default();
    if let Some(v) = map.get("components") {
        let arr = v.as_array()?;
        if arr.len() > MAX_IDS {
            return None;
        }
        for item in arr {
            let s = item.as_str()?;
            if s.len() > MAX_ID_BYTES {
                return None;
            }
            if let Some(c) = Component::from_id(s)
                && !out.components.contains(&c)
            {
                out.components.push(c);
            }
        }
    }
    if let Some(v) = map.get("dlss") {
        let arr = v.as_array()?;
        if arr.len() > MAX_IDS {
            return None;
        }
        for item in arr {
            let s = item.as_str()?;
            if !valid_id(s) {
                return None;
            }
            if !out.dlss.iter().any(|existing| existing == s) {
                out.dlss.push(s.to_string());
            }
        }
    }
    if let Some(v) = map.get("directx") {
        let arr = v.as_array()?;
        if arr.len() > MAX_IDS {
            return None;
        }
        for item in arr {
            let s = item.as_str()?;
            if !valid_id(s) {
                return None;
            }
            if !out.directx.iter().any(|existing| existing == s) {
                out.directx.push(s.to_string());
            }
        }
    }
    Some(out)
}

fn write_pending(home: &Path, pending: &Pending) -> io::Result<()> {
    let components: Vec<&str> = pending.components.iter().map(|c| c.id()).collect();
    let bytes = serde_json::to_vec(&json!({
        "components": components,
        "dlss": pending.dlss,
        "directx": pending.directx,
    }))
    .map_err(io::Error::other)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other(format!(
            "{FILE} exceeds {MAX_BYTES} bytes"
        )));
    }
    std::fs::create_dir_all(home)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = home.join(format!(".{FILE}.{}.{nanos}.{seq}.tmp", std::process::id()));
    let dest = home.join(FILE);
    let r = (|| -> io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(&bytes)?;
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

/// Record a pending Microsoft component consent question in `home`, deduplicated and capped.
pub fn add_component(home: &Path, c: Component) -> io::Result<()> {
    let mut pending = read_pending(home).unwrap_or_default();
    if pending.components.contains(&c) || pending.components.len() >= MAX_IDS {
        return Ok(());
    }
    pending.components.push(c);
    write_pending(home, &pending)
}

/// Record a pending per-game DLSS question for app `id` in `home`, deduplicated and capped.
pub fn add_dlss(home: &Path, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid app id for pending DLSS ask",
        ));
    }
    let mut pending = read_pending(home).unwrap_or_default();
    if pending.dlss.iter().any(|existing| existing == id) || pending.dlss.len() >= MAX_IDS {
        return Ok(());
    }
    pending.dlss.push(id.to_string());
    write_pending(home, &pending)
}

/// Record a pending per-game DirectX consent question for app `id` in `home`, deduplicated and
/// capped.
pub fn add_directx(home: &Path, id: &str) -> io::Result<()> {
    if !valid_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid app id for pending DirectX ask",
        ));
    }
    let mut pending = read_pending(home).unwrap_or_default();
    if pending.directx.iter().any(|existing| existing == id) || pending.directx.len() >= MAX_IDS {
        return Ok(());
    }
    pending.directx.push(id.to_string());
    write_pending(home, &pending)
}

/// Read and remove [`FILE`] in `home`.
///
/// Missing or damaged files return an empty [`Pending`]; a damaged regular file or symlink at our
/// file name is still removed, while a directory or other non-file entry is left untouched.
pub fn take(home: &Path) -> Pending {
    let pending = read_pending(home).unwrap_or_default();
    let path = home.join(FILE);
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        let ft = meta.file_type();
        if ft.is_file() || ft.is_symlink() {
            let _ = std::fs::remove_file(&path);
        }
    }
    pending
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn tmp_home(tag: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("vmmate-asks-{tag}-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trip_dedup_caps_mode_0600_and_take_removes() {
        let home = tmp_home("roundtrip");
        assert!(take(&home).is_empty());

        add_component(&home, Component::VisualCpp).unwrap();
        add_component(&home, Component::VisualCpp).unwrap();
        add_dlss(&home, "e1-0").unwrap();
        add_dlss(&home, "e1-0").unwrap();
        add_dlss(&home, "e2-0").unwrap();

        let p = home.join(FILE);
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let raw: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(raw["components"], json!(["visual-cpp"]));
        assert_eq!(raw["dlss"], json!(["e1-0", "e2-0"]));

        let taken = take(&home);
        assert_eq!(taken.components, vec![Component::VisualCpp]);
        assert_eq!(taken.dlss, vec!["e1-0", "e2-0"]);
        assert!(!p.exists(), "take must remove the file");
        assert!(take(&home).is_empty());

        // Rejects empty, control-char, or oversize (> 128 byte) app ids.
        assert!(add_dlss(&home, "").is_err());
        assert!(add_dlss(&home, "bad\nid").is_err());
        assert!(add_dlss(&home, &"a".repeat(MAX_ID_BYTES + 1)).is_err());
        assert!(add_dlss(&home, &"a".repeat(MAX_ID_BYTES)).is_ok());

        // Caps at 64 ids.
        for i in 0..80 {
            add_dlss(&home, &format!("app-{i}")).unwrap();
        }
        let taken = take(&home);
        assert_eq!(taken.dlss.len(), MAX_IDS);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn take_cleans_damaged_and_symlink_but_leaves_directory() {
        let home = tmp_home("damaged");
        let p = home.join(FILE);

        // Bad JSON is returned empty and removed.
        std::fs::write(&p, b"not json").unwrap();
        assert!(take(&home).is_empty());
        assert!(!p.exists());

        // Oversize (> 64 KB) is returned empty and removed.
        let big = format!(
            r#"{{"dlss":["e1-0"],"pad":"{}"}}"#,
            "a".repeat(MAX_BYTES as usize + 10)
        );
        std::fs::write(&p, big).unwrap();
        assert!(take(&home).is_empty());
        assert!(!p.exists());

        // Symlink is returned empty, symlink is removed, target is untouched.
        let target = home.join("target.json");
        let body = br#"{"components":["visual-cpp"],"dlss":["e1-0"]}"#;
        std::fs::write(&target, body).unwrap();
        std::os::unix::fs::symlink(&target, &p).unwrap();
        assert!(take(&home).is_empty());
        assert!(std::fs::symlink_metadata(&p).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), body);

        // Directory at our file name is left untouched.
        std::fs::create_dir(&p).unwrap();
        assert!(take(&home).is_empty());
        assert!(std::fs::symlink_metadata(&p).unwrap().is_dir());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn directx_asks_round_trip_and_old_files_without_directx_still_read() {
        let home = tmp_home("directx");
        let p = home.join(FILE);

        // Old file without the optional "directx" field still reads.
        std::fs::write(&p, br#"{"components":["visual-cpp"],"dlss":["e1-0"]}"#).unwrap();
        let taken = take(&home);
        assert_eq!(taken.components, vec![Component::VisualCpp]);
        assert_eq!(taken.dlss, vec!["e1-0"]);
        assert!(taken.directx.is_empty());

        add_directx(&home, "e2-0").unwrap();
        add_directx(&home, "e2-0").unwrap();
        add_directx(&home, "e3-0").unwrap();
        let raw: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(raw["directx"], json!(["e2-0", "e3-0"]));
        let taken = take(&home);
        assert_eq!(taken.directx, vec!["e2-0", "e3-0"]);
        assert!(add_directx(&home, "").is_err());
        assert!(add_directx(&home, "bad\nid").is_err());
        assert!(add_directx(&home, &"a".repeat(MAX_ID_BYTES + 1)).is_err());

        for i in 0..80 {
            add_directx(&home, &format!("dx-{i}")).unwrap();
        }
        assert_eq!(take(&home).directx.len(), MAX_IDS);

        let _ = std::fs::remove_dir_all(&home);
    }
}

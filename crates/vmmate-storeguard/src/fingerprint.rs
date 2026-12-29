//! The client's version as its files show it, read from the host side of the environment's
//! drive_c: case-insensitive as Windows looks files up, never through a symbolic link (the guest
//! writes these folders), bounded reads only. No file time is part of it: a
//! re-downloaded update is the same version, so the daily cap and "keep this version" hold.

use crate::store::{Probe, Spec};
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use std::path::{Path, PathBuf};

/// Entries of one folder looked at, at most (a folder with more is not a client's).
const DIR_MAX: usize = 4096;
/// Bytes of a Steam manifest read, at most.
const MANIFEST_MAX: u64 = 64 << 10;
/// Bytes of a key binary hashed, at most (its size covers the rest).
const HASH_MAX: u64 = 256 << 20;
/// Build folders recorded per probe, at most (the newest; the version is the highest).
pub const VERSIONED_MAX: usize = 16;

/// One file the version is read from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    /// Relative to the client's root (or "+<extra folder>/..."), lower case.
    pub path: String,
    pub size: u64,
    /// SHA-256 of the content (its first 16 bytes, hex); empty for a folder, or in a record
    /// written by an older version (which held the file's time instead).
    #[serde(default)]
    pub hash: String,
}

/// What the client's files say its version is. Two fingerprints are the same client when
/// [Fingerprint::same] says so.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fingerprint {
    /// The version the client states (Steam's manifest, Battle.net's build folders), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub files: Vec<Fact>,
}

impl Fingerprint {
    /// No probe found anything: the client is not installed there (or not readable).
    pub fn is_empty(&self) -> bool {
        self.version.is_none() && self.files.is_empty()
    }

    /// The same client: the same stated version, files, sizes and contents. A fact without a hash
    /// (a record from before content hashes) matches on its size.
    pub fn same(&self, o: &Fingerprint) -> bool {
        self.version == o.version
            && self.files.len() == o.files.len()
            && self.files.iter().zip(&o.files).all(|(a, b)| {
                a.path == b.path
                    && a.size == b.size
                    && (a.hash.is_empty() || b.hash.is_empty() || a.hash == b.hash)
            })
    }

    /// A short name for messages and records: the stated version, else a hash of the files.
    pub fn label(&self) -> String {
        if let Some(v) = &self.version {
            return v.clone();
        }
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for f in &self.files {
            for b in f
                .path
                .bytes()
                .chain(f.size.to_le_bytes())
                .chain(f.hash.bytes())
            {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100_0000_01b3);
            }
        }
        format!("files-{:08x}", h as u32)
    }
}

/// The path of `rel` ('/'-separated components) under `base`, matched case-insensitively,
/// when every component is a real entry (no symbolic link) and every folder on the way is a
/// folder. The last component may be a file or a folder.
pub fn resolve(base: &Path, rel: &[&str]) -> Option<PathBuf> {
    let mut p = base.to_path_buf();
    if !std::fs::symlink_metadata(&p).ok()?.is_dir() {
        return None;
    }
    for (i, c) in rel.iter().enumerate() {
        if c.is_empty() || *c == "." || *c == ".." || c.contains('/') {
            return None;
        }
        let exact = p.join(c);
        let next = if std::fs::symlink_metadata(&exact).is_ok() {
            exact
        } else {
            let rd = std::fs::read_dir(&p).ok()?;
            let hit = rd.take(DIR_MAX).flatten().find(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(c))
            })?;
            hit.path()
        };
        let m = std::fs::symlink_metadata(&next).ok()?;
        if m.file_type().is_symlink() || (i + 1 < rel.len() && !m.is_dir()) {
            return None;
        }
        p = next;
    }
    Some(p)
}

/// `rel` split on '/' (empty components dropped).
pub fn split(rel: &str) -> Vec<&str> {
    rel.split('/').filter(|c| !c.is_empty()).collect()
}

/// Opens a file without following a symbolic link in its last component.
pub fn open_nofollow(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
}

/// The content hash of a file (opened without following a link), bounded to HASH_MAX bytes.
fn content_hash(p: &Path) -> Option<String> {
    use sha2::Digest as _;
    let f = open_nofollow(p).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut h = sha2::Sha256::new();
    let mut r = f.take(HASH_MAX);
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = r.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(
        h.finalize()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// The `"version"` value of a Steam client manifest (a VDF text file).
pub fn steam_manifest_version(text: &str) -> Option<String> {
    let i = text.find("\"version\"")?;
    let rest = &text[i + "\"version\"".len()..];
    let a = rest.find('"')?;
    let rest = &rest[a + 1..];
    let b = rest.find('"')?;
    let v = &rest[..b];
    (!v.is_empty() && v.len() <= 32 && v.bytes().all(|c| c.is_ascii_digit())).then(|| v.to_string())
}

/// The highest build number of a folder's entries named `<prefix><number>`.
fn versioned(dir: &Path, prefix: &str) -> Option<(String, Vec<String>)> {
    let rd = std::fs::read_dir(dir).ok()?;
    let pl = prefix.to_ascii_lowercase();
    let mut found: Vec<(u64, String)> = vec![];
    for e in rd.take(DIR_MAX).flatten() {
        let Some(n) = e.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        let Some(rest) = n.strip_prefix(&pl) else {
            continue;
        };
        if let Ok(v) = rest.parse::<u64>() {
            found.push((v, n));
        }
    }
    found.sort_by(|a, b| b.cmp(a));
    found.truncate(VERSIONED_MAX);
    let best = found.first()?.0;
    let mut names: Vec<String> = found.into_iter().map(|(_, n)| n).collect();
    names.sort();
    Some((best.to_string(), names))
}

fn probe(base: &Path, tag: &str, p: Probe, fp: &mut Fingerprint) {
    match p {
        Probe::File(rel) => {
            if let Some(path) = resolve(base, &split(rel))
                && let Ok(m) = std::fs::symlink_metadata(&path)
                && m.is_file()
            {
                fp.files.push(Fact {
                    path: format!("{tag}{}", rel.to_ascii_lowercase()),
                    size: m.len(),
                    hash: content_hash(&path).unwrap_or_default(),
                });
            }
        }
        Probe::SteamManifest(rel) => {
            let Some(path) = resolve(base, &split(rel)) else {
                return;
            };
            let Ok(f) = open_nofollow(&path) else {
                return;
            };
            let Ok(m) = f.metadata() else {
                return;
            };
            if !m.is_file() {
                return;
            }
            let mut buf = Vec::new();
            if f.take(MANIFEST_MAX).read_to_end(&mut buf).is_err() {
                return;
            }
            if let Some(v) = steam_manifest_version(&String::from_utf8_lossy(&buf))
                && fp.version.is_none()
            {
                fp.version = Some(v);
            }
        }
        Probe::Versioned(prefix) => {
            if let Some((v, names)) = versioned(base, prefix) {
                for n in names {
                    fp.files.push(Fact {
                        path: format!("{tag}{n}/"),
                        size: 0,
                        hash: String::new(),
                    });
                }
                if fp.version.is_none() {
                    fp.version = Some(v);
                }
            }
        }
    }
}

/// The client's fingerprint: its probes under its root (drive_c-relative components) and its
/// extra folders. The files are sorted, so equal clients give equal fingerprints.
pub fn fingerprint(spec: &Spec, drive_c: &Path, root: &[String]) -> Fingerprint {
    let mut fp = Fingerprint::default();
    let comps: Vec<&str> = root.iter().map(String::as_str).collect();
    if let Some(base) = resolve(drive_c, &comps) {
        for p in spec.probes {
            probe(&base, "", *p, &mut fp);
        }
    }
    for x in spec.extra {
        if let Some(base) = resolve(drive_c, &split(x.rel)) {
            let tag = format!("+{}/", x.rel.to_ascii_lowercase());
            for p in x.probes {
                probe(&base, &tag, *p, &mut fp);
            }
        }
    }
    fp.files.sort_by(|a, b| a.path.cmp(&b.path));
    fp
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::store::{Store, spec};

    pub(crate) fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmmate-storeguard-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub(crate) fn put(base: &Path, rel: &str, body: &[u8]) {
        let p = base.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn root(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn steam_manifest_gives_the_version_and_files_change_the_fingerprint() {
        let c = tmp("fp-steam");
        let m = "\"win32\"\n{\n\t\"version\"\t\t\"1769731672\"\n\t\"ostype\"\t\t\"win10\"\n}\n";
        put(
            &c,
            "Program Files (x86)/Steam/package/steam_client_win32.manifest",
            m.as_bytes(),
        );
        put(&c, "Program Files (x86)/Steam/steam.exe", b"MZ one");
        let r = root(&["program files (x86)", "STEAM"]);
        let a = fingerprint(spec(Store::Steam), &c, &r);
        assert_eq!(a.version.as_deref(), Some("1769731672"));
        assert_eq!(a.label(), "1769731672");
        assert_eq!(a.files.len(), 1, "{a:?}");
        assert_eq!(a, fingerprint(spec(Store::Steam), &c, &r));
        // a re-download of the same files (new times) is the same client
        put(&c, "Program Files (x86)/Steam/steam.exe", b"MZ one");
        let f = std::fs::File::options()
            .write(true)
            .open(c.join("Program Files (x86)/Steam/steam.exe"))
            .unwrap();
        f.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
        assert!(a.same(&fingerprint(spec(Store::Steam), &c, &r)));
        // same size, other content: another client
        put(&c, "Program Files (x86)/Steam/steam.exe", b"MZ two");
        let b = fingerprint(spec(Store::Steam), &c, &r);
        assert!(!a.same(&b));
        // a record from before content hashes matches on size
        let mut old = a.clone();
        old.files[0].hash.clear();
        assert!(old.same(&b) && old.same(&a));
        let legacy: Fact =
            serde_json::from_str(r#"{"path":"steam.exe","size":6,"mtime":5}"#).unwrap();
        assert!(legacy.hash.is_empty());
        let _ = std::fs::remove_dir_all(&c);
    }

    #[test]
    fn battlenet_build_folders_and_agent() {
        let c = tmp("fp-bnet");
        for d in ["Battle.net.15234", "Battle.net.15301", "Battle.net.beta"] {
            std::fs::create_dir_all(c.join("Program Files (x86)/Battle.net").join(d)).unwrap();
        }
        put(
            &c,
            "Program Files (x86)/Battle.net/Battle.net Launcher.exe",
            b"MZ",
        );
        std::fs::create_dir_all(c.join("ProgramData/Battle.net/Agent/Agent.9852")).unwrap();
        let fp = fingerprint(
            spec(Store::Battlenet),
            &c,
            &root(&["Program Files (x86)", "Battle.net"]),
        );
        assert_eq!(fp.version.as_deref(), Some("15301"));
        // many build folders: only the newest few are recorded (the record stays small)
        for b in 0..40 {
            std::fs::create_dir_all(
                c.join(format!("ProgramData/Battle.net/Agent/Agent.{}", 9000 + b)),
            )
            .unwrap();
        }
        let many = fingerprint(
            spec(Store::Battlenet),
            &c,
            &root(&["Program Files (x86)", "Battle.net"]),
        );
        let agents: Vec<&str> = many
            .files
            .iter()
            .map(|f| f.path.as_str())
            .filter(|p| p.starts_with("+programdata"))
            .collect();
        assert_eq!(agents.len(), VERSIONED_MAX, "{agents:?}");
        assert!(agents.contains(&"+programdata/battle.net/agent/agent.9852/"));
        assert!(!agents.contains(&"+programdata/battle.net/agent/agent.9000/"));
        let paths: Vec<&str> = fp.files.iter().map(|f| f.path.as_str()).collect();
        assert!(
            paths.contains(&"+programdata/battle.net/agent/agent.9852/"),
            "{paths:?}"
        );
        assert!(paths.contains(&"battle.net.15234/"), "{paths:?}");
        let _ = std::fs::remove_dir_all(&c);
    }

    #[test]
    fn symlinks_are_never_followed_and_missing_clients_are_empty() {
        let c = tmp("fp-link");
        let outside = tmp("fp-link-outside");
        put(&outside, "steam.exe", b"host file");
        std::fs::create_dir_all(c.join("Program Files (x86)")).unwrap();
        std::os::unix::fs::symlink(&outside, c.join("Program Files (x86)/Steam")).unwrap();
        let fp = fingerprint(
            spec(Store::Steam),
            &c,
            &root(&["Program Files (x86)", "Steam"]),
        );
        assert!(fp.is_empty(), "{fp:?}");
        // a manifest that is a link to a host file is not read
        std::fs::remove_file(c.join("Program Files (x86)/Steam")).unwrap();
        std::fs::create_dir_all(c.join("Program Files (x86)/Steam/package")).unwrap();
        put(&outside, "m", b"\"version\" \"1\"");
        std::os::unix::fs::symlink(
            outside.join("m"),
            c.join("Program Files (x86)/Steam/package/steam_client_win32.manifest"),
        )
        .unwrap();
        let fp = fingerprint(
            spec(Store::Steam),
            &c,
            &root(&["Program Files (x86)", "Steam"]),
        );
        assert!(fp.is_empty(), "{fp:?}");
        assert!(resolve(&c, &["..", "x"]).is_none());
        let _ = std::fs::remove_dir_all(&c);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn manifest_parse_refuses_odd_values() {
        assert_eq!(
            steam_manifest_version("\"version\" \"12\""),
            Some("12".into())
        );
        assert_eq!(steam_manifest_version("\"version\" \"1.2\""), None);
        assert_eq!(steam_manifest_version("\"version\""), None);
        assert_eq!(steam_manifest_version(""), None);
        let fp = Fingerprint {
            version: None,
            files: vec![Fact {
                path: "a".into(),
                size: 1,
                hash: "00".into(),
            }],
        };
        assert!(fp.label().starts_with("files-"));
    }
}

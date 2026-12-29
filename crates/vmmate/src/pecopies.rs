//! A base's copies of the engine's PE modules (`drive_c/windows/{system32,syswow64}`).
//!
//! Wine copies its builtin PE modules into the prefix and renews those copies only in a
//! prefix update, which runs when the engine's `wine.inf` is newer than the prefix's
//! `.update-timestamp`. An engine update that only rebuilds DLLs (vmm5 0029/0030: dxgi,
//! windows.storage.applicationdata) leaves `wine.inf` alone, so `base_refresh` used to keep
//! the old copies and environments kept loading the old code (engine/README "vmm5 update:
//! 0002-0032"; the builder replaced them by hand).
//!
//! `base_refresh` now replaces a copy when it is byte-identical to the **previous engine's**
//! file of the same name, and leaves every other file alone (an app's own DLL, a native
//! Microsoft DLL a base recipe installed, vmmate-d3d's `dxgi.dll` forwarder). The previous
//! engine's files are known from, in order:
//! 1. the base's manifest [`MANIFEST`]: the sha256 of each copy that matched the engine when
//!    the base was made or last refreshed (written by `base_create` and `base_refresh`; a
//!    `base_snapshot` keeps it, and a copy an app changed no longer matches its hash);
//! 2. `previous_engine`: an engine install or a backup of its replaced files (same layout,
//!    `.../lib/wine/<arch>-windows/`), for bases made before the manifest existed;
//! 3. for copies the manifest does not list: a copy that carries Wine's builtin marker ("Wine
//!    builtin DLL" at 0x40, which Wine's own PE modules have and no Microsoft or app DLL does)
//!    is an earlier engine build's, which wineboot's prefix update would replace too. Measured
//!    on `win64-v2-pro`: kernelbase from vmm4-strip, ntdll from vmm3, wined3d/uxtheme/
//!    winemagic.drv from before 0025, all marked; VMMate's own services.exe/wineboot.exe and
//!    .NET's dxva2/evr carry no marker and are kept.
//!
//! A copy the manifest lists but that changed since (an app or a recipe replaced it) is kept.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::{Error, Result};

/// Per-base manifest: `<dir>/<name>\t<sha256>` per line, `dir` = system32 or syswow64.
pub const MANIFEST: &str = ".vmmate-pe-copies";

const MARKER: &[u8] = b"Wine builtin DLL\0";

/// The prefix directories and the engine's builtin directory each one copies, by arch
/// (`#arch=` in system.reg). A 64-bit prefix's system32 comes from `x86_64-windows`, or on a
/// native arm64 engine (which has none) from `aarch64-windows` (ARM64X): before, system32 of
/// a native engine's base was never renewed (its manifest listed no system32 copy).
pub fn dir_pairs(prefix_arch: &str, engine_lib: &Path) -> Vec<(&'static str, &'static str)> {
    match prefix_arch {
        "win32" => vec![("system32", "i386-windows")],
        _ if !engine_lib.join("x86_64-windows").is_dir()
            && engine_lib.join("aarch64-windows").is_dir() =>
        {
            vec![
                ("system32", "aarch64-windows"),
                ("syswow64", "i386-windows"),
            ]
        }
        _ => vec![("system32", "x86_64-windows"), ("syswow64", "i386-windows")],
    }
}

/// Why a copy was replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Manifest,
    PreviousEngine,
    WineMarker,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::Manifest => "manifest",
            Reason::PreviousEngine => "previous_engine",
            Reason::WineMarker => "wine_builtin_marker",
        }
    }
}

/// What `refresh` did.
#[derive(Debug, Default)]
pub struct Outcome {
    pub replaced: Vec<(String, Reason)>,
    /// Copies that differ from the engine but are not the previous engine's (kept).
    pub kept: Vec<String>,
    /// Copies already identical to the engine.
    pub current: usize,
}

impl Outcome {
    pub fn json(&self) -> Value {
        let replaced: Vec<Value> = self
            .replaced
            .iter()
            .map(|(f, r)| json!({"file": f, "because": r.as_str()}))
            .collect();
        json!({"replaced": replaced, "kept_different": self.kept, "current": self.current})
    }
}

/// Read a base's manifest (missing or unreadable: empty).
pub fn read_manifest(prefix: &Path) -> HashMap<String, String> {
    // the prefix is guest-writable: no link followed, capped (guestfs)
    let text = crate::guestfs::read_to_string_capped(prefix, &prefix.join(MANIFEST), 16 << 20)
        .unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let (f, h) = l.split_once('\t')?;
            (h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| (f.to_string(), h.to_ascii_lowercase()))
        })
        .collect()
}

/// A PE copy in the prefix (guest-writable), read without following a link on the way or at
/// it, never blocking, capped (guestfs).
fn guest_bytes(prefix: &Path, path: &Path) -> Option<Vec<u8>> {
    crate::guestfs::read_capped(prefix, path, 512 << 20).ok()
}

fn has_marker(prefix: &Path, path: &Path) -> bool {
    guest_bytes(prefix, path).is_some_and(|b| is_wine_builtin(&b))
}

/// The PE file carries Wine's builtin marker ("Wine builtin DLL" at 0x40).
pub fn is_wine_builtin(b: &[u8]) -> bool {
    b.len() >= 0x40 + MARKER.len() && b[0x40..0x40 + MARKER.len()] == *MARKER
}

fn sha(prefix: &Path, path: &Path) -> Option<String> {
    guest_bytes(prefix, path).map(|b| crate::util::sha256_hex(&b))
}

/// The engine's file `a` (trusted) and the prefix's `b`: same bytes.
fn identical(prefix: &Path, a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::symlink_metadata(b)) {
        (Ok(ma), Ok(mb)) if ma.len() == mb.len() && mb.file_type().is_file() => {
            matches!((std::fs::read(a), guest_bytes(prefix, b)), (Ok(x), Some(y)) if x == y)
        }
        _ => false,
    }
}

/// Replace the prefix's `dst` with a copy of the engine's `src` (atomically, never through a
/// link: guestfs), keeping `dst`'s permission bits.
fn replace_file(prefix: &Path, src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::symlink_metadata(dst)
        .map_err(|e| Error::io_path("stat", dst, e))?
        .permissions()
        .mode()
        & 0o777;
    crate::guestfs::copy_into(prefix, src, dst, mode)
}

/// Bring `prefix`'s PE copies up to the engine whose builtin directories are `engine_lib`
/// (`.../lib/wine`), then rewrite the manifest. `previous_lib`: the previous engine's
/// `.../lib/wine` (an install or a backup of its replaced files), if known.
pub fn refresh(
    prefix: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
    previous_lib: Option<&Path>,
) -> Result<Outcome> {
    walk(prefix, prefix_arch, engine_lib, previous_lib, true)
}

/// The copies [`refresh`] would replace now, by the manifest and marker rules (empty: the
/// prefix's copies are the engine's, or kept on purpose). Nothing is written.
pub fn pending(prefix: &Path, prefix_arch: &str, engine_lib: &Path) -> Result<Vec<String>> {
    walk(prefix, prefix_arch, engine_lib, None, false)
        .map(|o| o.replaced.into_iter().map(|(k, _)| k).collect())
}

/// [`refresh`], or with `apply` false only what it would do.
fn walk(
    prefix: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
    previous_lib: Option<&Path>,
    apply: bool,
) -> Result<Outcome> {
    let manifest = read_manifest(prefix);
    let mut out = Outcome::default();
    let mut new_manifest: Vec<(String, String)> = Vec::new();
    for (dir, arch) in dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let pdir = prefix.join("drive_c/windows").join(dir);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        for name in names {
            let dst = pdir.join(&name);
            // Never through a symlink, and only files the prefix already has.
            match std::fs::symlink_metadata(&dst) {
                Ok(m) if m.file_type().is_file() => {}
                _ => continue,
            }
            let src = edir.join(&name);
            let key = format!("{dir}/{name}");
            if identical(prefix, &src, &dst) {
                out.current += 1;
                if let Some(h) = sha(prefix, &dst) {
                    new_manifest.push((key, h));
                }
                continue;
            }
            let have = sha(prefix, &dst);
            let reason = match manifest.get(&key) {
                // The manifest is authoritative for the copies it lists: unchanged since the
                // last refresh means it is the previous engine's; anything else was changed
                // on purpose (an app, a recipe) and is kept.
                Some(h) => (have.as_ref() == Some(h)).then_some(Reason::Manifest),
                None => {
                    if let Some(p) = previous_lib.map(|p| p.join(arch).join(&name))
                        && p.is_file()
                        && identical(prefix, &p, &dst)
                    {
                        Some(Reason::PreviousEngine)
                    } else if has_marker(prefix, &dst) {
                        Some(Reason::WineMarker)
                    } else {
                        None
                    }
                }
            };
            match reason {
                Some(r) => {
                    if apply {
                        replace_file(prefix, &src, &dst)?;
                        if let Some(h) = sha(prefix, &dst) {
                            new_manifest.push((key.clone(), h));
                        }
                    }
                    out.replaced.push((key, r));
                }
                None => out.kept.push(key),
            }
        }
    }
    if apply {
        write_manifest(prefix, &new_manifest)?;
    }
    Ok(out)
}

/// Record the copies of `prefix` that are identical to the engine's (for `base_create`).
pub fn record(prefix: &Path, prefix_arch: &str, engine_lib: &Path) -> Result<usize> {
    let mut m = Vec::new();
    for (dir, arch) in dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let pdir = prefix.join("drive_c/windows").join(dir);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        for e in rd.filter_map(|e| e.ok()) {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let dst = pdir.join(&name);
            if std::fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_file())
                && identical(prefix, &e.path(), &dst)
                && let Some(h) = sha(prefix, &dst)
            {
                m.push((format!("{dir}/{name}"), h));
            }
        }
    }
    m.sort();
    write_manifest(prefix, &m)?;
    Ok(m.len())
}

/// The engine copies `prefix` still has that differ from the engine's file and that a
/// refresh did not keep on purpose (`kept`: [`Outcome::kept`]): empty after a refresh that
/// renewed every copy it should have (baserefresh's check before a base is swapped in).
pub fn unrefreshed(
    prefix: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
    kept: &[String],
) -> Vec<String> {
    let mut bad = Vec::new();
    for (dir, arch) in dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let pdir = prefix.join("drive_c/windows").join(dir);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        for e in rd.filter_map(|e| e.ok()) {
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let key = format!("{dir}/{name}");
            let dst = pdir.join(&name);
            if !std::fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_file())
                || kept.contains(&key)
                || identical(prefix, &e.path(), &dst)
            {
                continue;
            }
            bad.push(key);
        }
    }
    bad.sort();
    bad
}

/// Wine-builtin engine-shipped files present in `before/drive_c/windows` (excluding
/// `drive_c/windows/temp`) that are no longer a regular file at the same path in `after`.
///
/// Wine's `setupapi/fakedll.c` unlinks a target DLL when writing its replacement fails (e.g.
/// disk full) and `wineboot` still exits 0; [`unrefreshed`] skips missing files so the loss
/// would pass unnoticed. Which shipped filenames count depends on the subfolder (matched
/// case-insensitively): below `drive_c/windows/system32` only the engine directory paired with
/// `"system32"` by [`dir_pairs`], below `drive_c/windows/syswow64` only the one paired with
/// `"syswow64"`, and elsewhere below `drive_c/windows` their union. A missing file is reported
/// only when its old copy in `before` carries Wine's builtin marker ([`is_wine_builtin`], read
/// only when the file is missing), so an installer's pending rename deleting a native DLL with a
/// module's name is not mistaken for a lost builtin.
pub fn lost(
    before: &Path,
    after: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
) -> Result<Vec<String>> {
    let mut system32: HashSet<String> = HashSet::new();
    let mut syswow64: HashSet<String> = HashSet::new();
    let mut all: HashSet<String> = HashSet::new();
    for (dir, arch) in dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        for e in rd.filter_map(|e| e.ok()) {
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if let Ok(name) = e.file_name().into_string() {
                let lower = name.to_ascii_lowercase();
                match dir {
                    "system32" => {
                        system32.insert(lower.clone());
                    }
                    "syswow64" => {
                        syswow64.insert(lower.clone());
                    }
                    _ => {}
                }
                all.insert(lower);
            }
        }
    }

    let win_rel = PathBuf::from("drive_c/windows");
    let win_root = before.join(&win_rel);
    match std::fs::symlink_metadata(&win_root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_path("stat", &win_root, e)),
    }

    #[derive(Clone, Copy)]
    enum Place {
        Root,
        System32,
        SysWow64,
        Other,
    }

    let mut missing = Vec::new();
    let mut stack = vec![(win_rel, Place::Root)];
    while let Some((rel, place)) = stack.pop() {
        let dir_path = before.join(&rel);
        let rd = std::fs::read_dir(&dir_path).map_err(|e| Error::io_path("read", &dir_path, e))?;
        for entry in rd {
            let entry = entry.map_err(|e| Error::io_path("read", &dir_path, e))?;
            let file_name = entry.file_name();
            let lower = file_name.to_string_lossy().to_ascii_lowercase();
            let r = rel.join(&file_name);
            if matches!(place, Place::Root) && lower == "temp" {
                continue;
            }
            let p = entry.path();
            let m = std::fs::symlink_metadata(&p).map_err(|e| Error::io_path("stat", &p, e))?;
            if m.is_dir() {
                let next = match place {
                    Place::Root if lower == "system32" => Place::System32,
                    Place::Root if lower == "syswow64" => Place::SysWow64,
                    Place::Root => Place::Other,
                    p => p,
                };
                stack.push((r, next));
            } else if m.is_file() {
                let names = match place {
                    Place::System32 => &system32,
                    Place::SysWow64 => &syswow64,
                    Place::Root | Place::Other => &all,
                };
                if names.contains(&lower)
                    && !std::fs::symlink_metadata(after.join(&r))
                        .is_ok_and(|am| am.file_type().is_file())
                    && has_marker(before, &p)
                {
                    missing.push(r.to_string_lossy().into_owned());
                }
            }
        }
    }
    missing.sort();
    Ok(missing)
}

/// Total size in bytes of the regular files in the engine's builtin PE directories for
/// `prefix_arch`: what a full prefix update writes.
pub fn engine_bytes(prefix_arch: &str, engine_lib: &Path) -> u64 {
    let mut total = 0u64;
    for (_, arch) in dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        for e in rd.filter_map(|e| e.ok()) {
            if e.file_type().is_ok_and(|t| t.is_file())
                && let Ok(m) = e.metadata()
            {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn write_manifest(prefix: &Path, entries: &[(String, String)]) -> Result<()> {
    let path: PathBuf = prefix.join(MANIFEST);
    let mut s = String::with_capacity(entries.len() * 96);
    for (k, h) in entries {
        s.push_str(k);
        s.push('\t');
        s.push_str(h);
        s.push('\n');
    }
    // the prefix is guest-writable: atomically, never through a planted link (guestfs)
    crate::guestfs::write_atomic(prefix, &path, s.as_bytes(), 0o644)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-pe-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn builtin(body: &[u8]) -> Vec<u8> {
        let mut v = vec![b'M', b'Z'];
        v.resize(0x40, 0);
        v.extend_from_slice(MARKER);
        v.extend_from_slice(body);
        v
    }

    fn native(body: &[u8]) -> Vec<u8> {
        let mut v = vec![b'M', b'Z'];
        v.resize(0x40, 0);
        v.extend_from_slice(b"This program cannot be run");
        v.extend_from_slice(body);
        v
    }

    struct Fx {
        root: PathBuf,
        prefix: PathBuf,
        old: PathBuf,
        new: PathBuf,
    }

    fn put(p: &Path, b: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b).unwrap();
    }

    /// Old engine: dxgi v1, kernel32 k, mscoree builtin. New engine: dxgi v2, kernel32 k,
    /// mscoree builtin m2. Prefix: dxgi v1 (system32 + syswow64), kernel32 k, native mscoree,
    /// app.dll (not an engine file).
    fn fixture(tag: &str) -> Fx {
        let root = tmpdir(tag);
        let (prefix, old, new) = (root.join("p"), root.join("old"), root.join("new"));
        for (lib, dxgi, mscoree) in [(&old, b"v1", b"m1"), (&new, b"v2", b"m2")] {
            for a in ["x86_64-windows", "i386-windows"] {
                put(
                    &lib.join(a).join("dxgi.dll"),
                    &builtin(&[dxgi, a.as_bytes()].concat()),
                );
                put(&lib.join(a).join("kernel32.dll"), &builtin(a.as_bytes()));
                put(&lib.join(a).join("mscoree.dll"), &builtin(mscoree));
            }
        }
        let w = prefix.join("drive_c/windows");
        for (d, a) in [("system32", "x86_64-windows"), ("syswow64", "i386-windows")] {
            put(
                &w.join(d).join("dxgi.dll"),
                &builtin(&[&b"v1"[..], a.as_bytes()].concat()),
            );
            put(&w.join(d).join("kernel32.dll"), &builtin(a.as_bytes()));
            put(&w.join(d).join("mscoree.dll"), &native(b"microsoft"));
            put(&w.join(d).join("app.dll"), &native(b"app"));
        }
        Fx {
            root,
            prefix,
            old,
            new,
        }
    }

    fn read(p: &Path) -> Vec<u8> {
        std::fs::read(p).unwrap()
    }

    #[test]
    fn manifest_names_the_previous_engine() {
        let f = fixture("manifest");
        assert_eq!(record(&f.prefix, "win64", &f.old).unwrap(), 4);
        let o = refresh(&f.prefix, "win64", &f.new, None).unwrap();
        let mut r: Vec<_> = o.replaced.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        r.sort();
        assert_eq!(
            r,
            vec![
                ("system32/dxgi.dll", Reason::Manifest),
                ("syswow64/dxgi.dll", Reason::Manifest)
            ]
        );
        assert_eq!(o.current, 2);
        // The native mscoree differs from the engine's builtin and is kept.
        assert_eq!(o.kept.len(), 2);
        let w = f.prefix.join("drive_c/windows");
        assert_eq!(
            read(&w.join("system32/dxgi.dll")),
            read(&f.new.join("x86_64-windows/dxgi.dll"))
        );
        assert_eq!(
            read(&w.join("syswow64/dxgi.dll")),
            read(&f.new.join("i386-windows/dxgi.dll"))
        );
        assert_eq!(read(&w.join("system32/mscoree.dll")), native(b"microsoft"));
        assert_eq!(read(&w.join("system32/app.dll")), native(b"app"));
        // The manifest now names the new engine's copies; a second refresh changes nothing.
        let o2 = refresh(&f.prefix, "win64", &f.new, None).unwrap();
        assert!(o2.replaced.is_empty());
        assert_eq!(o2.current, 4);
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn copy_an_app_changed_is_kept() {
        let f = fixture("changed");
        record(&f.prefix, "win64", &f.old).unwrap();
        // An app (or a recipe) overwrote the copy with its own build: not the engine's any more.
        let d = f.prefix.join("drive_c/windows/system32/dxgi.dll");
        put(&d, &builtin(b"patched by an app"));
        let o = refresh(&f.prefix, "win64", &f.new, None).unwrap();
        assert_eq!(o.replaced.len(), 1, "{:?}", o.replaced);
        assert_eq!(read(&d), builtin(b"patched by an app"));
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn previous_engine_dir_without_manifest() {
        let f = fixture("prev");
        // vmmate-d3d's forwarder in system32 (no Wine marker, not the old engine's file).
        let d = f.prefix.join("drive_c/windows/system32/dxgi.dll");
        put(&d, &native(b"vmmate-d3d forwarder"));
        let o = refresh(&f.prefix, "win64", &f.new, Some(&f.old)).unwrap();
        assert_eq!(
            o.replaced,
            vec![("syswow64/dxgi.dll".to_string(), Reason::PreviousEngine)]
        );
        assert_eq!(read(&d), native(b"vmmate-d3d forwarder"));
        assert!(read_manifest(&f.prefix).contains_key("syswow64/dxgi.dll"));
        assert!(!read_manifest(&f.prefix).contains_key("system32/dxgi.dll"));
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn marker_rule_for_copies_without_manifest_entry() {
        let f = fixture("marker");
        let o = refresh(&f.prefix, "win64", &f.new, None).unwrap();
        assert_eq!(o.replaced.len(), 2);
        assert!(o.replaced.iter().all(|(_, r)| *r == Reason::WineMarker));
        // Native and app DLLs never carry the marker.
        assert_eq!(
            read(&f.prefix.join("drive_c/windows/system32/mscoree.dll")),
            native(b"microsoft")
        );
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn older_engine_copy_replaced_by_marker_even_with_previous_engine() {
        let f = fixture("older");
        // kernel32 from an engine older than `old`: neither old's nor new's file, but Wine's.
        let k = f.prefix.join("drive_c/windows/system32/kernel32.dll");
        put(&k, &builtin(b"engine before old"));
        let o = refresh(&f.prefix, "win64", &f.new, Some(&f.old)).unwrap();
        let mut r: Vec<_> = o.replaced.iter().map(|(k, r)| (k.as_str(), *r)).collect();
        r.sort();
        assert_eq!(
            r,
            vec![
                ("system32/dxgi.dll", Reason::PreviousEngine),
                ("system32/kernel32.dll", Reason::WineMarker),
                ("syswow64/dxgi.dll", Reason::PreviousEngine),
            ]
        );
        assert_eq!(read(&k), read(&f.new.join("x86_64-windows/kernel32.dll")));
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn win32_prefix_maps_system32_to_i386() {
        let lib = tmpdir("pairs");
        assert_eq!(dir_pairs("win32", &lib), vec![("system32", "i386-windows")]);
        assert_eq!(
            dir_pairs("win64", &lib),
            vec![("system32", "x86_64-windows"), ("syswow64", "i386-windows")]
        );
        std::fs::remove_dir_all(&lib).unwrap();
    }

    #[test]
    fn native_arm64_engine_renews_system32_from_aarch64() {
        let root = tmpdir("arm64x");
        let (prefix, new) = (root.join("p"), root.join("new"));
        put(
            &new.join("aarch64-windows/ntdll.dll"),
            &builtin(b"arm64x v2"),
        );
        put(&new.join("i386-windows/ntdll.dll"), &builtin(b"i386 v2"));
        let w = prefix.join("drive_c/windows");
        put(&w.join("system32/ntdll.dll"), &builtin(b"arm64x v1"));
        put(&w.join("syswow64/ntdll.dll"), &builtin(b"i386 v1"));
        assert_eq!(
            dir_pairs("win64", &new),
            vec![
                ("system32", "aarch64-windows"),
                ("syswow64", "i386-windows")
            ]
        );
        assert_eq!(
            unrefreshed(&prefix, "win64", &new, &[]),
            vec!["system32/ntdll.dll", "syswow64/ntdll.dll"]
        );
        assert_eq!(
            pending(&prefix, "win64", &new).unwrap(),
            vec!["system32/ntdll.dll", "syswow64/ntdll.dll"]
        );
        // a dry run writes nothing
        assert_eq!(read(&w.join("system32/ntdll.dll")), builtin(b"arm64x v1"));
        assert!(!prefix.join(MANIFEST).exists());
        let o = refresh(&prefix, "win64", &new, None).unwrap();
        assert_eq!(o.replaced.len(), 2);
        assert!(pending(&prefix, "win64", &new).unwrap().is_empty());
        assert_eq!(read(&w.join("system32/ntdll.dll")), builtin(b"arm64x v2"));
        assert!(unrefreshed(&prefix, "win64", &new, &o.kept).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unrefreshed_spares_kept_copies() {
        let f = fixture("unref");
        let o = refresh(&f.prefix, "win64", &f.new, None).unwrap();
        // the native mscoree copies differ from the engine but were kept on purpose
        assert_eq!(o.kept.len(), 2);
        assert!(unrefreshed(&f.prefix, "win64", &f.new, &o.kept).is_empty());
        assert_eq!(unrefreshed(&f.prefix, "win64", &f.new, &[]).len(), 2);
        std::fs::remove_dir_all(&f.root).unwrap();
    }

    #[test]
    fn manifest_ignores_bad_lines() {
        let root = tmpdir("badman");
        std::fs::write(
            root.join(MANIFEST),
            format!(
                "system32/a.dll\t{}\nnot a line\nsystem32/b.dll\tzz\n",
                "ab".repeat(32)
            ),
        )
        .unwrap();
        let m = read_manifest(&root);
        assert_eq!(m.len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lost_scopes_names_by_dir_and_requires_wine_builtin_marker() {
        let root = tmpdir("lost-scope");
        let lib = root.join("lib");
        put(&lib.join("aarch64-windows/only64.dll"), &builtin(b"64"));
        put(
            &lib.join("aarch64-windows/vcruntime140.dll"),
            &builtin(b"vc64"),
        );
        put(
            &lib.join("i386-windows/vcruntime140.dll"),
            &builtin(b"vc32"),
        );
        put(&lib.join("i386-windows/shipped32.dll"), &builtin(b"32"));

        let before = root.join("before");
        let after = root.join("after");
        std::fs::create_dir_all(after.join("drive_c/windows")).unwrap();

        // 1) A 32-bit builtin copy whose module only the 64-bit dir still ships disappears from
        // SysWOW64 (mixed case) -> not lost.
        put(
            &before.join("drive_c/windows/SysWOW64/only64.dll"),
            &builtin(b"old 32"),
        );
        // 2) A native vcruntime140.dll in drive_c/windows/Installer disappears -> not lost.
        put(
            &before.join("drive_c/windows/Installer/vcruntime140.dll"),
            &native(b"microsoft vc"),
        );
        // 3) A builtin in SysWOW64 that i386-windows still ships disappears -> lost.
        put(
            &before.join("drive_c/windows/SysWOW64/shipped32.dll"),
            &builtin(b"old 32"),
        );

        let missing = lost(&before, &after, "win64", &lib).unwrap();
        assert_eq!(missing, vec!["drive_c/windows/SysWOW64/shipped32.dll"]);

        std::fs::remove_dir_all(&root).unwrap();
    }
}

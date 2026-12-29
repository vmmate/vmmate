//! What vmmate learns about a program from its bytes and its folder (docs/designs/no-bottles.md
//! §3.1 item 2): bounded host-side reads, cached by (path, size, mtime). The folder belongs to
//! the guest (guest-writable), so nothing here follows a link, every read is capped and every
//! listing is bounded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;

/// Most directory entries looked at per folder.
const MAX_LIST: usize = 4096;
/// Largest small file read (steam_appid.txt, goggame-*.info, .egstore manifests).
const MAX_SMALL: u64 = 64 << 10;
/// Most cached programs.
const MAX_CACHE: usize = 1024;
/// Exes up to this size get a sha256 (an exact-build match key).
pub const HASH_MAX: u64 = 64 << 20;
/// Largest resource section read whole for a program over [`HASH_MAX`]; of a larger one its
/// first [`RSRC_TABLES`] bytes and the icon and version leaves (vmmate-pe `compact_resources`).
const RSRC_MAX: u64 = 4 << 20;
const RSRC_TABLES: u64 = 1 << 20;

/// DLL names mod loaders and overlays proxy (§3.5).
pub const PROXY_DLLS: &[&str] = &[
    "dinput8",
    "version",
    "winmm",
    "dsound",
    "winhttp",
    "d3d9",
    "d3d11",
    "dxgi",
    "xinput1_3",
    "dbghelp",
];

/// The facts about one program.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ExeFacts {
    /// File name, lower case.
    pub exe: String,
    /// "x64", "x86", "arm64", ... (inspect's names).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The COFF machine number (for proxy DLLs: theirs must equal it).
    #[serde(skip)]
    pub machine_raw: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub company: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_version: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dotnet: bool,
    /// Graphics APIs it imports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub graphics: Vec<&'static str>,
    /// "unity", "unreal", "source1", "gamemaker", "rpgmaker-mv", "godot", "xna", "renpy", "unigine".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_family: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steam_appid: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gog_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epic: Option<String>,
    /// Real PE files next to the exe named like a proxied system DLL, with the exe's machine
    /// (lower case, no extension).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub proxies: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The exe's folder (for `dir_has`); not serialized.
    #[serde(skip)]
    pub dir: Option<PathBuf>,
}

/// Checks `dir_has` paths. The real one looks below the exe's folder; tests use a set.
pub trait DirProbe {
    fn has(&self, rel: &str) -> bool;
}

/// No folder: nothing is there.
pub struct NoDir;
impl DirProbe for NoDir {
    fn has(&self, _: &str) -> bool {
        false
    }
}

/// Looks below a folder, never through a link: each component must be a real file or folder.
pub struct FsProbe<'a>(pub &'a Path);
impl DirProbe for FsProbe<'_> {
    fn has(&self, rel: &str) -> bool {
        if !crate::profile::rel_path_ok(rel) {
            return false;
        }
        let mut p = self.0.to_path_buf();
        for c in rel.split('/') {
            p.push(c);
            match std::fs::symlink_metadata(&p) {
                Ok(m) if !m.file_type().is_symlink() => {}
                _ => return false,
            }
        }
        true
    }
}

impl DirProbe for std::collections::HashSet<String> {
    fn has(&self, rel: &str) -> bool {
        self.contains(rel)
    }
}

/// Open a regular file, never through a link in its last component. Its folders are the
/// exe's own (the callers refuse a link in any folder below the prefix's drive_c before they
/// gather, and `.egstore` is checked with [`real_dir`]).
fn open_nofollow(p: &Path) -> Option<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .ok()?;
    f.metadata().ok()?.is_file().then_some(f)
}

fn read_small(p: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let f = open_nofollow(p)?;
    let mut v = vec![];
    f.take(MAX_SMALL + 1).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= MAX_SMALL).then_some(v)
}

/// (lower-case name, is_dir) of a folder's entries, links left out, bounded.
fn list(dir: &Path) -> Vec<(String, bool)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    rd.take(MAX_LIST)
        .filter_map(|e| {
            let e = e.ok()?;
            let t = e.file_type().ok()?;
            if t.is_symlink() {
                return None;
            }
            Some((e.file_name().to_string_lossy().to_lowercase(), t.is_dir()))
        })
        .collect()
}

/// Real (not link) folder below `dir`.
fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir())
}

/// The engine family a folder shows (synthetic-folder tested). `entries` is the exe folder's
/// listing; `dir` the folder itself (for one or two bounded lookups above it).
pub fn engine_family(
    exe: &str,
    entries: &[(String, bool)],
    dir: Option<&Path>,
) -> Option<&'static str> {
    let has_file = |n: &str| entries.iter().any(|(e, d)| !d && e == n);
    let has_dir = |n: &str| entries.iter().any(|(e, d)| *d && e == n);
    let stem = exe.strip_suffix(".exe").unwrap_or(exe);
    if has_file("unityplayer.dll") || has_dir(&format!("{stem}_data")) {
        return Some("unity");
    }
    // UE4/UE5: <Game>/Binaries/Win64/<Game>-Win64-Shipping.exe below a root holding Engine/
    if stem.ends_with("-win64-shipping") || stem.ends_with("-wingdk-shipping") {
        return Some("unreal");
    }
    if let Some(d) = dir {
        // .../<Game>/Binaries/Win64 -> the root is two levels above <Game>
        let win64 = d
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("win64"));
        let bin = d
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n.eq_ignore_ascii_case("binaries"));
        if win64
            && bin
            && let Some(root) = d.parent().and_then(Path::parent).and_then(Path::parent)
            && real_dir(&root.join("Engine").join("Binaries"))
        {
            return Some("unreal");
        }
    }
    if has_file("data.win") && has_file("options.ini") {
        return Some("gamemaker");
    }
    if has_dir("www") && (has_file("nw.dll") || has_file("nw_elf.dll")) {
        return Some("rpgmaker-mv");
    }
    if has_file(&format!("{stem}.pck")) {
        return Some("godot");
    }
    if has_dir("renpy") && has_dir("game") {
        return Some("renpy");
    }
    if has_dir("bin")
        && dir.is_some_and(|d| real_dir(&d.join("bin")))
        && dir.is_some_and(|d| {
            std::fs::symlink_metadata(d.join("bin").join("engine.dll")).is_ok_and(|m| m.is_file())
        })
    {
        return Some("source1");
    }
    if has_file("microsoft.xna.framework.dll") || has_file("fna.dll") {
        return Some("xna");
    }
    // Unigine (Heaven, Valley, Superposition): the engine DLL beside the exe, which loads its
    // Direct3D renderer at run time (no Direct3D import anywhere)
    if has_file("unigine_x86.dll") || has_file("unigine_x64.dll") {
        return Some("unigine");
    }
    None
}

/// `steam_appid.txt`: the first decimal number.
fn steam_appid(dir: &Path) -> Option<u64> {
    let b = read_small(&dir.join("steam_appid.txt"))?;
    let s = String::from_utf8_lossy(&b);
    let n: String = s.trim().chars().take_while(char::is_ascii_digit).collect();
    n.parse().ok().filter(|&n| n > 0)
}

/// `goggame-<id>.info` (GOG Galaxy): the id from the file name (the file's `gameId` is not
/// read).
fn gog_id(entries: &[(String, bool)]) -> Option<u64> {
    entries.iter().find_map(|(n, d)| {
        if *d {
            return None;
        }
        n.strip_prefix("goggame-")?
            .strip_suffix(".info")?
            .parse()
            .ok()
    })
}

/// Epic: `.egstore/*.mancpn` holds `{"AppName": ...}`.
fn epic(dir: &Path) -> Option<String> {
    let eg = dir.join(".egstore");
    if !real_dir(&eg) {
        return None;
    }
    list(&eg).into_iter().take(16).find_map(|(n, d)| {
        if d || !n.ends_with(".mancpn") {
            return None;
        }
        let b = read_small(&eg.join(&n))?;
        let v: serde_json::Value = serde_json::from_slice(&b).ok()?;
        let a = v.get("AppName")?.as_str()?;
        (!a.is_empty() && a.len() <= 128).then(|| a.to_string())
    })
}

/// A PE file's machine and whether it is Wine's placeholder (4 KiB read, no links).
pub fn pe_machine(p: &Path) -> Option<(u16, bool)> {
    use std::io::Read;
    let f = open_nofollow(p)?;
    let mut head = vec![];
    f.take(4096).read_to_end(&mut head).ok()?;
    if !head.starts_with(b"MZ") || head.len() < 0x40 {
        return None;
    }
    let off = u32::from_le_bytes(head[0x3c..0x40].try_into().ok()?) as usize;
    let pe = head.get(off..off.checked_add(6)?)?;
    if &pe[..4] != b"PE\0\0" {
        return None;
    }
    let stub = &head[..off.min(head.len())];
    let has = |n: &[u8]| stub.windows(n.len()).any(|w| w == n);
    Some((
        u16::from_le_bytes([pe[4], pe[5]]),
        has(b"Wine placeholder DLL") || has(b"Wine builtin DLL"),
    ))
}

/// Real PE proxies next to the exe (§3.5): a name in [`PROXY_DLLS`], not Wine's placeholder,
/// built for the exe's machine.
fn proxies(dir: &Path, entries: &[(String, bool)], machine: u16) -> Vec<String> {
    let mut v: Vec<String> = entries
        .iter()
        .filter(|(_, d)| !d)
        .filter_map(|(n, _)| {
            let stem = n.strip_suffix(".dll")?;
            PROXY_DLLS.contains(&stem).then_some(stem)
        })
        .filter(|stem| {
            // the listing is lower case; find the real name on a case-sensitive volume
            let p = dir.join(format!("{stem}.dll"));
            let p = if open_nofollow(&p).is_some() {
                p
            } else {
                match std::fs::read_dir(dir).ok().and_then(|rd| {
                    rd.take(MAX_LIST).filter_map(Result::ok).find(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&format!("{stem}.dll"))
                    })
                }) {
                    Some(e) => e.path(),
                    None => return false,
                }
            };
            matches!(pe_machine(&p), Some((m, false)) if m == machine && machine != 0)
        })
        .map(str::to_string)
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The version strings of a program over [`HASH_MAX`], whose resource section lies past the head
/// read (Blender 5.2.3's blender.exe is 108 MiB with its .rsrc at 107 MiB): [`crate::inspect`] of
/// a copy holding only its headers and resource section, both read with bounded reads.
fn late_resources(f: &std::fs::File) -> Option<crate::Facts> {
    use std::os::unix::fs::FileExt;
    let len = f.metadata().ok()?.len();
    let read = |off: u64, n: u64| -> Option<Vec<u8>> {
        let mut v = vec![0u8; usize::try_from(n).ok()?];
        f.read_exact_at(&mut v, off).ok()?;
        Some(v)
    };
    let lim = vmmate_pe::resource::ReadLimits {
        head: 64 << 10,
        rsrc: RSRC_MAX,
        tables: RSRC_TABLES,
    };
    let pe = vmmate_pe::resource::compact_resources(len, lim, read)?;
    Some(crate::inspect(&pe))
}

/// Gather the facts about the program at `exe` (a host path). `None`: not a readable file.
/// One bounded read: the whole file up to [`HASH_MAX`] (then hashed from memory), else its
/// first [`HASH_MAX`] bytes and no hash, plus its resource section ([`late_resources`]) when
/// the head shows no version.
pub fn gather(exe: &Path) -> Option<ExeFacts> {
    use std::io::Read;
    let f = open_nofollow(exe)?;
    let mut head = vec![];
    (&f).take(HASH_MAX + 1).read_to_end(&mut head).ok()?;
    let whole = head.len() as u64 <= HASH_MAX;
    head.truncate(HASH_MAX as usize);
    let mut i = crate::inspect(&head);
    if !whole
        && i.file_version.is_none()
        && i.product_version.is_none()
        && let Some(r) = late_resources(&f)
    {
        i.product_name = i.product_name.or(r.product_name);
        i.company_name = i.company_name.or(r.company_name);
        i.file_version = r.file_version;
        i.product_version = r.product_version;
    }
    let name = exe.file_name()?.to_string_lossy().to_lowercase();
    let machine_raw = head
        .get(0x3c..0x40)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
        .and_then(|l| head.get(l..l.checked_add(6)?))
        .filter(|h| h.starts_with(b"PE\0\0"))
        .map(|h| u16::from_le_bytes([h[4], h[5]]))
        .unwrap_or(0);
    let dir = exe.parent().map(Path::to_path_buf);
    let entries = dir.as_deref().map(list).unwrap_or_default();
    let sha256 = whole.then(|| {
        use vmmate_crypto::hash::{Alg, Hasher};
        let mut h = Hasher::new(Alg::Sha256);
        h.update(&head);
        let d = h.finish();
        d[..32]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    });
    Some(ExeFacts {
        engine_family: engine_family(&name, &entries, dir.as_deref()),
        steam_appid: dir.as_deref().and_then(steam_appid),
        gog_id: gog_id(&entries),
        epic: dir.as_deref().and_then(epic),
        proxies: dir
            .as_deref()
            .map(|d| proxies(d, &entries, machine_raw))
            .unwrap_or_default(),
        exe: name,
        machine: i.machine,
        machine_raw,
        product: i.product_name,
        company: i.company_name,
        file_version: i.file_version.or(i.product_version),
        dotnet: i.dotnet,
        graphics: i.graphics,
        sha256,
        dir,
    })
}

/// [`gather`]'s facts that need no read of the program file: its name and what its folder
/// shows (engine family, store ids, `dir` for `dir_has`). For a program no title profile
/// names, where only profiles without an exe name can match and none of them needs the file
/// (`Db::title_needs_file`). `None` unless `exe` is a regular file (no link).
pub fn without_file(exe: &Path) -> Option<ExeFacts> {
    if !std::fs::symlink_metadata(exe).is_ok_and(|m| m.file_type().is_file()) {
        return None;
    }
    let name = exe.file_name()?.to_string_lossy().to_lowercase();
    let dir = exe.parent().map(Path::to_path_buf);
    let entries = dir.as_deref().map(list).unwrap_or_default();
    Some(ExeFacts {
        engine_family: engine_family(&name, &entries, dir.as_deref()),
        steam_appid: dir.as_deref().and_then(steam_appid),
        gog_id: gog_id(&entries),
        epic: dir.as_deref().and_then(epic),
        exe: name,
        dir,
        ..ExeFacts::default()
    })
}

/// The exe's (size, mtime), its folder's mtime (a file dropped next to the exe: a mod
/// loader's proxy, steam_appid.txt) and a hash of the marker files' and folders' stamps that an
/// in-place edit changes without touching the folder (steam_appid.txt, .egstore, the Unreal
/// root's Engine folder two levels above <Game>).
type Stamp = (u64, i64, i64, i64, i64, u64);

fn stamp(p: &Path) -> Option<Stamp> {
    use std::hash::{Hash, Hasher};
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(p).ok()?;
    let d = p.parent().and_then(|d| std::fs::symlink_metadata(d).ok());
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(dir) = p.parent() {
        let mut marks = vec![dir.join("steam_appid.txt"), dir.join(".egstore")];
        if let Some(root) = dir.parent().and_then(Path::parent).and_then(Path::parent) {
            marks.push(root.join("Engine"));
        }
        for f in marks {
            std::fs::symlink_metadata(&f)
                .ok()
                .map(|m| (m.len(), m.mtime(), m.mtime_nsec()))
                .hash(&mut h);
        }
    }
    m.is_file().then(|| {
        (
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            d.as_ref().map_or(0, MetadataExt::mtime),
            d.as_ref().map_or(0, MetadataExt::mtime_nsec),
            h.finish(),
        )
    })
}

type Cache = HashMap<PathBuf, (Stamp, Arc<ExeFacts>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

/// [`gather`], cached by the exe's path, size and mtime and its folder's mtime.
pub fn cached(exe: &Path) -> Option<Arc<ExeFacts>> {
    let st = stamp(exe)?;
    if let Ok(g) = CACHE.lock()
        && let Some((s, f)) = g.as_ref().and_then(|m| m.get(exe))
        && *s == st
    {
        return Some(Arc::clone(f));
    }
    let f = Arc::new(gather(exe)?);
    if let Ok(mut g) = CACHE.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= MAX_CACHE {
            m.clear();
        }
        m.insert(exe.to_path_buf(), (st, Arc::clone(&f)));
    }
    Some(f)
}

/// Drop the cached facts (after an install changed the folder).
pub fn forget() {
    if let Ok(mut g) = CACHE.lock() {
        *g = None;
    }
}

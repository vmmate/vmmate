//! `vmmate apps install <file>`: any Windows app from the file a person picked
//! (v1 serves the general public). The status-bar app's "Install Windows
//! App…" runs it and reads its JSON lines; a person can run it in a terminal too.
//!
//! - An environment is created from the default Windows base.
//! - The picked file is copied in (`install`: the person's own file, read once by the
//!   controller; nothing else of the Mac is shared).
//! - An installer (`.msi`, or an `.exe` that carries an installer's marks: NSIS, Inno Setup,
//!   InstallShield, WiX Burn, a 7-Zip SFX, or "setup"/"install" in its name) runs with its
//!   windows on the Mac (`display: desktop`). The person answers its pages; vmmate never
//!   clicks anything in it. When it has ended, the environment is stopped (the registry is
//!   saved), unless a program it installed is open already ("Launch now" on its last page): that
//!   one keeps running. Then the installed programs are found:
//!   1. new Start-menu and desktop shortcuts to an `.exe` (uninstallers, read-me files and
//!      web links left out);
//!   2. else new uninstall registry entries (`DisplayIcon`, else the main `.exe` in
//!      `InstallLocation`).
//! - Any other `.exe` is the app itself, as it is ("plain program").
//!
//! Each program's icon (its first icon group, `vmmate_pe::resource`) is written to
//! `<home>/apps/icons/<env>-<n>.ico`. A program that ships a kernel anti-cheat (Easy Anti-Cheat,
//! BattlEye, Vanguard, ...: `apps::anticheat`) is kept but carries `"anticheat": <name>` and
//! `"supported": false`. Progress is JSON lines `{"step": ...}`:
//! `environment`, `copying`, `installer_open`, `finding`, `icons` (launcher icons, at most
//! `LAUNCHER_ICNS_MAX` within `LAUNCHER_ICNS_BUDGET`); then `{"result": {"env", "kind",
//! "apps": [{"name", "exe", "icon"}]}}` or `{"error": {"kind", "message"}}` with kinds
//! `not_supported` (not an .exe or .msi), `nothing_installed`, `installer_failed`,
//! `cancelled`, `not_found` (no base) or a controller error kind.
//!
//! Once the installer has installed something (a new shortcut or uninstall entry), or a program
//! that wants administrator rights was started, no cancel, time limit or error destroys the
//! environment: the person may be using the app already ("Launch now" on an installer's last
//! page). It is kept, recorded and returned as the result. Else every failure destroys the
//! environment. SIGTERM cancels.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::recipe::Cancel;
use crate::setup::{Failure, Tools};

type Res<T> = std::result::Result<T, Failure>;

/// The tool calls an install makes.
pub trait AppTools: Sync {
    fn call(&self, tool: &str, args: Value) -> Res<Value>;
    /// Whether what a call started keeps running once this process has ended.
    fn outlives_us(&self) -> bool {
        true
    }
}

impl<T: Tools + ?Sized> AppTools for T {
    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        Tools::call(self, tool, args).map_err(Failure::from)
    }
}

/// The CLI's tools: through the resident controller, so the new environment, its installer and
/// later its app belong to the controller the status-bar app, launchers and agents use (input
/// into the installer goes through it too); else in-process.
pub(crate) struct Forwarding<'a> {
    rt: &'a crate::runtime::Runtime,
    home: PathBuf,
    /// A call ran in this process: its programs end with it.
    in_process: AtomicBool,
}

impl<'a> Forwarding<'a> {
    pub(crate) fn new(rt: &'a crate::runtime::Runtime, home: PathBuf) -> Self {
        Forwarding {
            rt,
            home,
            in_process: AtomicBool::new(false),
        }
    }
}

impl AppTools for Forwarding<'_> {
    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        match crate::ctl::call_value(&self.home, tool, &args) {
            Some(r) => r.map_err(|(kind, message)| Failure::new(&kind, message)),
            None => {
                self.in_process.store(true, Ordering::SeqCst);
                Tools::call(self.rt, tool, args).map_err(Failure::from)
            }
        }
    }

    fn outlives_us(&self) -> bool {
        !self.in_process.load(Ordering::SeqCst)
    }
}

/// What the picked file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A Windows Installer package: `msiexec /i`.
    Msi,
    /// An installer program.
    Installer,
    /// A program that is the app itself.
    Program,
    /// A program that asks for administrator rights and has no other installer mark: run as an
    /// installer; if it installs nothing, it is the app itself.
    MaybeInstaller,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Msi => "msi",
            Kind::Installer | Kind::MaybeInstaller => "installer",
            Kind::Program => "program",
        }
    }
}

/// Byte marks of installer programs (in the first 8 MiB: stubs, manifests, section names).
const INSTALLER_MARKS: &[&[u8]] = &[
    b"Nullsoft.NSIS",
    b"NullsoftInst",
    b"Inno Setup",
    b"InstallShield",
    b".wixburn",
    b"WiseMain",
    b"Setup Factory",
    b";!@Install@!UTF-8!",
    b"7zS.sfx",
    b"InstallAware",
    b"Smart Install Maker",
];
const SCAN: usize = 8 << 20;

/// The text between `open` and `close` after each `open` in `scan` (manifest fields), lowercase.
fn fields(scan: &[u8], open: &[u8], close: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = 0;
    while out.len() < 8
        && let Some(p) = scan[from..].windows(open.len()).position(|w| w == open)
    {
        let start = from + p + open.len();
        let tail = &scan[start..scan.len().min(start + 256)];
        let len = tail
            .windows(close.len())
            .position(|w| w == close)
            .unwrap_or(0);
        out.push(String::from_utf8_lossy(&tail[..len]).to_ascii_lowercase());
        from = start;
    }
    out
}

/// The application manifest names the program an installer ("7-Zip Installer",
/// `name="….7zipInstall"`, "… Setup").
fn manifest_says_installer(scan: &[u8]) -> bool {
    fields(scan, b"<description>", b"</description>")
        .into_iter()
        .chain(fields(scan, b"<assemblyIdentity", b">"))
        .any(|f| f.contains("install") || f.contains("setup"))
}

/// Classify the picked file from its name and first bytes. Err: not something vmmate runs.
pub fn classify(name: &str, head: &[u8]) -> std::result::Result<Kind, String> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".msi") || head.starts_with(&[0xd0, 0xcf, 0x11, 0xe0]) {
        return Ok(Kind::Msi);
    }
    if !head.starts_with(b"MZ") {
        return Err(if lower.ends_with(".zip") {
            "This is a .zip archive. Double-click it in the Finder first, then choose the app's .exe file in the new folder."
                .into()
        } else {
            "This isn't a Windows program. Choose an installer or an app (.exe or .msi).".into()
        });
    }
    let scan = &head[..head.len().min(SCAN)];
    let marked = INSTALLER_MARKS
        .iter()
        .any(|m| scan.windows(m.len()).any(|w| w == *m));
    let stem = lower.trim_end_matches(".exe");
    if marked
        || ["setup", "install"].iter().any(|w| stem.contains(w))
        || manifest_says_installer(scan)
    {
        Ok(Kind::Installer)
    } else if scan
        .windows(b"requireAdministrator".len())
        .any(|w| w == b"requireAdministrator")
    {
        Ok(Kind::MaybeInstaller)
    } else {
        Ok(Kind::Program)
    }
}

/// A shortcut's target, from its LinkInfo (local path) or its relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    /// `C:\…` path of what it opens (when known).
    pub target: Option<String>,
    pub relative: Option<String>,
    /// Its command-line arguments (COMMAND_LINE_ARGUMENTS).
    pub arguments: Option<String>,
    /// Where its icon is (ICON_LOCATION: an `.ico`, or a PE with [`Shortcut::icon_index`]).
    pub icon_location: Option<String>,
    /// The icon's index in [`Shortcut::icon_location`] (the header's IconIndex).
    pub icon_index: i32,
}

const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

fn u16_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?) as usize)
}
fn u32_at(b: &[u8], o: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?) as usize)
}

fn cstr8(b: &[u8], o: usize) -> Option<String> {
    let s = b.get(o..)?;
    let end = s.iter().position(|&c| c == 0)?;
    Some(s[..end].iter().map(|&c| c as char).collect())
}

fn cstr16(b: &[u8], o: usize) -> Option<String> {
    let s = b.get(o..)?;
    let units: Vec<u16> = s
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// Parse a Shell Link (`.lnk`, MS-SHLLINK). None when it isn't one.
pub fn parse_lnk(b: &[u8]) -> Option<Shortcut> {
    if u32_at(b, 0)? != 0x4c || b.get(4..20)? != LNK_CLSID {
        return None;
    }
    let flags = u32_at(b, 0x14)?;
    let mut off = 0x4c;
    if flags & 0x1 != 0 {
        off += 2 + u16_at(b, off)?;
    }
    let mut target = None;
    if flags & 0x2 != 0 {
        let li = off;
        let size = u32_at(b, li)?;
        let header = u32_at(b, li + 4)?;
        let li_flags = u32_at(b, li + 8)?;
        if li_flags & 1 != 0 {
            let (base, suffix) = if header >= 0x24 {
                (
                    cstr16(b, li + u32_at(b, li + 28)?),
                    cstr16(b, li + u32_at(b, li + 32)?),
                )
            } else {
                (
                    cstr8(b, li + u32_at(b, li + 16)?),
                    cstr8(b, li + u32_at(b, li + 24)?),
                )
            };
            if let Some(base) = base.filter(|s| !s.is_empty()) {
                let suffix = suffix.unwrap_or_default();
                target = Some(if suffix.is_empty() || base.ends_with('\\') {
                    format!("{base}{suffix}")
                } else {
                    format!("{base}\\{suffix}")
                });
            }
        }
        off = li.checked_add(size)?;
    }
    let unicode = flags & 0x80 != 0;
    let mut strings = Vec::new();
    for bit in [0x4, 0x8, 0x10, 0x20, 0x40] {
        if flags & bit == 0 {
            strings.push(None);
            continue;
        }
        let n = u16_at(b, off)?;
        off += 2;
        let bytes = if unicode { n * 2 } else { n };
        let raw = b.get(off..off + bytes)?;
        off += bytes;
        strings.push(Some(if unicode {
            let u: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&u)
        } else {
            raw.iter().map(|&c| c as char).collect()
        }));
    }
    Some(Shortcut {
        target,
        relative: strings.get(1).cloned().flatten(),
        arguments: strings.get(3).cloned().flatten(),
        icon_location: strings.get(4).cloned().flatten().filter(|s| !s.is_empty()),
        icon_index: i32::from_le_bytes(b.get(0x38..0x3c)?.try_into().ok()?),
    })
}

/// Resolve a shortcut's relative path against the folder (`C:\…`) the shortcut is in.
pub fn resolve_relative(lnk_dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = lnk_dir.split('\\').filter(|p| !p.is_empty()).collect();
    for p in rel.split(['\\', '/']) {
        match p {
            "" | "." => {}
            ".." => {
                if parts.len() <= 1 {
                    return None;
                }
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("\\"))
}

/// An uninstall registry entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Uninstall {
    pub key: String,
    pub name: Option<String>,
    pub icon: Option<String>,
    pub location: Option<String>,
}

/// Unescape a Wine registry string value (`"…"` with `\\`, `\"`, `\n`, `\t`, `\xHHHH`).
pub(crate) fn reg_string(v: &str) -> Option<String> {
    let v = v.strip_prefix("str(2):").unwrap_or(v);
    let inner = v.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut it = inner.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next()? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '0' => out.push('\0'),
            'x' => {
                let mut h = String::new();
                while h.len() < 4 && it.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                    h.push(it.next()?);
                }
                out.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?)?);
            }
            o => out.push(o),
        }
    }
    Some(out)
}

/// The uninstall entries of a Wine hive text (`system.reg` or `user.reg`).
pub fn uninstall_entries(hive: &str) -> Vec<Uninstall> {
    const KEYS: [&str; 2] = [
        "software\\\\microsoft\\\\windows\\\\currentversion\\\\uninstall\\\\",
        "software\\\\wow6432node\\\\microsoft\\\\windows\\\\currentversion\\\\uninstall\\\\",
    ];
    let mut out = Vec::new();
    let mut cur: Option<Uninstall> = None;
    for line in hive.lines() {
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(u) = cur.take() {
                out.push(u);
            }
            let Some(end) = rest.find(']') else { continue };
            let key = &rest[..end];
            let lower = key.to_ascii_lowercase();
            if let Some(k) = KEYS.iter().find(|k| lower.starts_with(*k)) {
                let sub = &key[k.len()..];
                if !sub.is_empty() && !sub.contains("\\\\") {
                    cur = Some(Uninstall {
                        key: key.replace("\\\\", "\\"),
                        ..Uninstall::default()
                    });
                }
            }
            continue;
        }
        let Some(u) = cur.as_mut() else { continue };
        let Some((name, val)) = line.split_once("\"=") else {
            continue;
        };
        let name = name.trim_start_matches('"').to_ascii_lowercase();
        let val = reg_string(val.trim());
        match name.as_str() {
            "displayname" => u.name = val,
            "displayicon" => u.icon = val,
            "installlocation" => u.location = val,
            _ => {}
        }
    }
    out.extend(cur);
    out
}

/// What an installed program shows as: name and `C:\` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub exe: String,
}

/// Shortcut names and targets that are not the app.
fn not_an_app(name: &str, exe: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let file = exe.rsplit('\\').next().unwrap_or(exe).to_ascii_lowercase();
    const WORDS: &[&str] = &[
        "uninstall",
        "uninst",
        "remove ",
        "readme",
        "read me",
        "help",
        "manual",
        "documentation",
        "license",
        "licence",
        "changelog",
        "release notes",
        "what's new",
        "whatsnew",
        "website",
        "web site",
        "homepage",
        "faq",
    ];
    WORDS.iter().any(|w| n.contains(w))
        || file.starts_with("unins")
        || file.starts_with("uninst")
        || !file.ends_with(".exe")
}

/// The shortcut files of an environment's Start menus and desktops: `C:\` path → bytes.
const SHORTCUT_ROOTS: &[&str] = &[
    "ProgramData/Microsoft/Windows/Start Menu",
    "users/Public/Desktop",
];
const USER_ROOTS: &[&str] = &["AppData/Roaming/Microsoft/Windows/Start Menu", "Desktop"];
const MAX_SHORTCUTS: usize = 2000;
/// Folders a shortcut walk opens at most (a guest can make millions).
const MAX_FOLDERS: usize = 1000;
/// Names read from one guest folder at most.
const MAX_NAMES: usize = 4096;

/// What a name in an open guest folder is, without following a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Dir,
    File(u64),
    Other,
}

fn entry_at(dir: &std::os::fd::OwnedFd, name: &std::ffi::CStr) -> Entry {
    use std::os::fd::AsRawFd;
    // SAFETY: zeroed stat is a valid out-buffer; dir is open and name NUL-terminated.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above; AT_SYMLINK_NOFOLLOW: a link is reported as a link, never followed.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Entry::Other;
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR => Entry::Dir,
        libc::S_IFREG if st.st_nlink == 1 => Entry::File(st.st_size as u64),
        _ => Entry::Other,
    }
}

/// The UTF-8 names of an open guest folder (at most [`MAX_NAMES`]); others are skipped (a
/// `C:\` path could not name them).
fn names_at(dir: &std::os::fd::OwnedFd, shown: &Path) -> Vec<(std::ffi::CString, String)> {
    crate::guestfs::list_at_max(dir, shown, MAX_NAMES)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| {
            let s = c.to_str().ok()?.to_string();
            Some((c, s))
        })
        .collect()
}

/// Every `.lnk` below the Start menus and desktops of `env_dir`, by `C:\` path. Each folder is
/// opened relative to its parent without following a link (`guestfs`), so a link the guest
/// planted never takes the walk outside the environment; folders and hits are both capped.
pub fn shortcuts(env_dir: &Path) -> BTreeSet<String> {
    let c = env_dir.join("drive_c");
    let mut roots: Vec<(PathBuf, String)> = SHORTCUT_ROOTS
        .iter()
        .map(|r| (c.join(r), format!("C:\\{}", r.replace('/', "\\"))))
        .collect();
    let users = c.join("users");
    if let Ok(fd) = crate::guestfs::open_dir(env_dir, &users) {
        for (cname, u) in names_at(&fd, &users).into_iter().take(64) {
            if entry_at(&fd, &cname) != Entry::Dir {
                continue;
            }
            for r in USER_ROOTS {
                roots.push((
                    users.join(&u).join(r),
                    format!("C:\\users\\{u}\\{}", r.replace('/', "\\")),
                ));
            }
        }
    }
    let mut out = BTreeSet::new();
    let mut folders = 0;
    for (dir, dos) in roots {
        if let Ok(fd) = crate::guestfs::open_dir(env_dir, &dir) {
            walk(&fd, &dir, &dos, 0, &mut folders, &mut out);
        }
    }
    out
}

fn walk(
    fd: &std::os::fd::OwnedFd,
    shown: &Path,
    dos: &str,
    depth: usize,
    folders: &mut usize,
    out: &mut BTreeSet<String>,
) {
    if depth > 5 || out.len() >= MAX_SHORTCUTS || *folders >= MAX_FOLDERS {
        return;
    }
    *folders += 1;
    for (cname, name) in names_at(fd, shown) {
        if out.len() >= MAX_SHORTCUTS {
            return;
        }
        match entry_at(fd, &cname) {
            Entry::Dir => {
                let os = std::ffi::OsStr::new(&name);
                if let Ok(Some(sub)) = crate::guestfs::open_sub(fd, os, shown) {
                    let sub_shown = shown.join(&name);
                    walk(
                        &sub,
                        &sub_shown,
                        &format!("{dos}\\{name}"),
                        depth + 1,
                        folders,
                        out,
                    );
                }
            }
            Entry::File(_) if name.to_ascii_lowercase().ends_with(".lnk") => {
                out.insert(format!("{dos}\\{name}"));
            }
            _ => {}
        }
    }
}

fn host(env_dir: &Path, dos: &str) -> Option<PathBuf> {
    crate::engine::dos_to_host(env_dir, dos).ok()
}

/// Going through no link on the way: a shortcut is the guest's, and its target can name a folder
/// the guest linked out of the environment (a look into `~/Documents` makes macOS ask the person).
/// A shortcut into a permission grant's folder therefore lists no app.
fn is_file(env_dir: &Path, dos: &str) -> bool {
    host(env_dir, dos).is_some_and(|p| {
        crate::env::no_symlinks_in_parents(env_dir, &p).is_ok()
            && std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file())
    })
}

fn lnk_stem(dos: &str) -> String {
    let f = dos.rsplit('\\').next().unwrap_or(dos);
    f.get(..f.len().saturating_sub(4)).unwrap_or(f).to_string()
}

/// The programs new shortcuts open, in the order of the shortcuts' paths without ".lnk": an app
/// comes before those whose names go on from its own ("Firefox", "Firefox Private Browsing").
pub fn from_shortcuts(env_dir: &Path, new: &BTreeSet<String>) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::new();
    let mut links: Vec<&String> = new.iter().collect();
    links.sort_by_key(|l| l.get(..l.len().saturating_sub(4)));
    for lnk in links {
        let Some(p) = host(env_dir, lnk) else {
            continue;
        };
        let Ok(bytes) = crate::guestfs::read_capped_one_link(env_dir, &p, 1 << 20) else {
            continue;
        };
        let Some(s) = parse_lnk(&bytes) else { continue };
        let dir = lnk.rsplit_once('\\').map(|x| x.0).unwrap_or("C:");
        let exe = s
            .target
            .filter(|t| t.len() > 3 && t.get(..3).is_some_and(|d| d.eq_ignore_ascii_case("c:\\")))
            .or_else(|| s.relative.and_then(|r| resolve_relative(dir, &r)));
        let Some(exe) = exe else { continue };
        let name = lnk_stem(lnk);
        let exe = squirrel_app(env_dir, &exe, s.arguments.as_deref(), &name).unwrap_or(exe);
        if not_an_app(&name, &exe) || !is_file(env_dir, &exe) {
            continue;
        }
        if out.iter().any(|f| f.exe.eq_ignore_ascii_case(&exe)) {
            continue;
        }
        out.push(Found { name, exe });
    }
    out
}

/// The programs of new uninstall entries.
pub fn from_uninstall(env_dir: &Path, new: &[Uninstall]) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::new();
    for u in new {
        let name = u
            .name
            .clone()
            .unwrap_or_else(|| u.key.rsplit('\\').next().unwrap_or("").to_string());
        let icon = u.icon.as_deref().map(|i| {
            let i = i.trim().trim_matches('"');
            // "C:\…\app.exe,0"
            match i.rsplit_once(',') {
                Some((p, n)) if n.trim().parse::<i32>().is_ok() => p.trim_matches('"').to_string(),
                _ => i.to_string(),
            }
        });
        let exe = icon
            .filter(|i| !not_an_app(&name, i) && is_file(env_dir, i))
            .or_else(|| main_exe(env_dir, u.location.as_deref()?, &name))
            .map(|e| squirrel_app(env_dir, &e, None, &name).unwrap_or(e));
        if let Some(exe) = exe
            && !out.iter().any(|f| f.exe.eq_ignore_ascii_case(&exe))
        {
            out.push(Found { name, exe });
        }
    }
    out
}

/// The program a Squirrel.Windows launcher starts (Slack, Discord, Teams classic, many Electron
/// apps): their shortcuts and uninstall entries name `<root>\\Update.exe --processStart
/// "App.exe"`, which runs `App.exe` from the newest `<root>\\app-<version>` folder. The app
/// itself is returned, so a launch starts it directly: the controller never launches an update
/// tool (`DENY_EXE_SUBSTRINGS`), and the switches it adds for the program (`chromium_args`)
/// reach the app instead of a launcher that would drop them. None for any other program, a
/// root without an `app-*` folder, or a `--processStart` name that is not a plain `.exe` in it.
/// Without `--processStart` (an uninstall entry) the folder's main exe is taken.
fn squirrel_app(env_dir: &Path, exe: &str, args: Option<&str>, name: &str) -> Option<String> {
    let (root, file) = exe.rsplit_once('\\')?;
    if !file.eq_ignore_ascii_case("update.exe") {
        return None;
    }
    let dir = host(env_dir, root)?;
    let fd = crate::guestfs::open_dir(env_dir, &dir).ok()?;
    let newest = names_at(&fd, &dir)
        .into_iter()
        .filter(|(c, _)| matches!(entry_at(&fd, c), Entry::Dir))
        .filter_map(|(_, f)| {
            let v = squirrel_version(f.get(..4)?.eq_ignore_ascii_case("app-").then(|| &f[4..])?)?;
            Some((v, f))
        })
        .max()?
        .1;
    let app_dir = format!("{root}\\{newest}");
    // a launcher that names its program starts that one (a bad name: none)
    match args.filter(|a| a.to_ascii_lowercase().contains("--processstart")) {
        Some(a) => {
            let app_exe = format!("{app_dir}\\{}", process_start(a)?);
            is_file(env_dir, &app_exe).then_some(app_exe)
        }
        None => main_exe(env_dir, &app_dir, name),
    }
}

/// A Squirrel `app-<version>` folder's version (`1.2.3`, `4.41.105-beta1`): its numeric parts
/// for ordering, as Squirrel picks the newest.
fn squirrel_version(v: &str) -> Option<Vec<u64>> {
    let core = v.split(['-', '+']).next()?;
    core.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

/// The program named by `--processStart` / `--processStartAndWait` (`X`, `=X` or `"X"`) in a
/// Squirrel launcher's arguments: a plain `.exe` file name only.
fn process_start(args: &str) -> Option<String> {
    let mut words = split_args(args).into_iter();
    while let Some(w) = words.next() {
        let low = w.to_ascii_lowercase();
        let Some(rest) = ["--processstartandwait", "--processstart"]
            .iter()
            .find_map(|k| low.strip_prefix(k).map(|r| r.len()))
        else {
            continue;
        };
        let value = if rest == 0 {
            words.next()?
        } else {
            w[w.len() - rest..].strip_prefix('=')?.to_string()
        };
        let ok = value.to_ascii_lowercase().ends_with(".exe")
            && !value.contains(['\\', '/', ':'])
            && value != ".."
            && !value.starts_with('.');
        return ok.then_some(value);
    }
    None
}

/// Split a Windows command line into words: whitespace separates, `"` groups (no escapes:
/// Squirrel's launcher arguments carry none).
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The `.exe` in an install folder that looks most like the app: one whose name the app's
/// name contains, else the largest.
fn main_exe(env_dir: &Path, location: &str, name: &str) -> Option<String> {
    let loc = location.trim().trim_end_matches('\\');
    let dir = host(env_dir, loc)?;
    // Opened without following a link, as the shortcut walk.
    let fd = crate::guestfs::open_dir(env_dir, &dir).ok()?;
    let lname = name.to_ascii_lowercase().replace(' ', "");
    let mut best: Option<(bool, u64, String)> = None;
    for (cname, f) in names_at(&fd, &dir) {
        let Entry::File(len) = entry_at(&fd, &cname) else {
            continue;
        };
        let dos = format!("{loc}\\{f}");
        if not_an_app(name, &dos) {
            continue;
        }
        let stem = f[..f.len() - 4].to_ascii_lowercase();
        let named = !stem.is_empty() && lname.contains(&stem);
        let cand = (named, len, dos);
        if best.as_ref().is_none_or(|b| (cand.0, cand.1) > (b.0, b.1)) {
            best = Some(cand);
        }
    }
    best.map(|b| b.2)
}

/// A plain program's name: its ProductName when short, else its file name without `.exe`.
pub fn program_name(file: &str, product: Option<&str>) -> String {
    match product.map(str::trim) {
        Some(p) if !p.is_empty() && p.chars().count() <= 32 => p.to_string(),
        _ => file
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(file)
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE")
            .to_string(),
    }
}

/// Bytes of a PE's headers read (the section table is in them).
const PE_HEAD: u64 = 64 << 10;
/// Bytes of a resource section read at most (icons and version blocks are a few MiB at most).
const PE_RSRC: u64 = 32 << 20;

/// What vmmate shows of a program: its ProductName and its icon (`.ico` bytes).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub product: Option<String>,
    pub ico: Option<Vec<u8>>,
}

/// Read a program in the environment once, bounded: its headers and its resource section only
/// (a guest file of any size costs at most [`PE_HEAD`] + [`PE_RSRC`]), opened without following
/// a link and only when it has one name ([`crate::guestfs`]).
pub fn pe_info(env_dir: &Path, exe: &str) -> PeInfo {
    let Some(bytes) = host(env_dir, exe).and_then(|p| read_pe_resources(env_dir, &p)) else {
        return PeInfo::default();
    };
    let Ok(pe) = vmmate_pe::Pe::parse(&bytes) else {
        return PeInfo::default();
    };
    PeInfo {
        product: vmmate_pe::resource::version_string(&pe, "ProductName"),
        ico: vmmate_pe::resource::icon_ico(&pe),
    }
}

/// The `.ico` bytes of a PE in the environment: its icon group `index` ([`vmmate_pe::resource::icon_ico_at`]), or with None the first one.
fn pe_ico(env_dir: &Path, dos: &str, index: Option<i32>) -> Option<Vec<u8>> {
    let bytes = read_pe_resources(env_dir, &host(env_dir, dos)?)?;
    let pe = vmmate_pe::Pe::parse(&bytes).ok()?;
    match index {
        Some(i) => vmmate_pe::resource::icon_ico_at(&pe, i),
        None => vmmate_pe::resource::icon_ico(&pe),
    }
}

/// Largest `.ico` file a shortcut's IconLocation may name (the Dock renderer's own cap).
const ICO_FILE_MAX: u64 = 8 << 20;
/// Language folders next to a program looked at for its `.mui`.
const MUI_LANGS_MAX: usize = 32;

/// Whether an `.ico` gives the Dock at least one image (a group whose images all fail to
/// decode is no icon: the fallbacks are tried).
fn decodes(ico: &[u8]) -> bool {
    !crate::present::icon_images(ico).is_empty()
}

/// A program's own icon (its first icon group that decodes), read at launch: headers and
/// resources only.
pub fn own_ico(env_dir: &Path, exe: &str) -> Option<Vec<u8>> {
    pe_info(env_dir, exe).ico.filter(|i| decodes(i))
}

/// A program's icon for the Dock: [`own_ico`], else [`fallback_ico`].
pub fn program_ico(env_dir: &Path, exe: &str) -> Option<Vec<u8>> {
    own_ico(env_dir, exe).or_else(|| fallback_ico(env_dir, exe))
}

/// Whether a folder name is a Windows language tag (`en-US`, `zh-Hans`, `sr-Latn-RS`): a
/// 2-3 letter language, then 2-4 character subtags; never `bin` or `x64`.
fn is_lang_tag(name: &str) -> bool {
    let mut parts = name.split('-');
    let lang = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    (2..=3).contains(&lang.len())
        && lang.chars().all(|c| c.is_ascii_alphabetic())
        && !rest.is_empty()
        && rest.len() <= 2
        && rest
            .iter()
            .all(|p| (2..=4).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// The icon of a program that has none of its own, from the first of: its MUI satellite
/// (`<dir>\\<lang>\\<file>.mui`, en-US first: some programs keep their resources there); the
/// IconLocation of a Start menu or desktop shortcut that opens it (an `.ico` file or a PE and
/// index). A folder walk: run off the launch path (`present::spawn_later_icon`). Every file is
/// read through [`crate::guestfs`] (no link followed) and capped; only an icon that decodes
/// counts. None: the presenter keeps drawing the program's initial.
pub fn fallback_ico(env_dir: &Path, exe: &str) -> Option<Vec<u8>> {
    let (dir, file) = exe.rsplit_once('\\')?;
    let mut langs = vec!["en-US".to_string()];
    if let Some(p) = host(env_dir, dir)
        && let Ok(fd) = crate::guestfs::open_dir(env_dir, &p)
    {
        for (_, name) in names_at(&fd, &p).into_iter().take(256) {
            if langs.len() < MUI_LANGS_MAX
                && is_lang_tag(&name)
                && !langs.iter().any(|l| l.eq_ignore_ascii_case(&name))
            {
                langs.push(name);
            }
        }
    }
    for l in &langs {
        if let Some(ico) = pe_ico(env_dir, &format!("{dir}\\{l}\\{file}.mui"), None)
            && decodes(&ico)
        {
            return Some(ico);
        }
    }
    shortcut_ico(env_dir, exe)
}

/// The icon a shortcut that opens `exe` names in its IconLocation.
fn shortcut_ico(env_dir: &Path, exe: &str) -> Option<Vec<u8>> {
    for lnk in shortcuts(env_dir) {
        let Some(p) = host(env_dir, &lnk) else {
            continue;
        };
        let Ok(bytes) = crate::guestfs::read_capped_one_link(env_dir, &p, 1 << 20) else {
            continue;
        };
        let Some(s) = parse_lnk(&bytes) else { continue };
        let dir = lnk.rsplit_once('\\').map(|x| x.0).unwrap_or("C:");
        let opens = s
            .target
            .clone()
            .or_else(|| s.relative.as_deref().and_then(|r| resolve_relative(dir, r)));
        if !opens.is_some_and(|t| t.eq_ignore_ascii_case(exe)) {
            continue;
        }
        let Some(loc) = s.icon_location.as_deref().and_then(expand_shell_vars) else {
            continue;
        };
        let ico = if loc.to_ascii_lowercase().ends_with(".ico") {
            host(env_dir, &loc)
                .and_then(|h| crate::guestfs::read_capped_one_link(env_dir, &h, ICO_FILE_MAX).ok())
        } else {
            pe_ico(env_dir, &loc, Some(s.icon_index))
        };
        if let Some(ico) = ico.filter(|i| decodes(i)) {
            return Some(ico);
        }
    }
    None
}

/// A shell path with the usual folder variables expanded (`%SystemRoot%\\…`,
/// `%ProgramFiles%\\…`); None for any other variable or a path that is not on C:.
pub fn expand_shell_vars(p: &str) -> Option<String> {
    let p = p.trim().trim_matches('"');
    let out = if let Some(rest) = p.strip_prefix('%') {
        let (var, tail) = rest.split_once('%')?;
        let base = match var.to_ascii_lowercase().as_str() {
            "systemroot" | "windir" => "C:\\windows",
            "programfiles" => "C:\\Program Files",
            "programfiles(x86)" => "C:\\Program Files (x86)",
            "systemdrive" => "C:",
            _ => return None,
        };
        format!("{base}{tail}")
    } else {
        p.to_string()
    };
    (out.len() > 3
        && out.get(..3).is_some_and(|d| d.eq_ignore_ascii_case("c:\\"))
        && !out.contains('%'))
    .then_some(out)
}

/// A compact copy of the PE at `path` that [`vmmate_pe::Pe::parse`] reads like the file: its
/// headers, then its resource section's raw bytes, with the section table rewritten so that only
/// the resource section has file bytes (at their new place). A section larger than [`PE_RSRC`]
/// is read in part: its directory tables and the icons, icon groups and version it lists
/// ([`vmmate_pe::resource::shown_leaves`]). None when it isn't a PE or has no resources.
pub fn read_pe_resources(env_dir: &Path, path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::{FileExt, MetadataExt};
    let f = crate::guestfs::open_file(env_dir, path).ok()?;
    let m = f.metadata().ok()?;
    if m.nlink() != 1 {
        return None;
    }
    let len = m.len();
    let read = |off: u64, n: u64| -> Option<Vec<u8>> {
        let mut v = vec![0u8; n as usize];
        f.read_exact_at(&mut v, off).ok()?;
        Some(v)
    };
    vmmate_pe::resource::compact_resources(
        len,
        vmmate_pe::resource::ReadLimits {
            head: PE_HEAD,
            rsrc: PE_RSRC,
            tables: PE_RSRC_TABLES,
        },
        read,
    )
}

/// The first bytes of a resource section too large to read whole ([`read_pe_resources`]): its
/// directory tables (a few KB in real programs; tables beyond them are not read).
const PE_RSRC_TABLES: u64 = 1 << 20;

/// Re-encode `ico` as vmmate's own 256 px PNG ([`icon`]) and write it to `out` (a temporary
/// file renamed in, in vmmate's own folder). Whether one was written.
pub fn write_icon_png(ico: &[u8], out: &Path) -> bool {
    write_icon_png_within(ico, out, &mut icon::Budget::default())
}

/// [`write_icon_png`] within an install's decode [`icon::Budget`].
pub fn write_icon_png_within(ico: &[u8], out: &Path, budget: &mut icon::Budget) -> bool {
    let Some(png) = icon::png_from_ico_within(ico, budget) else {
        return false;
    };
    let Some(d) = out.parent() else { return false };
    if std::fs::create_dir_all(d).is_err() {
        return false;
    }
    let tmp = d.join(format!(".icon-{}.png", crate::env::new_id()));
    let ok = std::fs::write(&tmp, png).is_ok() && std::fs::rename(&tmp, out).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
    ok
}

/// The launcher's app icon beside the PNG (`<env>-<n>.icns`): the Dock icon the presenter shows
/// (art mode unless `VMMATE_DOCK_ART=0`; light), a full squircle on Apple's grid, so macOS 26+ does
/// not shrink a bare Windows icon into its grey tile. The menu-bar app copies it as is (it never
/// decodes guest bytes). Best effort: without it the launcher wraps the PNG as before.
pub(crate) fn write_launcher_icns(home: &Path, ico: &[u8], out: &Path) {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    let r = crate::present::ProgramIcns {
        dark: false,
        art: crate::present::dock_art(),
    };
    let written = (|| -> Option<()> {
        let src = crate::present::icon_file(home, ico, &r)?;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&src)
            .ok()?;
        let m = f.metadata().ok()?;
        if !m.is_file() || m.len() > crate::present::ICON_FILE_MAX {
            return None;
        }
        let mut bytes = Vec::new();
        f.take(crate::present::ICON_FILE_MAX)
            .read_to_end(&mut bytes)
            .ok()?;
        let tmp = out
            .parent()?
            .join(format!(".icon-{}.icns", crate::env::new_id()));
        let ok = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
            .and_then(|mut t| t.write_all(&bytes))
            .is_ok()
            && std::fs::rename(&tmp, out).is_ok();
        if !ok {
            let _ = std::fs::remove_file(&tmp);
        }
        ok.then_some(())
    })();
    if written.is_none() {
        let _ = std::fs::remove_file(out);
    }
}

/// At most this many launcher icons are rendered at the end of an install or import, within
/// [`LAUNCHER_ICNS_BUDGET`] in all (an art render takes about a second); the rest get theirs at
/// their first present, and a launcher made before that wraps the PNG.
const LAUNCHER_ICNS_MAX: usize = 8;
const LAUNCHER_ICNS_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Remove environment `env`'s app icons (`<home>/apps/icons/<env>-<n>.png` and `.icns`, regular
/// files only) when the environment goes (backlog 177).
pub(crate) fn remove_icons(home: &Path, env: &str) {
    if env.is_empty() || !env.chars().all(|c| c.is_ascii_alphanumeric()) {
        return;
    }
    let dir = home.join("apps").join("icons");
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let prefix = format!("{env}-");
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let p = e.path();
        let ours = e.file_name().to_str().is_some_and(|n| {
            n.strip_prefix(&prefix)
                .and_then(|r| r.strip_suffix(".png").or_else(|| r.strip_suffix(".icns")))
                .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        });
        if ours && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file()) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Options of `apps install`.
pub struct Options {
    pub file: PathBuf,
    pub base: String,
    pub home: PathBuf,
    /// Ask the controller's `install_silent` first (`VMMATE_INSTALLER_INTEL=1`, runtimes-auto).
    pub silent: bool,
    /// Copy the file's whole folder into the environment instead of only the file.
    pub folder: bool,
}

/// Options of `apps add-base`.
pub struct AddBaseOptions {
    pub base: String,
    pub home: PathBuf,
}

/// How long an installer may run without a window (a person may take any time in an open one).
const PERSON_LIMIT: Duration = if cfg!(test) {
    Duration::from_millis(700)
} else {
    Duration::from_secs(3600)
};
const POLL: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_millis(500)
};
/// The installer has ended and its windows have been gone this long: it is done.
const SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(60)
} else {
    Duration::from_secs(3)
};
/// No window this long while the installer still runs, and new shortcuts exist: done.
/// A failing look at the environment is retried this long.
const LINGER: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(30)
};
/// How often the wait writes down what is installed so far.
const RECORD_EVERY: Duration = if cfg!(test) {
    Duration::from_millis(40)
} else {
    Duration::from_secs(5)
};

/// Where `install` puts the picked file, lower-case: what runs from there is the installer.
const PICKED_DIR: &str = "c:\\vmmate\\install\\";

/// An installer that runs in the new environment, and what was there before it.
struct Installer {
    home: PathBuf,
    dir: PathBuf,
    kind: Kind,
    /// The picked file's name.
    name: String,
    /// What started it (`C:\` path).
    exe: String,
    shortcuts: BTreeSet<String>,
    /// Uninstall keys that were there before it ran.
    entries: BTreeSet<String>,
    /// The call that started it has returned.
    started: AtomicBool,
    /// It was started and is running, or handed over to what it left running.
    launched: AtomicBool,
    /// What the wait found installed last.
    seen: Mutex<Vec<Found>>,
}

impl Installer {
    /// What must be kept: what is installed, or the program itself when the picked file may be
    /// the app (`MaybeInstaller`) and the person may be using it.
    fn to_keep(&self) -> Vec<Found> {
        let found = self.programs();
        if found.is_empty()
            && self.kind == Kind::MaybeInstaller
            && self.launched.load(Ordering::SeqCst)
        {
            return vec![self.itself(None)];
        }
        found
    }

    /// The picked file as the app.
    fn itself(&self, product: Option<&str>) -> Found {
        Found {
            name: program_name(&self.name, product),
            exe: self.exe.clone(),
        }
    }

    /// The installer has ended and a program it installed is open ("Launch now" on its last page).
    /// `starter` is that part of `status`, only there once the started program has ended and left
    /// others running. Any installer process among them: not done.
    fn app_open(&self, starter: &Value) -> bool {
        let left: Vec<&str> = ["running", "unclear"]
            .iter()
            .filter_map(|k| starter[*k].as_array())
            .flatten()
            .map(|p| p["program"].as_str().unwrap_or_default())
            .collect();
        let own = [PICKED_DIR.to_string()];
        let path = crate::starter::normalize_program_path;
        if starter["exited"] != true
            || left
                .iter()
                .any(|p| p.trim().is_empty() || crate::runtime::is_install_process(&path(p), &own))
        {
            return false;
        }
        let seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.iter()
            .map(|f| path(&f.exe))
            .filter(|e| *e != path(&self.exe))
            .any(|e| left.iter().any(|p| path(p) == e))
    }

    /// The programs it has installed so far. Empty: it has installed nothing.
    fn programs(&self) -> Vec<Found> {
        let new: BTreeSet<String> = shortcuts(&self.dir)
            .difference(&self.shortcuts)
            .cloned()
            .collect();
        let found = from_shortcuts(&self.dir, &new);
        if !found.is_empty() {
            return found;
        }
        let added: Vec<Uninstall> = hives(&self.dir)
            .into_iter()
            .filter(|u| !self.entries.contains(&u.key))
            .collect();
        let found = from_uninstall(&self.dir, &added);
        if !found.is_empty() {
            return found;
        }
        if new.is_empty() && added.is_empty() {
            return vec![];
        }
        // Something is installed, but no program was found: the environment stays in the
        // person's list, where it can be opened and removed.
        let name = added
            .first()
            .and_then(|u| u.name.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| program_name(&self.name, None));
        vec![Found {
            name,
            exe: self.exe.clone(),
        }]
    }
}

/// An environment that ended without a result but is kept: its id, its installer, its apps.
type Kept = (String, Arc<Installer>, Vec<Found>);

struct Run<'a> {
    tools: &'a dyn AppTools,
    cancel: &'a Cancel,
    env: Mutex<Option<String>>,
    installer: Mutex<Option<Arc<Installer>>>,
    kept: Mutex<Option<Kept>>,
    say: &'a (dyn Fn(Value) + Sync),
}

impl Run<'_> {
    fn check(&self) -> Res<()> {
        if self.cancel.is_cancelled() {
            Err(Failure::new("cancelled", "cancelled; nothing was kept"))
        } else {
            Ok(())
        }
    }
    fn call(&self, tool: &str, args: Value) -> Res<Value> {
        self.check()?;
        self.tools.call(tool, args).map_err(|e| match self.check() {
            Err(c) => c,
            Ok(()) => e,
        })
    }
    fn sleep(&self, d: Duration) -> Res<()> {
        let end = Instant::now() + d;
        while Instant::now() < end {
            self.check()?;
            std::thread::sleep(Duration::from_millis(20).min(end - Instant::now()));
        }
        Ok(())
    }
    /// The install ends without a result: cancelled, failed or out of time. What the installer
    /// has installed is kept (only the person removes it), else the environment is destroyed.
    /// Decided under the lock of `env`, so only one of this, a second call and the end of `go`
    /// has the environment.
    fn give_up(&self) {
        let mut env = self.env.lock().unwrap_or_else(|e| e.into_inner());
        let Some(id) = env.clone() else {
            return;
        };
        let inst = self
            .installer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(i) = inst {
            let mut found = i.to_keep();
            if found.is_empty() && i.started.load(Ordering::SeqCst) {
                // An uninstall entry reaches the disk when the environment stops. Not stopped:
                // what is on disk proves nothing, what the wait has seen counts.
                let stopped = self.tools.call("stop", json!({"env": id})).is_ok();
                found = i.to_keep();
                if found.is_empty() && !stopped {
                    found = i.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
                }
            }
            if !found.is_empty() {
                record_found(&i.home, &id, &found);
                env.take();
                *self.kept.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, i, found));
                return;
            }
            let _ = std::fs::remove_file(record_path(&i.home, &id));
        }
        env.take();
        drop(env);
        let _ = self.tools.call("env_destroy", json!({"env": id}));
    }

    /// The result of an install that [`Self::give_up`] kept.
    fn kept_result(&self, env: &str, inst: &Installer, found: &[Found]) -> Value {
        let program = inst.kind == Kind::MaybeInstaller && found == [inst.itself(None)];
        let kind = if program { Kind::Program } else { inst.kind };
        let apps = app_entries(
            &inst.home,
            env,
            &inst.dir,
            found,
            &mut Default::default(),
            self.say,
        );
        write_record(&inst.home, env, &apps);
        json!({"env": env, "kind": kind.as_str(), "apps": apps})
    }

    /// Whether something runs in the environment, and `status`'s `starter` part.
    fn running(&self, env: &str) -> Res<(bool, Value)> {
        let mut s = self.call("status", json!({"env": env}))?;
        let running = matches!(
            s["status"][0]["state"].as_str().unwrap_or(""),
            "running" | "spawning" | "created" | "background"
        );
        Ok((running, s["status"][0]["starter"].take()))
    }

    fn windows(&self, env: &str) -> Res<usize> {
        match self.call("windows", json!({"env": env})) {
            Ok(w) => Ok(w["windows"].as_array().map_or(0, Vec::len)),
            Err(e) if e.kind == "not_running" => Ok(0),
            Err(e) => Err(e),
        }
    }

    /// Wait until the installer has ended (see the module docs). True: a program it installed is
    /// open, so the environment must not be stopped.
    fn wait_installer(&self, env: &str, inst: &Installer) -> Res<bool> {
        let mut quiet_since: Option<Instant> = None;
        let mut open_since: Option<Instant> = None;
        let mut failing: Option<Instant> = None;
        let mut record_at = Instant::now();
        loop {
            let look = self
                .running(env)
                .and_then(|r| self.windows(env).map(|w| (r, w)));
            let ((running, starter), windows) = match look {
                Ok(v) => {
                    failing = None;
                    v
                }
                Err(e) => {
                    self.check()?;
                    open_since = None;
                    let since = *failing.get_or_insert_with(Instant::now);
                    if since.elapsed() >= LINGER {
                        return Err(e);
                    }
                    self.sleep(POLL)?;
                    continue;
                }
            };
            let now = Instant::now();
            if now >= record_at {
                record_at = now + RECORD_EVERY;
                let found = inst.to_keep();
                // under the lock: never a record of an environment that is being destroyed
                let mine = self.env.lock().unwrap_or_else(|e| e.into_inner());
                let mut seen = inst.seen.lock().unwrap_or_else(|e| e.into_inner());
                if mine.is_some() && !found.is_empty() && found != *seen {
                    record_found(&inst.home, env, &found);
                    *seen = found;
                }
            }
            if windows > 0 && self.tools.outlives_us() && inst.app_open(&starter) {
                if open_since.get_or_insert_with(Instant::now).elapsed() >= SETTLE {
                    return Ok(true);
                }
            } else {
                open_since = None;
            }
            if windows == 0 {
                let since = *quiet_since.get_or_insert_with(Instant::now);
                let new_shortcuts = || {
                    shortcuts(&inst.dir)
                        .difference(&inst.shortcuts)
                        .next()
                        .is_some()
                };
                if (!running && since.elapsed() >= SETTLE)
                    || (since.elapsed() >= LINGER && new_shortcuts())
                {
                    return Ok(false);
                }
                if since.elapsed() > PERSON_LIMIT {
                    return Err(Failure::new(
                        "installer_failed",
                        "The installer ran for an hour without a window and didn't finish.",
                    ));
                }
            } else {
                quiet_since = None;
            }
            self.sleep(POLL)?;
        }
    }

    fn go(&self, opts: &Options) -> Res<Value> {
        let t0 = Instant::now();
        let name = opts
            .file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let head = read_head(&opts.file)
            .map_err(|e| Failure::new("not_found", format!("Couldn't read {name}: {e}")))?;
        let kind = classify(&name, &head).map_err(|m| Failure::new("not_supported", m))?;
        drop(head);
        let mut name_inside = name.clone();
        let install_path = if opts.folder {
            // the file itself, not a link to it: its own folder is the one that is copied
            let file = std::fs::canonicalize(&opts.file)
                .map_err(|e| Failure::new("not_found", format!("Couldn't read {name}: {e}")))?;
            if let Some(n) = file.file_name() {
                name_inside = n.to_string_lossy().into_owned();
            }
            let folder = file.parent().unwrap_or(&file).to_path_buf();
            let homes = crate::grants::Homes::current(&opts.home);
            if !is_staged_folder(&opts.home, &folder)
                && (!homes.known
                    || vmmate_fscopy::folder::too_wide(&folder, &homes.user, &homes.vmmate))
            {
                return Err(Failure::new(
                    "not_supported",
                    "VMMate doesn't copy this folder as a whole. Put the program in a folder of its own.",
                ));
            }
            folder
        } else {
            opts.file.clone()
        };
        if !opts.home.join("bases").join(&opts.base).is_dir() {
            return Err(Failure::new(
                "not_found",
                format!(
                    "no Windows base {:?} (run `vmmate setup windows` first)",
                    opts.base
                ),
            ));
        }
        let e = self.call("env_create", json!({"base": opts.base}))?;
        let env = e["env"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
            .to_string();
        let dir = PathBuf::from(e["dir"].as_str().unwrap_or_default());
        *self.env.lock().unwrap_or_else(|e| e.into_inner()) = Some(env.clone());
        self.check()?;
        (self.say)(
            json!({"step": "environment", "env": env, "base": opts.base, "kind": kind.as_str()}),
        );
        (self.say)(json!({"step": "copying", "file": name}));
        let inst = self.call(
            "install",
            json!({"env": env, "path": install_path.to_string_lossy()}),
        )?;
        let dos = inst["dos_path"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "install returned no dos_path"))?
            .to_string();
        let dos = if opts.folder {
            format!("{}\\{name_inside}", dos.trim_end_matches('\\'))
        } else {
            dos
        };
        let mut program = kind == Kind::Program;
        // installer intel's silent install, when it ran (VMMATE_INSTALLER_INTEL=1), or why it did not
        let mut silent: Option<Value> = None;
        let mut not_silent: Option<Value> = None;
        // Each program is read once (its name and its icon from the same bounded read).
        let mut infos: std::collections::HashMap<String, PeInfo> = Default::default();
        let found = if kind == Kind::Program {
            let info = pe_info(&dir, &dos);
            let f = Found {
                name: program_name(&name, info.product.as_deref()),
                exe: dos,
            };
            infos.insert(f.exe.clone(), info);
            vec![f]
        } else {
            let inst = Arc::new(Installer {
                home: opts.home.clone(),
                dir: dir.clone(),
                kind,
                name: name.clone(),
                exe: match kind {
                    Kind::Msi => crate::fetch::MSIEXEC.to_string(),
                    _ => dos.clone(),
                },
                shortcuts: shortcuts(&dir),
                entries: hives(&dir).into_iter().map(|u| u.key).collect(),
                started: AtomicBool::new(false),
                launched: AtomicBool::new(false),
                seen: Mutex::default(),
            });
            *self.installer.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&inst));
            if opts.silent {
                let r = self.install_silent(&env, &dos);
                inst.started.store(true, Ordering::SeqCst);
                match r? {
                    Ok(v) => silent = Some(v),
                    Err(why) => not_silent = Some(why),
                }
            }
            let mut app_open = false;
            if silent.is_none() {
                let mut step = json!({"step": "installer_open"});
                if let Some(n) = &not_silent {
                    step["not_silent"] = n.clone();
                }
                (self.say)(step);
                let (exe, args) = match kind {
                    Kind::Msi => (
                        crate::fetch::MSIEXEC.to_string(),
                        vec!["/i".to_string(), dos.clone()],
                    ),
                    _ => (dos.clone(), vec![]),
                };
                let launched = self.call(
                    "launch",
                    json!({"env": env, "exe": exe, "args": args, "display": "desktop", "ready_ms": 3000}),
                );
                inst.started.store(true, Ordering::SeqCst);
                match launched {
                    Ok(v)
                        if v["state"].as_str() == Some("starter_ended")
                            && v["starter"]["exit_code"].as_i64() != Some(0) =>
                    {
                        let note = v["starter"]["note"]
                            .as_str()
                            .unwrap_or("the starter ended without showing a window");
                        return Err(Failure::new(
                            "installer_failed",
                            format!("The installer stopped before it showed a window. ({note})"),
                        ));
                    }
                    Ok(_) => {}
                    // An installer that hands over to a copy of itself (WiX Burn, Inno) exits at
                    // once: wait for what it left running.
                    Err(f) if f.kind == "app_exited_early" && exited_ok(&f.message) => {}
                    Err(f) if f.kind == "app_exited_early" => {
                        return Err(Failure::new(
                            "installer_failed",
                            format!(
                                "The installer stopped before it showed a window. ({})",
                                f.message
                            ),
                        ));
                    }
                    Err(f) => return Err(f),
                }
                inst.launched.store(true, Ordering::SeqCst);
                app_open = self.wait_installer(&env, &inst)?;
            }
            (self.say)(json!({"step": "finding"}));
            // Stopped first: the registry is on disk then, and nothing the installer started
            // keeps running unseen. Never under a program of the person's.
            if !app_open {
                self.call("stop", json!({"env": env}))?;
            }
            let mut found = inst.programs();
            if app_open && found.is_empty() {
                found = inst.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
            }
            if found.is_empty() && kind == Kind::MaybeInstaller {
                // It installed nothing: it is a program that wants administrator rights.
                program = true;
                let info = pe_info(&dir, &dos);
                found = vec![inst.itself(info.product.as_deref())];
                infos.insert(dos.clone(), info);
            }
            if found.is_empty() {
                return Err(Failure::new(
                    "nothing_installed",
                    "The installer finished without installing an app VMMate can open.",
                ));
            }
            found
        };
        // Kept: the environment is the app's from now on.
        if self
            .env
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .is_none()
        {
            return Err(Failure::new("cancelled", "cancelled; nothing was kept"));
        }
        record_found(&opts.home, &env, &found);
        let apps = app_entries(&opts.home, &env, &dir, &found, &mut infos, self.say);
        // A record next to the app list, so the menu-bar app can rebuild a lost list.
        write_record(&opts.home, &env, &apps);
        let kind = if program { "program" } else { kind.as_str() };
        let mut out = json!({"env": env, "kind": kind, "apps": apps,
            "ms": (t0.elapsed().as_millis() as u64)});
        if let Some(s) = silent {
            out["installer"] = s["installer"].clone();
            out["installer"]["steps"] = s["steps"].clone();
        }
        if let Some(n) = not_silent {
            out["not_silent"] = n;
        }
        Ok(out)
    }

    fn go_add_base(&self, opts: &AddBaseOptions) -> Res<Value> {
        let t0 = Instant::now();
        if opts.base.is_empty()
            || opts.base.contains('/')
            || opts.base.starts_with('.')
            || !opts.home.join("bases").join(&opts.base).is_dir()
        {
            return Err(Failure::new(
                "not_found",
                format!("no base {:?}", opts.base),
            ));
        }
        // A base's programs start offline; the person turns the network on in the app.
        let e = self.call("env_create", json!({"base": opts.base, "network": "off"}))?;
        let env = e["env"]
            .as_str()
            .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
            .to_string();
        *self.env.lock().unwrap_or_else(|e| e.into_inner()) = Some(env.clone());
        let dir = e["dir"]
            .as_str()
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| Failure::new("io", "env_create returned no directory"))?;
        self.check()?;
        (self.say)(json!({"step": "environment", "env": env, "base": opts.base, "kind": "base"}));
        (self.say)(json!({"step": "finding"}));
        let mut found = from_shortcuts(&dir, &shortcuts(&dir));
        if found.is_empty() {
            found = from_uninstall(&dir, &hives(&dir));
        }
        if found.is_empty() {
            return Err(Failure::new(
                "nothing_installed",
                format!("Base {:?} has no installed app VMMate can open.", opts.base),
            ));
        }
        let mut infos: std::collections::HashMap<String, PeInfo> = Default::default();
        let apps = app_entries(&opts.home, &env, &dir, &found, &mut infos, self.say);
        // Kept: the environment is the app's from now on. None: a cancel destroyed it meanwhile.
        let kept = self.env.lock().unwrap_or_else(|e| e.into_inner()).take();
        if kept.is_none() {
            remove_icons(&opts.home, &env);
            return Err(Failure::new("cancelled", "cancelled; nothing was kept"));
        }
        // A record next to the app list, so the menu-bar app picks it up on its next start.
        write_record(&opts.home, &env, &apps);
        Ok(json!({
            "env": env,
            "kind": "base",
            "base": opts.base,
            "apps": apps,
            "ms": (t0.elapsed().as_millis() as u64),
        }))
    }

    /// Installer intel's silent install of `dos` (the controller's `install_silent`). Ok: it ran and
    /// finished. Err: nothing ran, with why (`why`, and intel's `installer` when it knows the kind: a
    /// 7z self-extractor is not silent): open it with its windows; the result reports it as
    /// `not_silent`. A silent install that failed fails the install (its environment is destroyed):
    /// the windows never open on a half-installed environment.
    fn install_silent(&self, env: &str, dos: &str) -> Res<Result<Value, Value>> {
        (self.say)(json!({"step": "installing_silently"}));
        match self.call("install_silent", json!({"env": env, "exe": dos})) {
            Ok(v) if v["ran"] == true => Ok(Ok(v)),
            Ok(v) => {
                let mut n = json!({"why": v["why"]});
                if !v["installer"].is_null() {
                    n["installer"] = v["installer"].clone();
                }
                Ok(Err(n))
            }
            // refused before any step ran (a controller without the tool or the switch, a step or
            // path it does not accept): nothing changed, so the windows open instead
            Err(f) if matches!(f.kind.as_str(), "invalid_argument" | "policy_violation") => {
                Ok(Err(json!({"why": f.message})))
            }
            Err(f) if f.kind == "app_exited_early" => Err(Failure::new(
                "installer_failed",
                format!("The installer's unattended install failed. ({})", f.message),
            )),
            Err(f) => Err(f),
        }
    }
}

/// The app list entries of an install or import: each program's icon as vmmate's own PNG
/// (re-encoded here: the menu-bar app never decodes guest bytes) and its anti-cheat label.
pub(crate) fn app_entries(
    home: &Path,
    env: &str,
    dir: &Path,
    found: &[Found],
    infos: &mut std::collections::HashMap<String, PeInfo>,
    say: &(dyn Fn(Value) + Sync),
) -> Vec<Value> {
    let icons = home.join("apps").join("icons");
    let mut budget = icon::Budget::default();
    let mut launcher_icns = 0usize;
    let mut icns_started: Option<std::time::Instant> = None;
    found
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let png = icons.join(format!("{env}-{i}.png"));
            let info = infos.remove(&f.exe).unwrap_or_else(|| pe_info(dir, &f.exe));
            let icon = info
                .ico
                .as_deref()
                .is_some_and(|ico| {
                    let ok = write_icon_png_within(ico, &png, &mut budget);
                    let t0 = *icns_started.get_or_insert_with(|| {
                        say(json!({"step": "icons", "apps": found.len().min(LAUNCHER_ICNS_MAX)}));
                        std::time::Instant::now()
                    });
                    if ok
                        && launcher_icns < LAUNCHER_ICNS_MAX
                        && t0.elapsed() < LAUNCHER_ICNS_BUDGET
                    {
                        launcher_icns += 1;
                        write_launcher_icns(home, ico, &png.with_extension("icns"));
                    }
                    ok
                })
                .then(|| png.to_string_lossy().into_owned());
            let mut a = json!({"name": f.name, "exe": f.exe, "icon": icon});
            // installed, but labelled: kernel anti-cheat does not run on a Mac (R3)
            if let Some(ac) = anticheat::detect(dir, &f.exe) {
                a["anticheat"] = json!(ac);
                a["supported"] = json!(false);
            }
            a
        })
        .collect()
}

/// `<home>/apps/records/<env>.json`: what an install found (the menu-bar app's `apps.json`
/// is rebuilt from these when it was lost). Written by the controller only.
pub fn record_path(home: &Path, env: &str) -> PathBuf {
    home.join("apps")
        .join("records")
        .join(format!("{env}.json"))
}

/// `exe` (a `C:\\` path, any case) is one of the programs an install recorded for `env`: the app
/// itself, which the person opens again and again, not an installer that changes it.
pub(crate) fn is_recorded_app(home: &Path, env: &str, exe: &str) -> bool {
    let Ok((_, text)) = read_own(&record_path(home, env), 4 << 20) else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(&text) else {
        return false;
    };
    v["apps"].as_array().is_some_and(|a| {
        a.iter()
            .filter_map(|x| x["exe"].as_str())
            .any(|e| e.eq_ignore_ascii_case(exe.trim()))
    })
}

/// An early record, so the app is in the list even if VMMate or the Mac stops before the
/// install ends.
fn record_found(home: &Path, env: &str, found: &[Found]) {
    let apps: Vec<Value> = found
        .iter()
        .map(|f| json!({"name": f.name, "exe": f.exe, "icon": null}))
        .collect();
    write_record(home, env, &apps);
}

pub(crate) fn write_record(home: &Path, env: &str, apps: &[Value]) {
    let p = record_path(home, env);
    let Some(d) = p.parent() else { return };
    if std::fs::create_dir_all(d).is_err() {
        return;
    }
    let tmp = d.join(format!(".{env}-{}.json", crate::env::new_id()));
    let text = json!({"env": env, "apps": apps}).to_string();
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, &p).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// "app exited early with code 0": a hand-over, not a failure.
pub fn exited_ok(message: &str) -> bool {
    message.trim_end().ends_with("with code 0")
}

fn read_head(p: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let f = std::fs::File::open(p)?;
    let mut v = Vec::new();
    f.take(SCAN as u64).read_to_end(&mut v)?;
    Ok(v)
}

pub(crate) fn hives(dir: &Path) -> Vec<Uninstall> {
    ["system.reg", "user.reg"]
        .iter()
        .filter_map(|h| {
            crate::guestfs::read_capped_one_link(dir, &dir.join(h), 256 << 20)
                .ok()
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        })
        .flat_map(|t| uninstall_entries(&t))
        .collect()
}

fn run_scoped(
    tools: &dyn AppTools,
    cancel: &Cancel,
    say: &(dyn Fn(Value) + Sync),
    f: impl FnOnce(&Run<'_>) -> Res<Value>,
) -> Res<Value> {
    let run = Run {
        tools,
        cancel,
        env: Mutex::new(None),
        installer: Mutex::new(None),
        kept: Mutex::new(None),
        say,
    };
    let done = AtomicBool::new(false);
    let r = std::thread::scope(|sc| {
        // Cancel ends the wait now: what is installed is kept, else the environment is destroyed.
        sc.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    run.give_up();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let r = f(&run);
        done.store(true, Ordering::SeqCst);
        r
    });
    run.give_up();
    let kept = run.kept.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((env, i, found)) = kept {
        return Ok(run.kept_result(&env, &i, &found));
    }
    match r {
        Err(_) if cancel.is_cancelled() => {
            Err(Failure::new("cancelled", "cancelled; nothing was kept"))
        }
        r => r,
    }
}

/// Install the app in `opts.file` (module docs). A failure leaves nothing behind unless the
/// installer has installed something: then that is kept and is the result.
pub fn install(
    tools: &dyn AppTools,
    opts: &Options,
    cancel: &Cancel,
    say: &(dyn Fn(Value) + Sync),
) -> Res<Value> {
    run_scoped(tools, cancel, say, |run| run.go(opts))
}

/// List the programs of an existing base as installed apps in a new environment of it.
/// Never starts anything and never changes the base; every failure leaves nothing behind.
pub fn add_base(
    tools: &dyn AppTools,
    opts: &AddBaseOptions,
    cancel: &Cancel,
    say: &(dyn Fn(Value) + Sync),
) -> Res<Value> {
    run_scoped(tools, cancel, say, |run| run.go_add_base(opts))
}

pub const CLI_USAGE: &str = "\
USAGE:
  vmmate apps install <file> [--folder] [--base B] [--json]
      Install a Windows app from an installer (.exe or .msi; its windows open on this Mac and
      you answer them) or set up a program (.exe) as it is, each in its own environment.
      --folder copies the file's whole folder with it, for a program that needs the files beside it.
      Prints the environment and the programs found (name, C:\\ path, icon).
  vmmate apps add-base <base> [--json]
      List the programs of a base as installed apps in a new environment of it (never starts
      anything and never changes the base); appears in the menu after VMMate is reopened.
  vmmate apps import <bottle folder> [--base B] [--json]
      Copy the apps of a CrossOver or Whisky bottle (or any Wine prefix) into a new
      environment: their folders, Start-menu shortcuts and registry settings. The bottle is
      only read, never changed.
  vmmate apps open [--home DIR] <app id>
      Open an app of VMMate's app list (what its launcher in ~/Applications/VMMate runs), in
      the settings the menu-bar app saved for the controller; an app already open is brought
      forward instead.
  vmmate apps files [--home DIR] <app id>
      Print the folder with the files saved in the app (\"Show Files in Finder\"). Programs and
      scripts for the Mac that a Windows program put on its drive are marked first, so that macOS
      asks before it opens one.
  vmmate apps rollback [--home DIR] <app id> [--to <snapshot id>]
      Put the app back the way it was before the last installer or runtime install VMMate saw
      coming (VMMATE_AUTO_SNAPSHOT takes those snapshots), or to the snapshot named. If an
      engine update is newer, it lists the snapshots and asks for --to. The app is closed
      first; what changed after the snapshot is undone and kept as a snapshot for about 7 days.";

/// The settings file the menu-bar app writes for `apps open` (mode 0600): the environment
/// every controller call of the menu-bar app has, so a launcher reaches the same resident
/// controller without carrying any value itself (security review of ui-v1, finding 2).
pub const LAUNCH_ENV_FILE: &str = "controller-env.json";

/// A file of vmmate's own data folder: not through a link, a regular file, at most `cap` bytes.
pub(crate) fn read_own(p: &Path, cap: u64) -> std::io::Result<(std::fs::Metadata, Vec<u8>)> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    if !m.is_file() || m.len() > cap {
        return Err(std::io::Error::other(
            "not a regular file of the expected size",
        ));
    }
    let mut v = Vec::new();
    f.take(cap).read_to_end(&mut v)?;
    Ok((m, v))
}

/// Whether canonical `folder` is directly below `<home>/tmp/picked-*/` (the menu-bar app's staged
/// folder copy).
fn is_staged_folder(home: &Path, folder: &Path) -> bool {
    let Ok(tmp) = std::fs::canonicalize(home.join("tmp")) else {
        return false;
    };
    let Ok(rel) = folder.strip_prefix(&tmp) else {
        return false;
    };
    let comps: Vec<_> = rel.components().collect();
    if comps.len() != 2 {
        return false;
    }
    let Some(first) = comps[0].as_os_str().to_str() else {
        return false;
    };
    first.starts_with("picked-") && first.len() > "picked-".len()
}

/// The `--home` of `apps open` arguments, else the default data folder.
fn open_home(args: &[String]) -> PathBuf {
    args.iter()
        .position(|a| a == "--home")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(crate::default_home)
}

/// Read `<home>/apps/controller-env.json`: only a regular file of this user that no one else can
/// read or write, at most 64 KiB; only the variables a controller call carries
/// (`ctl::is_controller_var`).
pub fn read_launch_env(home: &Path) -> std::result::Result<Vec<(String, String)>, String> {
    use std::os::unix::fs::MetadataExt;
    let p = home.join("apps").join(LAUNCH_ENV_FILE);
    let (m, text) = read_own(&p, 64 << 10).map_err(|e| format!("{}: {e}", p.display()))?;
    // SAFETY: getuid has no preconditions.
    if m.uid() != unsafe { libc::getuid() } || m.mode() & 0o077 != 0 {
        return Err(format!("{} is not VMMate's own private file", p.display()));
    }
    let v: Value = serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", p.display()))?;
    let vars = v["vars"]
        .as_object()
        .ok_or_else(|| format!("{} has no vars", p.display()))?;
    Ok(vars
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .filter(|(k, v)| {
            crate::ctl::is_controller_var(k) && !k.contains(['=', '\0']) && !v.contains('\0')
        })
        .collect())
}

/// For `vmmate apps open`: replace this process's environment with the saved controller
/// environment ([`LAUNCH_ENV_FILE`]), so its calls reach the menu-bar app's controller.
///
/// # Safety
/// Changes the process environment: call before any other thread exists (first in `main`).
pub unsafe fn apply_launch_env(args: &[String]) -> std::result::Result<(), String> {
    let home = open_home(args);
    let vars = read_launch_env(&home)?;
    for (k, _) in std::env::vars_os() {
        // SAFETY: the caller guarantees no other thread exists.
        unsafe { std::env::remove_var(k) };
    }
    for (k, v) in vars {
        // SAFETY: as above.
        unsafe { std::env::set_var(k, v) };
    }
    Ok(())
}

/// The app record `id` of `<home>/apps/apps.json` (read leniently: one bad record does not hide
/// the others): (env, exe).
pub fn find_app(home: &Path, id: &str) -> Option<(String, String)> {
    let (_, text) = read_own(&home.join("apps").join("apps.json"), 4 << 20).ok()?;
    let v: Value = serde_json::from_slice(&text).ok()?;
    v["apps"].as_array()?.iter().find_map(|a| {
        (a["id"].as_str()? == id).then(|| {
            Some((
                a["env"].as_str()?.to_string(),
                a["exe"].as_str()?.to_string(),
            ))
        })?
    })
}

/// The id of the first app of environment `env` in `<home>/apps/apps.json`, when it is a plain
/// word (it goes into a command the person is told to run).
pub(crate) fn app_of_env(home: &Path, env: &str) -> Option<String> {
    let (_, text) = read_own(&home.join("apps").join("apps.json"), 4 << 20).ok()?;
    let v: Value = serde_json::from_slice(&text).ok()?;
    v["apps"].as_array()?.iter().find_map(|a| {
        let id = a["id"]
            .as_str()
            .filter(|_| a["env"].as_str() == Some(env))?;
        let plain = !id.is_empty()
            && !id.starts_with('-')
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        (plain && id.len() <= 64).then(|| id.to_string())
    })
}

/// The display name of app record `id` in `<home>/apps/apps.json`.
fn find_app_name(home: &Path, id: &str) -> Option<String> {
    let (_, text) = read_own(&home.join("apps").join("apps.json"), 4 << 20).ok()?;
    let v: Value = serde_json::from_slice(&text).ok()?;
    v["apps"].as_array()?.iter().find_map(|a| {
        (a["id"].as_str()? == id).then(|| {
            a["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })?
    })
}

/// Show a one-shot macOS notification: strings are passed as argv (never interpolated into the
/// script), fire-and-forget.
fn notify_person(title: &str, text: &str) {
    tell_person(
        "display notification (item 1 of argv) with title (item 2 of argv)",
        title,
        text,
    );
}

/// Like [`notify_person`], but an alert: it shows with notifications off or a Focus on. False: it
/// couldn't be started.
fn alert_person(title: &str, text: &str) -> bool {
    tell_person(
        "display alert (item 2 of argv) message (item 1 of argv)",
        title,
        text,
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "host-side macOS notification or alert, never a guest program"
)]
fn tell_person(say: &str, title: &str, text: &str) -> bool {
    std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            say,
            "-e",
            "end run",
            "--",
            text,
            title,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// The store client and its app id of a store game's record `id` (`"store": {"client", "appid"}`,
/// block LS2): the client a `C:\` path to a `steam.exe`.
pub fn find_store(home: &Path, id: &str) -> Option<(String, u64)> {
    let (_, text) = read_own(&home.join("apps").join("apps.json"), 4 << 20).ok()?;
    let v: Value = serde_json::from_slice(&text).ok()?;
    let a = v["apps"]
        .as_array()?
        .iter()
        .find(|a| a["id"].as_str() == Some(id))?;
    let client = a["store"]["client"].as_str()?;
    let appid = a["store"]["appid"].as_u64().filter(|&n| n > 0)?;
    let lower = client.to_ascii_lowercase();
    (lower.starts_with("c:\\") && lower.ends_with("\\steam.exe") && !client.contains(['"', '\0']))
        .then(|| (client.to_string(), appid))
}

/// The pid showing one of an environment's Mac windows (on screen first), from `windows` with
/// `host: true`.
pub fn host_window_pid(v: &Value) -> Option<i32> {
    let ws = v.get("host_windows")?.as_array()?;
    ws.iter()
        .find(|w| w.get("onscreen").and_then(Value::as_bool) == Some(true))
        .or_else(|| ws.first())
        .and_then(|w| w.get("pid")?.as_i64())
        .and_then(|p| i32::try_from(p).ok())
        .filter(|p| *p > 0)
}

/// The distributed notification `apps open` posts for an app that is open already (its object is
/// the app id): the menu-bar app, which macOS lets bring an app forward, does it
/// (crates/vmmate-statusbar `app::BRING_FORWARD`).
pub const BRING_FORWARD: &str = "app.vmmate.bring-forward";

/// The distributed notification posted after activating an open app (its object is the presenter's
/// pid as decimal text): the presenter (crates/vmmate-present `app::RESTORE_WINDOWS`) brings back
/// what is minimized when none of its windows is on screen.
pub const RESTORE_WINDOWS: &str = "app.vmmate.restore-windows";

/// The distributed notification the controller posts when a launch's crash notice is decided
/// (crashnotice.rs, `VMMATE_CRASH_NOTICE=1`; its object is the environment id): a wake-up only,
/// the menu-bar app reads the notice itself through `status`
/// (crates/vmmate-statusbar `app::CRASH_NOTICE`).
pub const CRASH_NOTICE: &str = "app.vmmate.crash-notice";

/// The distributed notification the controller posts when an AI agent files a share request of
/// kind `"internet"` or `"source"` (its object is the request id): a wake-up only, the menu-bar
/// app reads waiting requests through `vmmate share requests --json`
/// (crates/vmmate-statusbar `agentask::AGENT_REQUEST_NOTIFICATION`).
pub const AGENT_REQUEST: &str = "com.oleg.vmmate.agentRequest";

/// The distributed notification `apps open` posts when a pending runtime needs the person's
/// agreement to Microsoft's license terms (its object is the app id): the menu-bar app asks them
/// (crates/vmmate-statusbar `app::COMPONENT_CONSENT`).
pub const COMPONENT_CONSENT: &str = "app.vmmate.component-consent";

/// The distributed notification `apps open` posts when a launched game qualifies for the
/// first-launch DLSS question (its object is the app id): the menu-bar app asks after the game
/// exits (crates/vmmate-statusbar `app::DLSS_OFFER`).
pub const DLSS_OFFER: &str = "app.vmmate.dlss-offer";

/// Ask the menu-bar app to bring app `id` forward ([`BRING_FORWARD`]).
pub fn post_bring_forward(id: &str) -> bool {
    post_distributed(BRING_FORWARD, id)
}

/// Ask presenter `pid` to bring back minimized windows when none is on screen
/// ([`RESTORE_WINDOWS`]).
pub fn post_restore_windows(pid: i32) -> bool {
    post_distributed(RESTORE_WINDOWS, &pid.to_string())
}

/// Tell the menu-bar app that environment `env`'s launch has a crash notice ([`CRASH_NOTICE`]).
pub fn post_crash_notice(env: &str) -> bool {
    post_distributed(CRASH_NOTICE, env)
}

/// Tell the menu-bar app that an AI agent filed request `id` ([`AGENT_REQUEST`]).
/// Disabled in unit tests so tests never wake a running menu-bar app on this Mac.
pub fn post_agent_request(id: &str) -> bool {
    #[cfg(test)]
    {
        let _ = id;
        false
    }
    #[cfg(not(test))]
    {
        post_distributed(AGENT_REQUEST, id)
    }
}

/// Ask the menu-bar app to prompt for Microsoft component consent needed by app `id`
/// ([`COMPONENT_CONSENT`]).
pub fn post_component_consent(id: &str) -> bool {
    post_distributed(COMPONENT_CONSENT, id)
}

/// Tell the menu-bar app that app `id` qualifies for the first-launch DLSS question
/// ([`DLSS_OFFER`]).
pub fn post_dlss_offer(id: &str) -> bool {
    post_distributed(DLSS_OFFER, id)
}

/// Post the distributed notification `name` with the string `object`.
fn post_distributed(name: &str, object: &str) -> bool {
    use std::ffi::c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFNotificationCenterGetDistributedCenter() -> *mut c_void;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            s: *const libc::c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFNotificationCenterPostNotification(
            center: *mut c_void,
            name: *const c_void,
            object: *const c_void,
            user_info: *const c_void,
            deliver_immediately: u8,
        );
        fn CFRelease(cf: *const c_void);
    }
    const UTF8: u32 = 0x0800_0100;
    let (Ok(name), Ok(obj)) = (std::ffi::CString::new(name), std::ffi::CString::new(object)) else {
        return false;
    };
    // SAFETY: documented CoreFoundation calls with NUL-terminated strings; the strings made here
    // are released once after the post.
    unsafe {
        let center = CFNotificationCenterGetDistributedCenter();
        let n = CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8);
        let o = CFStringCreateWithCString(std::ptr::null(), obj.as_ptr(), UTF8);
        if center.is_null() || n.is_null() || o.is_null() {
            return false;
        }
        CFNotificationCenterPostNotification(center, n, o, std::ptr::null(), 1);
        CFRelease(n);
        CFRelease(o);
    }
    true
}

/// Bring the Mac app process `pid` forward (`-[NSRunningApplication activateWithOptions:]`, all
/// its windows). macOS's cooperative activation may ignore it from a launcher's process (not the
/// active app): [`post_bring_forward`] asks the menu-bar app too.
pub fn activate_pid(pid: i32) -> bool {
    use std::ffi::c_void;
    type Id = *mut c_void;
    type Sel = *const c_void;
    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const libc::c_char) -> Id;
        fn sel_registerName(name: *const libc::c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }
    // SAFETY: dlopen of a system framework (the handle stays open for the process); the
    // class and selectors are documented AppKit API, called through objc_msgSend cast to
    // their exact signatures; the pool is popped once.
    unsafe {
        let h = libc::dlopen(
            c"/System/Library/Frameworks/AppKit.framework/AppKit".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        );
        if h.is_null() {
            return false;
        }
        let cls = objc_getClass(c"NSRunningApplication".as_ptr());
        if cls.is_null() {
            return false;
        }
        let pool = objc_autoreleasePoolPush();
        let by_pid: unsafe extern "C" fn(Id, Sel, i32) -> Id =
            std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let app = by_pid(
            cls,
            sel_registerName(c"runningApplicationWithProcessIdentifier:".as_ptr()),
            pid,
        );
        let ok = if app.is_null() {
            false
        } else {
            let activate: unsafe extern "C" fn(Id, Sel, usize) -> bool =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            // NSApplicationActivateAllWindows
            activate(app, sel_registerName(c"activateWithOptions:".as_ptr()), 1)
        };
        objc_autoreleasePoolPop(pool);
        ok
    }
}

/// The app id in `[--home DIR] <id>`.
fn one_app(args: &[String]) -> std::result::Result<String, u8> {
    let mut id = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--home" => {
                it.next();
            }
            a if id.is_none() && !a.starts_with("--") => id = Some(a.to_string()),
            o => {
                eprintln!("vmmate apps: unknown argument {o:?}\n{CLI_USAGE}");
                return Err(2);
            }
        }
    }
    id.ok_or_else(|| {
        eprintln!("vmmate apps: missing the app id\n{CLI_USAGE}");
        2
    })
}

/// `vmmate apps files [--home DIR] <id>`: mark what macOS has to ask about on the app's drive, then
/// name the folder to show. Never starts anything, so it works after the trial too.
fn files_cli(args: &[String]) -> u8 {
    let id = match one_app(args) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let home = open_home(args);
    let found = find_app(&home, &id).and_then(|(env, _)| {
        let marked = crate::mapped::mark_drive(&crate::grants::Store::new(&home), &env)?;
        Some((files_folder(&home, &env)?, marked))
    });
    let Some((folder, marked)) = found else {
        let f = Failure::new("not_found", "no files of this app");
        println!("{}", json!({"error": f.json()}));
        return 1;
    };
    if let Err(e) = &marked {
        eprintln!("vmmate apps: not all of the app's files were checked: {e}");
    }
    println!(
        "{}",
        json!({"ok": {"folder": folder, "checked": marked.is_ok()}})
    );
    0
}

/// The folder to select in the Finder for the files saved in `env`'s apps: Documents of its Windows
/// user, so that Desktop and Downloads show beside it, or the nearest folder above that exists. Only
/// real folders inside the environment count: a program can replace any of them with a link.
fn files_folder(home: &Path, env: &str) -> Option<PathBuf> {
    let real = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let drive = crate::mapped::own_drive(home, env)?;
    let users = drive.join("users");
    if !real(&users) {
        return Some(drive);
    }
    // older bases name the user `crossover`
    let Some(user) = ["vmmate", "crossover"]
        .into_iter()
        .map(|u| users.join(u))
        .find(|p| real(p))
    else {
        return Some(users);
    };
    let documents = user.join("Documents");
    Some(if real(&documents) { documents } else { user })
}

/// `vmmate apps open [--home DIR] <id>`: bring the app forward when it is open, else open it.
fn open_cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    let id = match one_app(args) {
        Ok(id) => id,
        Err(code) => return code,
    };
    // the app list of the data folder the launcher named (`--home`), as its settings were
    let home = open_home(args);
    let Some((env, exe)) = find_app(&home, &id) else {
        eprintln!("vmmate apps: no app {id:?} in VMMate's app list");
        return 1;
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("vmmate apps: {e}");
            return 1;
        }
    };
    let tools = Forwarding::new(&rt, home.clone());
    let store = find_store(&home, &id);
    // Open already: its window comes forward (a second copy would start otherwise). A store
    // game's environment is its client's, open most of the time: the game goes through the client.
    let live = store.is_none()
        && tools.call("status", json!({"env": env})).is_ok_and(|s| {
            matches!(
                s["status"][0]["state"].as_str().unwrap_or(""),
                "running" | "spawning"
            )
        });
    if live
        && let Ok(w) = tools.call("windows", json!({"env": env, "host": true, "guest": false}))
        && let Some(pid) = host_window_pid(&w)
    {
        let ok = activate_pid(pid);
        let _ = post_restore_windows(pid);
        let asked = post_bring_forward(&id);
        println!(
            "{}",
            json!({"ok": {"forward": pid, "activated": ok, "asked_menu_bar_app": asked}})
        );
        return 0;
    }
    if let Err(e) = crate::trial::check(&home, false, "launch", &json!({})) {
        alert_person(
            "Your VMMate trial has ended",
            "To get a license or enter your key, open VMMate and choose Settings… from its menu.",
        );
        println!("{}", json!({"error": Failure::from(e).json()}));
        // Exit 0 so the launcher script does not show a second alert.
        return 0;
    }
    // beside the start, which doesn't wait for it
    if let Some(title) = crate::trial::reminder(&home)
        && !alert_person(
            &title,
            "To get a license or enter your key, open VMMate and choose Settings… from its menu.",
        )
    {
        vmmate_key::release_notice(&home);
    }
    // a launcher has no window of ours: the update before the start, and its failure, are told
    // as notifications (a store game's too, which asks no profile_explain)
    let update_title = (!rt.serves_agent() && rt.windows_update_due(&env))
        .then(|| find_app_name(&home, &id).unwrap_or_else(|| id.clone()));
    open_explained_and_launch(
        &tools,
        &home,
        &id,
        (&env, &exe),
        store,
        update_title,
        &|name, obj| {
            if name == COMPONENT_CONSENT {
                post_component_consent(obj)
            } else {
                post_dlss_offer(obj)
            }
        },
    )
}

fn open_explained_and_launch(
    tools: &dyn AppTools,
    home: &Path,
    id: &str,
    (env, exe): (&str, &str),
    store: Option<(String, u64)>,
    update_title: Option<String>,
    post: &dyn Fn(&str, &str) -> bool,
) -> u8 {
    // a Steam game opens through Steam (`steam.exe -applaunch <appid>`, no-bottles §3.6): Steam
    // keeps its session and the game its Steam API; the designation is only for the first login.
    // Only when the game's profile has nothing AppDefaults cannot carry (profile_explain says).
    let explained = store
        .is_none()
        .then(|| {
            tools
                .call("profile_explain", json!({"env": env, "exe": exe}))
                .ok()
        })
        .flatten();
    if let Some(pending) = explained
        .as_ref()
        .and_then(|v| v["runtimes_pending"].as_array())
    {
        let mut needed: Vec<vmmate_store::consent::Component> = Vec::new();
        for row in pending {
            if row["consent"].as_str() == Some("needed")
                && let Some(c) = row["runtime"]
                    .as_str()
                    .and_then(vmmate_store::consent::of_dependency)
                && c.offered()
                && !needed.contains(&c)
            {
                needed.push(c);
            }
        }
        if !needed.is_empty() {
            for &c in &needed {
                if c == vmmate_store::consent::Component::DirectX {
                    let _ = vmmate_store::asks::add_directx(home, id);
                } else {
                    let _ = vmmate_store::asks::add_component(home, c);
                }
            }
            let _ = post(COMPONENT_CONSENT, id);
            for c in needed {
                eprintln!("{}", vmmate_store::consent::refusal(c));
            }
        }
    }
    let dlss_offer = explained
        .as_ref()
        .is_some_and(|v| v["dlss_offer"].as_bool() == Some(true));
    let via_steam = explained.as_ref().and_then(|v| {
        let s = &v["steam_applaunch"];
        Some((s["steam"].as_str()?.to_string(), s["appid"].as_u64()?))
    });
    let call = launch_call(env, exe, store, via_steam, explained.as_ref());
    if let Some(title) = &update_title {
        notify_person(title, "Updating Windows files, about 30 seconds");
    }
    match launch(tools, home, call) {
        Ok(v) => {
            if let (Some(title), Some(n)) = (&update_title, v["windows_update"]["notice"].as_str())
            {
                notify_person(title, n);
            }
            if let Some(n) = v["runtimes"]["after_quit"]
                .as_str()
                .filter(|s| !s.is_empty())
            {
                eprintln!("{n}");
            }
            if v["state"].as_str() == Some("starter_ended") {
                let note = v["starter"]["note"]
                    .as_str()
                    .unwrap_or("the starter ended without showing a window");
                println!(
                    "{}",
                    json!({"error": Failure::new("starter_ended", note).json()})
                );
                return 1;
            }
            if dlss_offer {
                let _ = vmmate_store::asks::add_dlss(home, id);
                let _ = post(DLSS_OFFER, id);
            }
            println!("{}", json!({"ok": {"opened": id}}));
            0
        }
        Err(f) => {
            if let Some(title) = &update_title
                && f.message.contains("this app's Windows files")
            {
                // from the plain sentence on, without the error kind before it
                let from = ["VMMate couldn't", "Updating this app's"]
                    .iter()
                    .find_map(|s| f.message.find(s))
                    .unwrap_or(0);
                let text = f.message[from..].split(" Cause: ").next().unwrap_or("");
                notify_person(title, text);
            }
            println!("{}", json!({"error": f.json()}));
            1
        }
    }
}

/// The launcher's `launch`. A resident controller older than this launcher (an update left it
/// running) refuses `crash_notice`: the launch goes once more without it, simply not armed, and
/// the controller's log gets one line. Any other refusal is the launch's.
fn launch(tools: &dyn AppTools, home: &Path, mut call: Value) -> Res<Value> {
    match tools.call("launch", call.clone()) {
        Err(f)
            if f.kind == "invalid_argument"
                && f.message
                    .starts_with("unknown argument `crash_notice` for launch") =>
        {
            crate::ctl::log_line(
                home,
                "vmmate apps open: the running controller is older and does not take crash_notice; launched without the crash notice",
            );
            if let Some(o) = call.as_object_mut() {
                o.remove("crash_notice");
            }
            tools.call("launch", call)
        }
        r => r,
    }
}

/// The launch call of `vmmate apps open`. A person's launch: no crash dialog, and with the
/// crash notice on the controller judges its crashes as at the menu bar's Open (`crash_notice`).
fn launch_call(
    env: &str,
    exe: &str,
    store: Option<(String, u64)>,
    via_steam: Option<(String, u64)>,
    explained: Option<&Value>,
) -> Value {
    let mut call = match (store, via_steam) {
        // a store game (VMMATE_STORE_MACSTEAM, block LS2): its client opens it with its own
        // window kept hidden (`-silent`), or hands it to the client already running
        (Some((client, appid)), _) => {
            json!({"env": env, "exe": client, "args": ["-silent", "-applaunch", appid.to_string()],
                   "display": "desktop", "ready_ms": 5000})
        }
        (None, Some((steam, appid))) => {
            json!({"env": env, "exe": steam, "args": ["-applaunch", appid.to_string()],
                                       "display": "desktop", "ready_ms": 5000})
        }
        (None, None) => {
            let mut c = json!({"env": env, "exe": exe, "display": "desktop", "ready_ms": 5000});
            // a runtime it lacks is installed first, as at the menu bar's Open (no-bottles §3.3)
            if explained.is_some_and(|v| v.get("runtimes_pending").is_some()) {
                c["runtimes"] = json!(true);
            }
            c
        }
    };
    call["crash_notice"] = json!(true);
    call
}

/// `vmmate apps rollback [--home DIR] <id> [--to <snapshot>]`: `app_rollback` on the app's
/// environment, through the resident controller (R2).
fn rollback_cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    let (mut id, mut to) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--home" => {
                it.next();
            }
            "--to" => match it.next() {
                Some(s) => to = Some(s.clone()),
                None => {
                    eprintln!("vmmate apps: --to needs a snapshot id\n{CLI_USAGE}");
                    return 2;
                }
            },
            a if id.is_none() && !a.starts_with("--") => id = Some(a.to_string()),
            o => {
                eprintln!("vmmate apps: unknown argument {o:?}\n{CLI_USAGE}");
                return 2;
            }
        }
    }
    let Some(id) = id else {
        eprintln!("vmmate apps: missing the app id\n{CLI_USAGE}");
        return 2;
    };
    let home = open_home(args);
    let Some((env, _)) = find_app(&home, &id) else {
        eprintln!("vmmate apps: no app {id:?} in VMMate's app list");
        return 1;
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("vmmate apps: {e}");
            return 1;
        }
    };
    let tools = Forwarding::new(&rt, home);
    let mut call = json!({"env": env});
    if let Some(to) = to {
        call["snapshot"] = json!(to);
    }
    match tools.call("app_rollback", call) {
        Ok(v) => {
            println!("{}", json!({"ok": {"rolled_back": id, "result": v}}));
            0
        }
        Err(f) => {
            println!("{}", json!({"error": f.json()}));
            1
        }
    }
}

fn run_cli(
    json_out: bool,
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
    run: impl FnOnce(&crate::runtime::Runtime, PathBuf, &(dyn Fn(Value) + Sync)) -> Res<Value>,
) -> u8 {
    use std::io::Write as _;
    // SAFETY: isatty only inspects the descriptor.
    let lines = json_out || unsafe { libc::isatty(1) } != 1;
    let emit = |v: Value| {
        let mut o = std::io::stdout().lock();
        if lines {
            let _ = writeln!(o, "{v}");
        } else if let Some(s) = v["step"].as_str() {
            let t = match s {
                "environment" => format!("environment {}", v["env"].as_str().unwrap_or("")),
                "copying" => "copying the file in".into(),
                "installer_open" => "the installer is open on this Mac: finish it there".into(),
                "finding" => "finding the installed apps".into(),
                _ => s.to_string(),
            };
            let _ = writeln!(o, "{t}");
        }
        let _ = o.flush();
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            let f = Failure::from(e);
            if lines {
                println!("{}", json!({"error": f.json()}));
            } else {
                eprintln!("vmmate apps: {}", f.message);
            }
            return 1;
        }
    };
    let home = crate::default_home();
    // (the menu-bar app may have quit meanwhile: a closed pipe is no error)
    let answer = |v: Value| {
        let _ = writeln!(std::io::stdout(), "{v}");
    };
    match run(&rt, home, &emit) {
        Ok(v) => {
            if lines {
                answer(json!({"result": v}));
            } else {
                println!(
                    "installed in environment {}:",
                    v["env"].as_str().unwrap_or("")
                );
                for a in v["apps"].as_array().into_iter().flatten() {
                    println!(
                        "  {}  {}",
                        a["name"].as_str().unwrap_or(""),
                        a["exe"].as_str().unwrap_or("")
                    );
                }
            }
            0
        }
        Err(f) => {
            if lines {
                answer(json!({"error": f.json()}));
            } else {
                eprintln!("vmmate apps: {} ({})", f.message, f.kind);
            }
            1
        }
    }
}

/// `vmmate apps …`.
pub fn cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    let usage = |m: &str| {
        eprintln!("vmmate apps: {m}\n{CLI_USAGE}");
        2
    };
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{CLI_USAGE}");
            return 0;
        }
        Some("install") => {}
        Some("add-base") => {
            let (mut base, mut json_out) = (None::<String>, false);
            for a in &args[1..] {
                match a.as_str() {
                    "--json" => json_out = true,
                    b if base.is_none() && !b.starts_with("--") => base = Some(b.to_string()),
                    o => return usage(&format!("unknown argument {o:?}")),
                }
            }
            let Some(base) = base else {
                return usage("missing the base name");
            };
            return run_cli(json_out, open, |rt, home, emit| {
                let opts = AddBaseOptions {
                    base,
                    home: home.clone(),
                };
                let tools = Forwarding::new(rt, home);
                add_base(&tools, &opts, &Cancel::with_sigint(), emit)
            });
        }
        Some("open") => return open_cli(&args[1..], open),
        Some("files") => return files_cli(&args[1..]),
        Some("rollback") => return rollback_cli(&args[1..], open),
        Some("import") => return import::cli(&args[1..], open),
        Some(o) => return usage(&format!("unknown command {o:?}")),
        None => return usage("missing command"),
    }
    let (mut file, mut base, mut json_out, mut folder) =
        (None::<PathBuf>, None::<String>, false, false);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json_out = true,
            "--folder" => folder = true,
            "--base" => match it.next() {
                Some(b) => base = Some(b.clone()),
                None => return usage("--base needs a value"),
            },
            f if file.is_none() && !f.starts_with("--") => {
                file = Some(crate::grants::absolute(Path::new(f)))
            }
            o => return usage(&format!("unknown argument {o:?}")),
        }
    }
    let Some(file) = file else {
        return usage("missing the installer or program file");
    };
    run_cli(json_out, open, |rt, home, emit| {
        // refused before the file is copied in, not at the installer's start
        crate::trial::check(&home, rt.serves_agent(), "launch", &json!({}))?;
        let defaulted = base.is_none();
        let requested = base.unwrap_or_else(|| crate::setup::DEFAULT_WINDOWS_BASE.to_string());
        // the default base's Visual C++ layer when it is built and fresh (no-bottles §3.4)
        let chosen = crate::layers::install_base(
            &home,
            &requested,
            &crate::profile::engine_identity(rt.engine_install_root()),
        );
        if defaulted {
            rt.check_person_default_base(&requested)?;
            rt.check_person_default_base(&chosen)?;
        }
        let opts = Options {
            file,
            base: chosen,
            home: home.clone(),
            silent: vmmate_compatdb::intel::enabled(),
            folder,
        };
        let tools = Forwarding::new(rt, home);
        install(&tools, &opts, &Cancel::with_sigint(), emit)
    })
}

pub mod anticheat;
pub mod icon;
pub(crate) mod import;
pub(crate) mod intel_run;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod add_base_tests {
    use super::*;

    struct FakeBase {
        dir: PathBuf,
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl AppTools for FakeBase {
        fn call(&self, tool: &str, args: Value) -> Res<Value> {
            self.calls.lock().unwrap().push((tool.to_string(), args));
            match tool {
                "env_create" => Ok(json!({"env": "e1", "dir": self.dir})),
                "env_destroy" => Ok(json!({"destroyed": true})),
                other => panic!("unexpected tool call in add_base: {other}"),
            }
        }
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-addbase-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(d.join("drive_c")).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    fn put_dos(dir: &Path, dos: &str, bytes: &[u8]) {
        let rel = dos.strip_prefix("C:\\").unwrap().replace('\\', "/");
        let p = dir.join("drive_c").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, bytes).unwrap();
    }

    fn make_lnk(local: &str) -> Vec<u8> {
        let mut b = vec![0u8; 0x4c];
        b[0..4].copy_from_slice(&0x4cu32.to_le_bytes());
        b[4..20].copy_from_slice(&LNK_CLSID);
        let flags: u32 = 0x80 | 0x2 | 0x1;
        b[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&[1, 2, 3, 4]);
        let header: u32 = 0x1c;
        let mut li = vec![0u8; header as usize];
        li[4..8].copy_from_slice(&header.to_le_bytes());
        li[8..12].copy_from_slice(&1u32.to_le_bytes());
        let base_off = li.len() as u32;
        li.extend_from_slice(local.as_bytes());
        li.push(0);
        let suffix_off = li.len() as u32;
        li.push(0);
        li[16..20].copy_from_slice(&base_off.to_le_bytes());
        li[24..28].copy_from_slice(&suffix_off.to_le_bytes());
        let n = li.len() as u32;
        li[0..4].copy_from_slice(&n.to_le_bytes());
        b.extend_from_slice(&li);
        b
    }

    #[test]
    fn add_base_lists_apps_writes_record_and_keeps_env() {
        let home = tmpdir("ok-home");
        let dir = tmpdir("ok-env");
        std::fs::create_dir_all(home.join("bases/sample-settings-base")).unwrap();
        let exe = "C:\\Program Files\\Sample Settings\\sample-settings.exe";
        put_dos(&dir, exe, b"MZ");
        put_dos(
            &dir,
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Sample Settings.lnk",
            &make_lnk(exe),
        );
        let fake = FakeBase {
            dir: dir.clone(),
            calls: Mutex::new(vec![]),
        };
        let opts = AddBaseOptions {
            base: "sample-settings-base".into(),
            home: home.clone(),
        };
        let v = add_base(&fake, &opts, &Cancel::new(), &|_| {}).unwrap();
        assert_eq!(v["env"], "e1");
        assert_eq!(v["kind"], "base");
        assert_eq!(v["base"], "sample-settings-base");
        assert!(v["ms"].is_u64());
        let apps = v["apps"].as_array().unwrap();
        assert_eq!(apps.len(), 1, "{apps:?}");
        assert_eq!(apps[0]["name"], "Sample Settings");
        assert_eq!(apps[0]["exe"], exe);
        // Record written for rebuild_from_records.
        let rec: Value =
            serde_json::from_slice(&std::fs::read(record_path(&home, "e1")).unwrap()).unwrap();
        assert_eq!(rec["env"], "e1");
        assert_eq!(rec["apps"][0]["exe"], exe);
        // env_create called with {"base": ..., "network": "off"}; env kept; nothing launched.
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(
                "env_create".to_string(),
                json!({"base": "sample-settings-base", "network": "off"})
            )]
        );
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_base_falls_back_to_uninstall_entries() {
        let home = tmpdir("uninst-home");
        let dir = tmpdir("uninst-env");
        std::fs::create_dir_all(home.join("bases/reg-base")).unwrap();
        let exe = "C:\\Program Files\\Sample Settings\\sample-settings.exe";
        put_dos(&dir, exe, b"MZ");
        let hive = r#"WINE REGISTRY Version 2
[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\SampleSettings] 1700000000
"DisplayIcon"="C:\\Program Files\\Sample Settings\\sample-settings.exe"
"DisplayName"="Sample Settings"
"InstallLocation"="C:\\Program Files\\Sample Settings\\"
"#;
        std::fs::write(dir.join("system.reg"), hive).unwrap();
        let fake = FakeBase {
            dir: dir.clone(),
            calls: Mutex::new(vec![]),
        };
        let opts = AddBaseOptions {
            base: "reg-base".into(),
            home: home.clone(),
        };
        let v = add_base(&fake, &opts, &Cancel::new(), &|_| {}).unwrap();
        assert_eq!(v["kind"], "base");
        assert_eq!(v["base"], "reg-base");
        assert_eq!(v["apps"][0]["name"], "Sample Settings");
        assert_eq!(v["apps"][0]["exe"], exe);
        assert!(record_path(&home, "e1").is_file());
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec![(
                "env_create".to_string(),
                json!({"base": "reg-base", "network": "off"})
            )]
        );
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_base_destroys_env_when_nothing_found() {
        let home = tmpdir("empty-home");
        let dir = tmpdir("empty-env");
        std::fs::create_dir_all(home.join("bases/empty-base")).unwrap();
        let fake = FakeBase {
            dir: dir.clone(),
            calls: Mutex::new(vec![]),
        };
        let opts = AddBaseOptions {
            base: "empty-base".into(),
            home: home.clone(),
        };
        let err = add_base(&fake, &opts, &Cancel::new(), &|_| {}).unwrap_err();
        assert_eq!(err.kind, "nothing_installed");
        assert!(!record_path(&home, "e1").exists());
        assert_eq!(
            *fake.calls.lock().unwrap(),
            vec![
                (
                    "env_create".to_string(),
                    json!({"base": "empty-base", "network": "off"})
                ),
                ("env_destroy".to_string(), json!({"env": "e1"})),
            ]
        );
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cancel that lands while the programs are being listed destroys the environment: no record
    /// may stay behind, and the result is the cancel.
    #[test]
    fn add_base_cancelled_while_listing_keeps_nothing() {
        let home = tmpdir("cancel-home");
        let dir = tmpdir("cancel-env");
        std::fs::create_dir_all(home.join("bases/cancel-base")).unwrap();
        let exe = "C:\\Program Files\\Sample Settings\\sample-settings.exe";
        put_dos(&dir, exe, b"MZ");
        put_dos(
            &dir,
            "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Sample Settings.lnk",
            &make_lnk(exe),
        );
        let fake = FakeBase {
            dir: dir.clone(),
            calls: Mutex::new(vec![]),
        };
        let opts = AddBaseOptions {
            base: "cancel-base".into(),
            home: home.clone(),
        };
        let cancel = Cancel::new();
        let destroyed = || {
            let calls = fake.calls.lock().unwrap();
            calls.iter().any(|(t, _)| t == "env_destroy")
        };
        let err = add_base(&fake, &opts, &cancel, &|ev| {
            if ev["step"] == "finding" {
                cancel.cancel();
                let end = Instant::now() + Duration::from_secs(30);
                while !destroyed() && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        })
        .unwrap_err();
        assert_eq!(err.kind, "cancelled");
        assert!(destroyed());
        assert!(!record_path(&home, "e1").exists());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_base_refuses_missing_base_before_env_create() {
        let home = tmpdir("missing-home");
        let dir = tmpdir("missing-env");
        let fake = FakeBase {
            dir: dir.clone(),
            calls: Mutex::new(vec![]),
        };
        for name in ["no-such-base", "../escape", ""] {
            let opts = AddBaseOptions {
                base: name.into(),
                home: home.clone(),
            };
            let err = add_base(&fake, &opts, &Cancel::new(), &|_| {}).unwrap_err();
            assert_eq!(err.kind, "not_found", "{name}");
        }
        assert!(fake.calls.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

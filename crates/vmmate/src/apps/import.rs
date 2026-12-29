//! `vmmate apps import <bottle>` (release-v1 R3): the apps of a CrossOver bottle, a Whisky
//! bottle or any Wine prefix, copied into a new vmmate environment, so a person moving from
//! CrossOver or Whisky keeps their installed Windows apps.
//!
//! The bottle is **only read** (never written, never started): what an app installed is copied
//! into a fresh environment made from the default base, with the same tools as `apps install`:
//!
//! 1. folders the base does not have: `C:\Program Files\*`, `C:\Program Files (x86)\*`,
//!    `C:\ProgramData\*`, other top-level `C:\` folders (`C:\GOG Games`), the user's
//!    `AppData\Roaming\*` and `AppData\Local\*`, and Start-menu entries (the machine's and the
//!    user's). Links are never followed (CrossOver links a bottle's Documents and Desktop to the
//!    Mac's folders: those are not copied, and nothing outside the bottle is read);
//! 2. registry settings: the bottle's `Software` keys (vendor keys, and the Uninstall entries
//!    under `Software\Microsoft\Windows\CurrentVersion\Uninstall`) from `system.reg` and
//!    `user.reg`, converted to a regedit file and imported with `regedit /s` inside the
//!    environment. Wine's own keys, `Software\Microsoft` (other than Uninstall), `Policies` and
//!    CrossOver's `CodeWeavers` keys stay the engine's. `Software\Classes` (COM classes,
//!    interfaces, type libraries, AppIDs, file types and ProgIDs an app registered) is imported
//!    per registration unit (`CLSID\{..}`, `Interface\{..}`, `TypeLib\{..}`, `AppID\{..}`, or a
//!    top-level name such as `.acme` or `Acme.Document`), and only units the new environment does
//!    not have: nothing the engine registered (its own COM servers, `*`, `Folder`, `.txt`) is
//!    replaced. Paths naming the bottle's user folder are rewritten to the environment's user;
//!    the app-installed COM servers of `C:\windows\system32` and `syswow64` that the base lacks
//!    (real PE files, never Wine's placeholder DLLs; an `.ocx`, `.tlb` or `.olb`, or a `.dll`
//!    the bottle's registry names, so another runtime's GPU and vendor shims stay behind) are
//!    copied with them; a user-hive class never shadows one of the environment's machine classes;
//! 3. the apps are found as after an install (new shortcuts, else new Uninstall entries) and
//!    listed with their icons and anti-cheat labels.
//!
//! A 32-bit bottle (`#arch=win32`, CrossOver's 32-bit templates) is refused unless
//! `VMMATE_IMPORT_WIN32=1`. With it, the bottle is translated into the WoW64 environment as
//! WoW64 keeps a 32-bit install: `Program Files` into `Program Files (x86)`, `system32` COM
//! servers into `syswow64`, the machine's `Software` keys and its redirected Classes subtrees
//! (`CLSID`, `Interface`, ..) into `Wow6432Node` (the user's hive stays as it is), and the path strings of registry values and
//! Start-menu shortcuts rewritten the same way (either separator, Wine's 8.3 name, string values
//! Wine wrote as hex). Start-menu shortcuts past the walk's limits are named in the result. With it too, a Whisky bottle's `Metadata.plist`
//! (name, Windows version, pinned programs) is the result's `source`, and its per-program
//! settings (arguments, environment, locale) are kept as notes on the imported apps.
//!
//! Refused: a folder inside vmmate's data home, a folder that is not a Wine prefix,
//! bottles inside another app's container (`~/Library/Containers`, where Whisky keeps them
//! by default: reading there makes macOS ask for permission to access another app's data;
//! move or export the bottle in Whisky first), and bottles matching the person's always-offline
//! list (`always-offline.json` in vmmate's home, by path or `cxbottle.conf`, or any bottle when
//! the list cannot be read).
//!
//! Prior art: CrossOver imports only its own `.cxarchive` archives; Whisky imports only its own
//! exports. Neither reads the other's bottles.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{AppTools, Failure, Forwarding, Found, Res};
use crate::recipe::Cancel;

/// What `cli` was given.
pub struct ImportOptions {
    pub bottle: PathBuf,
    pub base: String,
    pub home: PathBuf,
    /// `VMMATE_IMPORT_WIN32=1` ([`win32_import_enabled`]).
    pub win32: bool,
}

/// Refusal message when `list` is damaged or matches `text`.
fn always_offline_refusal(list: &crate::alwaysoffline::List, text: &str) -> Option<String> {
    if list.damaged() {
        Some(format!(
            "your list of programs that always stay offline ({}) can't be read; fix it, then import",
            crate::alwaysoffline::FILE
        ))
    } else if list.matches(text) {
        Some("it is on your list of programs that always stay offline".into())
    } else {
        None
    }
}

/// The path rules (module docs) on one path: the person's always-offline list, vmmate's data
/// home, macOS-guarded folders, other apps' containers. `homes` and `macs` hold each home as
/// given and canonical.
fn path_rule(
    p: &Path,
    homes: &[PathBuf],
    macs: &[PathBuf],
    offline: &crate::alwaysoffline::List,
) -> Option<String> {
    if let Some(why) = always_offline_refusal(offline, &p.to_string_lossy()) {
        return Some(why);
    }
    // compared without the data-volume firmlink prefix and without ASCII case (the system
    // volume is case-insensitive: `~/library/containers` is the same folder)
    let within = |root: &Path| crate::grants::path_within(p, root, false);
    if homes.iter().any(|h| within(h)) {
        return Some("that folder is VMMate's own data".into());
    }
    // folders macOS guards with a privacy prompt (no TCC prompt, ever): not read
    let guarded = [
        "Desktop",
        "Documents",
        "Downloads",
        "Library/Mobile Documents",
    ];
    if macs
        .iter()
        .any(|m| guarded.iter().any(|g| within(&m.join(g))))
        || within(Path::new("/Volumes"))
    {
        return Some(
            "that folder is one macOS asks permission for (Desktop, Documents, Downloads, \
             iCloud Drive or another volume); move or copy the bottle to another folder in your \
             home folder (for example ~/Bottles), then import that folder"
                .into(),
        );
    }
    if macs.iter().any(|m| {
        within(&m.join("Library/Containers")) || within(&m.join("Library/Group Containers"))
    }) {
        return Some(
            "that bottle is inside another app's container, which macOS protects; in Whisky, \
             move the bottle to another folder (Bottle Configuration > Move) or export it, then \
             import that folder"
                .into(),
        );
    }
    None
}

/// The path rules on `p` for the install tool's `within` copies: `vmmate_home` (as given and
/// canonical) is vmmate's data; the Mac home is the password database's and `$HOME`.
pub fn path_refusal(p: &Path, vmmate_home: &Path) -> Option<String> {
    let canon = |v: &mut Vec<PathBuf>, p: PathBuf| {
        v.extend(std::fs::canonicalize(&p).ok());
        v.push(p);
    };
    let mut homes = vec![];
    canon(&mut homes, vmmate_home.to_path_buf());
    let mut macs = vec![];
    for m in [
        crate::grants::user_home(),
        std::env::var_os("HOME").map(PathBuf::from),
    ]
    .into_iter()
    .flatten()
    {
        canon(&mut macs, m);
    }
    let offline = crate::alwaysoffline::load(vmmate_home);
    path_rule(p, &homes, &macs, &offline)
}

/// The bottle's `drive_c` pinned: the bottle opened with no link in any component and checked
/// to still be `bottle`, `drive_c` opened from that descriptor with O_NOFOLLOW, and its path
/// as that descriptor names it (F_GETPATH) checked against the rules again. The install tool's
/// `within` is this path, which it opens again with no link in any component; the descriptor is
/// returned with it for the import's own reads ([`read_below`]).
fn pinned_drive_c(bottle: &Path, home: &Path) -> Result<(std::os::fd::OwnedFd, PathBuf), String> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    let (bfd, b) = crate::grants::open_dir_nofollow_any(bottle).map_err(|e| e.to_string())?;
    if crate::grants::strip_data_volume(&b.path) != bottle {
        return Err("the bottle folder changed while it was being checked".into());
    }
    // SAFETY: bfd is an open directory; the name is a NUL-terminated literal.
    let fd = unsafe {
        libc::openat(
            bfd.as_raw_fd(),
            c"drive_c".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err("its drive_c is not a folder (a link is not followed)".into());
    }
    // SAFETY: just opened, owned here.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let c = crate::grants::describe(&fd).map_err(|e| e.to_string())?;
    let c = crate::grants::strip_data_volume(&c.path);
    if !crate::grants::path_within(&c, bottle, false) {
        return Err("its drive_c is not inside the bottle folder".into());
    }
    if let Some(why) = path_refusal(&c, home) {
        return Err(why);
    }
    Ok((fd, c))
}

/// `bottle` resolved through the links in its parent folders, the path rules checked on every
/// prefix before it is looked at (so a link such as `~/b -> ~/Library/Containers/..` is refused
/// without reading inside the target). `.` and `..` components are refused outright.
fn resolve_checked(
    bottle: &Path,
    homes: &[PathBuf],
    macs: &[PathBuf],
    offline: &crate::alwaysoffline::List,
) -> Result<PathBuf, String> {
    use std::collections::VecDeque;
    use std::path::Component;
    if !bottle.is_absolute()
        || bottle
            .components()
            .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
    {
        return Err("pass the folder as a plain absolute path (no . or ..)".into());
    }
    let mut pending: VecDeque<std::ffi::OsString> = VecDeque::new();
    let mut cur = PathBuf::from("/");
    let push_front = |pending: &mut VecDeque<std::ffi::OsString>, cur: &mut PathBuf, t: &Path| {
        let mut v = vec![];
        for c in t.components() {
            match c {
                Component::RootDir => {
                    *cur = PathBuf::from("/");
                    v.clear();
                }
                Component::Normal(n) => v.push(n.to_os_string()),
                Component::ParentDir => v.push("..".into()),
                _ => {}
            }
        }
        for n in v.into_iter().rev() {
            pending.push_front(n);
        }
    };
    push_front(&mut pending, &mut cur, bottle);
    let mut hops = 0;
    while let Some(n) = pending.pop_front() {
        if n == ".." {
            cur.pop();
            continue;
        }
        let next = cur.join(&n);
        if let Some(why) = path_rule(&next, homes, macs, offline) {
            return Err(why);
        }
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                let t =
                    std::fs::read_link(&next).map_err(|e| format!("{}: {e}", next.display()))?;
                if hops > 32 {
                    return Err("too many links".into());
                }
                push_front(&mut pending, &mut cur, &t);
            }
            _ => cur = next,
        }
    }
    Ok(cur)
}

/// Why `bottle` may not be imported, if it may not (see the module docs).
#[cfg(test)]
fn refuse(bottle: &Path, home: &Path, mac_home: &Path) -> Option<String> {
    checked(bottle, home, mac_home).err()
}

/// `bottle` with the links in its parents resolved, if it may be imported (module docs).
pub fn checked(bottle: &Path, home: &Path, mac_home: &Path) -> Result<PathBuf, String> {
    let offline = crate::alwaysoffline::load(home);
    let canon = |p: &Path| {
        let mut v = vec![p.to_path_buf()];
        v.extend(std::fs::canonicalize(p).ok());
        v
    };
    let (homes, macs) = (canon(home), canon(mac_home));
    if let Some(why) = path_rule(bottle, &homes, &macs, &offline) {
        return Err(why);
    }
    if std::fs::symlink_metadata(bottle).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("not a folder (a link is not followed: pass the folder itself)".into());
    }
    let resolved = resolve_checked(bottle, &homes, &macs, &offline)?;
    if let Some(why) = path_rule(&resolved, &homes, &macs, &offline) {
        return Err(why);
    }
    // the folder opened without following a link, and the rules again on the path its
    // descriptor names (F_GETPATH: canonical spelling and case)
    let real = {
        use std::os::fd::FromRawFd as _;
        let c =
            std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(resolved.as_os_str()))
                .map_err(|_| "a NUL in the path".to_string())?;
        // SAFETY: c is NUL-terminated.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err("not a folder (a link is not followed: pass the folder itself)".into());
        }
        // SAFETY: fd was just opened and is owned here.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        let d = crate::grants::describe(&fd).map_err(|e| e.to_string())?;
        crate::grants::strip_data_volume(&d.path)
    };
    if let Some(why) = path_rule(&real, &homes, &macs, &offline) {
        return Err(why);
    }
    match refuse_folder(&real, &offline) {
        Some(why) => Err(why),
        None => Ok(real),
    }
}

/// The folder checks of [`checked`] on the resolved bottle.
fn refuse_folder(bottle: &Path, offline: &crate::alwaysoffline::List) -> Option<String> {
    let Ok(m) = std::fs::symlink_metadata(bottle) else {
        return Some("no such folder".into());
    };
    if m.file_type().is_symlink() || !m.is_dir() {
        return Some("not a folder (a link is not followed: pass the folder itself)".into());
    }
    let is = |n: &str| std::fs::symlink_metadata(bottle.join(n)).is_ok_and(|m| m.is_file());
    let dir = |n: &str| std::fs::symlink_metadata(bottle.join(n)).is_ok_and(|m| m.is_dir());
    if !(is("system.reg") && dir("drive_c")) {
        return Some("not a Wine prefix (no system.reg and drive_c)".into());
    }
    if offline.present() {
        if let Some(why) = always_offline_refusal(offline, "") {
            return Some(why);
        }
        let conf = bottle.join("cxbottle.conf");
        match std::fs::symlink_metadata(&conf) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Some(
                    "its cxbottle.conf cannot be read to check against your list of programs that always stay offline"
                        .into(),
                );
            }
            Ok(_) => match crate::guestfs::read_capped_one_link(bottle, &conf, 1 << 20) {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    if let Some(why) = always_offline_refusal(offline, &text) {
                        return Some(why);
                    }
                }
                Err(_) => {
                    return Some(
                        "its cxbottle.conf cannot be read to check against your list of programs that always stay offline"
                            .into(),
                    );
                }
            },
        }
    }
    None
}

/// `dir` is a folder below `root` reached through no link (root itself is checked by the caller).
fn plain_dir(root: &Path, dir: &Path) -> bool {
    crate::env::no_symlinks_in_parents(root, dir).is_ok()
        && std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
}

/// Plain entries (no links) of a folder, by name.
fn plain_entries(dir: &Path) -> Vec<(String, bool)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut v: Vec<(String, bool)> = rd
        .flatten()
        .filter_map(|e| {
            let t = e.file_type().ok()?;
            if t.is_symlink() || !(t.is_dir() || t.is_file()) {
                return None;
            }
            let n = e.file_name().into_string().ok()?;
            // names Windows can hold, and nothing that could leave the folder
            (!n.is_empty() && n != "." && n != ".." && !n.contains(['\\', ':', '\0']))
                .then_some((n, t.is_dir()))
        })
        .collect();
    v.sort();
    v
}

fn exists_ci(dir: &Path, name: &str) -> bool {
    plain_entries(dir)
        .iter()
        .any(|(n, _)| n.eq_ignore_ascii_case(name))
        || std::fs::symlink_metadata(dir.join(name)).is_ok()
}

/// The one user folder of a prefix (`drive_c/users/<name>`, not Public), if there is one.
fn user_of(drive_c: &Path) -> Option<String> {
    if !plain_dir(drive_c, &drive_c.join("users")) {
        return None;
    }
    plain_entries(&drive_c.join("users"))
        .into_iter()
        .filter(|(n, d)| *d && !n.eq_ignore_ascii_case("public"))
        .map(|(n, _)| n)
        .next()
}

/// One copy: a host path in the bottle and the `C:\` destination in the environment.
#[derive(Debug, Clone, PartialEq)]
pub struct Copy {
    pub src: PathBuf,
    pub dest: String,
}

/// Skipped at the top of `C:\`: the system's and vmmate's own folders.
const TOP_SKIP: &[&str] = &[
    "windows",
    "users",
    "programdata",
    "program files",
    "program files (x86)",
    "vmmate",
];
/// Skipped below Program Files, ProgramData and AppData: the system's.
const SUB_SKIP: &[&str] = &[
    "microsoft",
    "temp",
    "common files",
    "windows nt",
    "codeweavers",
];

/// Whether a planned copy may go: everything but a `.dll` for `C:\\windows\\system32` or
/// `syswow64`, which goes only when the bottle's registry (`registered`, lowercase hive text)
/// names it, as a COM server path (`..\\name.dll`) or a bare `"name.dll"`. An unregistered DLL
/// there is the other runtime's own (CrossOver's or Whisky's GPU and vendor shims), never an app's.
fn system_dll_registered(dest: &str, registered: &str) -> bool {
    let d = dest.to_ascii_lowercase();
    let Some(name) = d
        .strip_prefix("c:\\windows\\system32\\")
        .or_else(|| d.strip_prefix("c:\\windows\\syswow64\\"))
    else {
        return true;
    };
    if !name.ends_with(".dll") || name.contains('\\') {
        return true;
    }
    registered.contains(&format!("\\{name}")) || registered.contains(&format!("\"{name}"))
}

/// Whether `p` (a plain file, opened without following a link) is a PE file an app installed: an
/// `MZ` header, at most 64 MiB, and not one of Wine's placeholder DLLs (`Wine placeholder DLL` or
/// the older `Wine builtin DLL` in its DOS stub), which stand for the engine's own builtins.
fn app_pe(p: &Path) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(mut f) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
    else {
        return false;
    };
    if !f
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 64 << 20)
    {
        return false;
    }
    let mut head = [0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    let head = &head[..n];
    let has = |needle: &[u8]| head.windows(needle.len()).any(|w| w == needle);
    head.starts_with(b"MZ") && !has(b"Wine placeholder DLL") && !has(b"Wine builtin DLL")
}

/// What to copy from the bottle's `drive_c` into the environment's (`env_c`): what the bottle
/// has and the environment does not (see the module docs). A 32-bit bottle's `Program Files`
/// goes to `C:\Program Files (x86)` and the COM servers of its `system32` to
/// `C:\windows\syswow64`, each compared with what the environment has there; one destination
/// is planned once.
pub fn plan(bottle_c: &Path, env_c: &Path, arch: Arch) -> Vec<Copy> {
    let win32 = arch == Arch::Win32;
    let mut out: Vec<Copy> = vec![];
    let skip = |n: &str, list: &[&str]| list.iter().any(|s| n.eq_ignore_ascii_case(s));
    let mut add = |src_dir: &Path, dst_dir: &Path, dos: &str, list: &[&str], dirs_only: bool| {
        // a link anywhere from drive_c down to src_dir (`Program Files -> ~/Documents`) is not
        // followed: nothing outside the bottle is listed or copied
        if !plain_dir(bottle_c, src_dir) {
            return;
        }
        for (n, is_dir) in plain_entries(src_dir) {
            if skip(&n, list) || (dirs_only && !is_dir) || exists_ci(dst_dir, &n) {
                continue;
            }
            let dest = format!("{dos}\\{n}");
            if win32 && out.iter().any(|c| c.dest.eq_ignore_ascii_case(&dest)) {
                continue;
            }
            out.push(Copy {
                src: src_dir.join(&n),
                dest,
            });
        }
    };
    add(bottle_c, env_c, "C:", TOP_SKIP, true);
    for pf in ["Program Files", "Program Files (x86)", "ProgramData"] {
        let to = if win32 && pf == "Program Files" {
            "Program Files (x86)"
        } else {
            pf
        };
        add(
            &bottle_c.join(pf),
            &env_c.join(to),
            &format!("C:\\{to}"),
            SUB_SKIP,
            true,
        );
    }
    let sm = "ProgramData/Microsoft/Windows/Start Menu/Programs";
    add(
        &bottle_c.join(sm),
        &env_c.join(sm),
        "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs",
        &[],
        false,
    );
    if let (Some(bu), Some(eu)) = (user_of(bottle_c), user_of(env_c)) {
        let b = bottle_c.join("users").join(&bu);
        let e = env_c.join("users").join(&eu);
        for sub in ["AppData/Roaming", "AppData/Local"] {
            let dos = format!("C:\\users\\{eu}\\{}", sub.replace('/', "\\"));
            add(&b.join(sub), &e.join(sub), &dos, SUB_SKIP, true);
        }
        let usm = "AppData/Roaming/Microsoft/Windows/Start Menu/Programs";
        add(
            &b.join(usm),
            &e.join(usm),
            &format!("C:\\users\\{eu}\\{}", usm.replace('/', "\\")),
            &[],
            false,
        );
    }
    // COM servers and type libraries an app put into the system folders (VB6 apps: OCX files):
    // only real PE files the environment lacks, never Wine's placeholder DLLs (the engine's)
    let sys_dirs: &[(&str, &str)] = if win32 {
        &[("windows/system32", "windows/syswow64")]
    } else {
        &[
            ("windows/system32", "windows/system32"),
            ("windows/syswow64", "windows/syswow64"),
        ]
    };
    for &(sys, to) in sys_dirs {
        let (src_dir, dst_dir) = (bottle_c.join(sys), env_c.join(to));
        if !plain_dir(bottle_c, &src_dir) {
            continue;
        }
        let have: BTreeSet<String> = plain_entries(&dst_dir)
            .into_iter()
            .map(|(n, _)| n.to_ascii_lowercase())
            .collect();
        for (n, is_dir) in plain_entries(&src_dir) {
            let lower = n.to_ascii_lowercase();
            let ext = lower.rsplit_once('.').map_or("", |x| x.1);
            if is_dir
                || have.contains(&lower)
                || !matches!(ext, "ocx" | "dll" | "tlb" | "olb")
                || !app_pe(&src_dir.join(&n))
            {
                continue;
            }
            out.push(Copy {
                src: src_dir.join(&n),
                dest: format!("C:\\{}\\{n}", to.replace('/', "\\")),
            });
        }
    }
    out
}

// ---------------------------------------------------------------- registry

/// Registry-file string escapes as Wine loads them: docs/specs/registry-text-scan.md REG-7 to
/// REG-11 (the complete rule set).
fn unescape(s: &str) -> Option<Vec<u16>> {
    /// Up to `max` more digits of `radix` after `v`, as one UTF-16 unit (REG-9, REG-10).
    fn digits(
        it: &mut std::iter::Peekable<std::str::Chars>,
        radix: u32,
        max: usize,
        mut v: u32,
    ) -> u16 {
        for _ in 0..max {
            let Some(d) = it.peek().and_then(|c| c.to_digit(radix)) else {
                break;
            };
            v = v * radix + d;
            it.next();
        }
        v as u16
    }
    let mut out = vec![];
    let mut b = [0u16; 2];
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.extend_from_slice(c.encode_utf16(&mut b));
            continue;
        }
        let e = it.next()?;
        let unit = match e {
            'a' => 7,
            'b' => 8,
            'e' => 27,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            'x' if it.peek().is_some_and(char::is_ascii_hexdigit) => digits(&mut it, 16, 4, 0),
            '0'..='7' => digits(&mut it, 8, 2, u32::from(e) - u32::from('0')),
            _ => {
                out.extend_from_slice(e.encode_utf16(&mut b));
                continue;
            }
        };
        out.push(unit);
    }
    Some(out)
}

#[cfg(test)]
mod unescape_rules {
    use super::unescape;

    fn u(s: &str) -> String {
        String::from_utf16(&unescape(s).expect("decodes")).expect("UTF-16")
    }

    #[test]
    fn reg7_a_backslash_escapes_the_next_character() {
        assert_eq!(u(r#"a\"b"#), "a\"b");
        assert_eq!(u(r"a\]b"), "a]b");
        assert_eq!(u(r"a\\b"), "a\\b");
    }

    #[test]
    fn reg8_letter_escapes() {
        assert_eq!(
            unescape(r"\a\b\e\f\n\r\t\v"),
            Some(vec![0x07, 0x08, 0x1b, 0x0c, 0x0a, 0x0d, 0x09, 0x0b])
        );
    }

    #[test]
    fn reg9_hex_takes_at_most_four_digits() {
        assert_eq!(u(r"\x00571"), "W1");
        assert_eq!(unescape(r"\xAbCd"), Some(vec![0xabcd]));
        assert_eq!(u(r"\x41"), "A");
        assert_eq!(u(r"\xg"), "xg");
        assert_eq!(u(r"a\x"), "ax");
        assert_eq!(u(r"\xd83c\xdf0e"), "\u{1f30e}");
    }

    #[test]
    fn reg10_octal_takes_at_most_three_digits() {
        assert_eq!(u(r"\151"), "i");
        assert_eq!(u(r"\1011"), "A1");
        assert_eq!(u(r"\18"), "\u{1}8");
        assert_eq!(u(r"\377"), "\u{ff}");
        assert_eq!(u(r"a\0b"), "a\0b");
    }

    #[test]
    fn reg11_any_other_character_is_itself() {
        assert_eq!(u(r"\q"), "q");
        assert_eq!(u(r"\u0041"), "u0041");
        assert_eq!(u(r"\8\é"), "8é");
    }

    #[test]
    fn convert_skips_a_key_with_a_bracket() {
        // verify V4: a decoded ']' (REG-7 or REG-9) is never written raw into the regedit text
        let text = "WINE REGISTRY Version 2\n\n[Software\\\\Acme\\\\a\\]b] 1\n\"v\"=\"x\"\n\n[Software\\\\Acme\\\\c\\x005dd] 1\n\"v\"=\"x\"\n\n[Software\\\\Acme\\\\ok] 1\n\"w\"=\"y\"\n";
        let (out, keys) = super::convert(
            text,
            "HKEY_CURRENT_USER",
            "u",
            "u",
            &std::collections::BTreeSet::new(),
            false,
            false,
        );
        assert_eq!(keys, 1, "{out}");
        assert!(
            out.contains("[HKEY_CURRENT_USER\\Software\\Acme\\ok]"),
            "{out}"
        );
        assert_eq!(out.matches(']').count(), 1, "{out}");
        assert!(!out.contains("\"v\""), "{out}");
    }
}

/// A quoted string at the start of `s` (`"..."` with escapes): its raw inner text and the rest.
fn quoted(s: &str) -> Option<(&str, &str)> {
    let s = s.strip_prefix('"')?;
    let mut esc = false;
    for (i, c) in s.char_indices() {
        match (esc, c) {
            (true, _) => esc = false,
            (false, '\\') => esc = true,
            (false, '"') => return Some((&s[..i], &s[i + 1..])),
            _ => {}
        }
    }
    None
}

fn utf16_hex(u: &[u16], nul: bool) -> String {
    let mut b: Vec<String> = u
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .map(|x| format!("{x:02x}"))
        .collect();
    if nul {
        b.push("00".into());
        b.push("00".into());
    }
    b.join(",")
}

/// regedit's quoted form: only `\\` and `\"` escaped; None for names with control characters.
fn regedit_quote(u: &[u16]) -> Option<String> {
    let s = String::from_utf16(u).ok()?;
    if s.chars().any(char::is_control) {
        return None;
    }
    Some(format!(
        "\"{}\"",
        s.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Which keys (relative to the hive's root) are imported (module docs).
fn key_wanted(key: &str, base_classes: &BTreeSet<String>) -> bool {
    let k = key.to_ascii_lowercase();
    let Some(rest) = k.strip_prefix("software\\") else {
        return false;
    };
    if let Some(c) = rest.strip_prefix("classes\\") {
        return class_unit(c).is_some_and(|u| !base_classes.contains(&u));
    }
    let rest = rest.strip_prefix("wow6432node\\").unwrap_or(rest);
    if rest.starts_with("microsoft\\windows\\currentversion\\uninstall\\") {
        return true;
    }
    let top = rest.split('\\').next().unwrap_or("");
    !matches!(
        top,
        "" | "wine" | "microsoft" | "classes" | "policies" | "codeweavers" | "wow6432node"
    )
}

/// The registration unit of a key below `Software\Classes` (lowercase): `clsid\{..}`,
/// `interface\{..}`, `typelib\{..}`, `appid\{..}`, `record\{..}`, `component categories\{..}`
/// (and the same under `wow6432node\`), else its top-level name (`.acme`, `acme.document`).
/// None for the folders themselves and for Wine's and CrossOver's own trees.
fn class_unit(c: &str) -> Option<String> {
    let c = c.to_ascii_lowercase();
    let parts: Vec<&str> = c.split('\\').collect();
    let (pre, parts) = match parts.first() {
        Some(&"wow6432node") => ("wow6432node\\", &parts[1..]),
        _ => ("", &parts[..]),
    };
    let first = *parts.first()?;
    if first.is_empty() || first == "codeweavers" || first.starts_with("wine") {
        return None;
    }
    const GROUPED: &[&str] = &[
        "clsid",
        "interface",
        "typelib",
        "appid",
        "record",
        "component categories",
        "mime",
    ];
    if GROUPED.contains(&first) {
        let second = parts.get(1).filter(|s| !s.is_empty())?;
        return Some(format!("{pre}{first}\\{second}"));
    }
    Some(format!("{pre}{first}"))
}

/// The `Software\Classes` units a regedit-format hive (`system.reg`, `user.reg`) has.
pub fn class_units(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for l in text.lines() {
        let Some(rest) = l.strip_prefix('[') else {
            continue;
        };
        let Some(end) = rest.rfind(']') else { continue };
        let Some(key) = unescape(&rest[..end]).and_then(|u| String::from_utf16(&u).ok()) else {
            continue;
        };
        let k = key.to_ascii_lowercase();
        if let Some(u) = k.strip_prefix("software\\classes\\").and_then(class_unit) {
            out.insert(u);
        }
    }
    out
}

fn reuser(u: Vec<u16>, from: &str, to: &str) -> Vec<u16> {
    if from.eq_ignore_ascii_case(to) {
        return u;
    }
    let Ok(s) = String::from_utf16(&u) else {
        return u;
    };
    let pat = format!("\\users\\{}\\", from.to_ascii_lowercase());
    let low = s.to_ascii_lowercase();
    if !low.contains(&pat) {
        return u;
    }
    let mut out = String::new();
    let mut i = 0;
    while let Some(p) = low[i..].find(&pat) {
        out.push_str(&s[i..i + p]);
        out.push_str(&format!("\\users\\{to}\\"));
        i += p + pat.len();
    }
    out.push_str(&s[i..]);
    out.encode_utf16().collect()
}

/// A Wine registry file (`system.reg` / `user.reg`) as regedit lines under `root`
/// (`HKEY_LOCAL_MACHINE` / `HKEY_CURRENT_USER`): the wanted keys only, every string value as
/// `hex(N)` UTF-16 (no quoting questions), dwords and hex values as they are.
/// The keys `key_wanted` keeps, converted for regedit; `base_classes` are the environment's own
/// `Software\\Classes` units (`class_units` of its hive for this root), which are never replaced.
/// `win32`: the bottle is 32-bit, so its keys go where WoW64 keeps them ([`wow_key`]) and its
/// string values name `Program Files (x86)` ([`wow_path`]).
/// `hex_strings` (the 32-bit switch): string types written as hex bytes (`hex(1)`, `hex(2)`,
/// `hex(7)`: Wine writes those when the data is not a whole UTF-16 string it can quote) get the
/// same rewrite as quoted ones ([`hex_string`]); every other hex type stays byte-identical.
pub fn convert(
    text: &str,
    root: &str,
    from_user: &str,
    to_user: &str,
    base_classes: &BTreeSet<String>,
    win32: bool,
    hex_strings: bool,
) -> (String, usize) {
    let fix = |u: Vec<u16>| {
        let u = reuser(u, from_user, to_user);
        if win32 { wow_utf16(u) } else { u }
    };
    let mut out = String::new();
    let mut keys = 0;
    let mut want = false;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        // a value continued over lines (hex data ends with a backslash)
        let mut full = line.to_string();
        while full.ends_with('\\') && !full.starts_with('[') {
            match lines.next() {
                Some(n) => {
                    full.pop();
                    full.push_str(n.trim_start());
                }
                None => break,
            }
        }
        let l = full.trim_end();
        if let Some(rest) = l.strip_prefix('[') {
            want = false;
            let Some(end) = rest.rfind(']') else { continue };
            let raw = &rest[..end];
            let Some(u) = unescape(raw) else { continue };
            let Ok(key) = String::from_utf16(&u) else {
                continue;
            };
            let key = if win32 {
                wow_key(&key, root == "HKEY_LOCAL_MACHINE").unwrap_or(key)
            } else {
                key
            };
            if key_wanted(&key, base_classes) && !key.chars().any(char::is_control) {
                if key.contains(']') {
                    eprintln!("vmmate apps import: skipped key {root}\\{key} (']' in a key name)");
                    continue;
                }
                want = true;
                keys += 1;
                out.push_str(&format!("\r\n[{root}\\{key}]\r\n"));
            }
            continue;
        }
        if !want || l.is_empty() || l.starts_with('#') || l.starts_with(';') {
            continue;
        }
        let (name, rest) = if let Some(r) = l.strip_prefix('@') {
            ("@".to_string(), r)
        } else if let Some((raw, r)) = quoted(l) {
            let Some(n) = unescape(raw).and_then(|u| regedit_quote(&u)) else {
                continue;
            };
            (n, r)
        } else {
            continue;
        };
        let Some(data) = rest.strip_prefix('=') else {
            continue;
        };
        let value = if let Some((raw, _)) = quoted(data) {
            unescape(raw).map(|u| format!("hex(1):{}", utf16_hex(&fix(u), true)))
        } else if let Some(r) = data.strip_prefix("str(") {
            let (t, r) = r.split_once("):").unwrap_or(("", ""));
            let ty = u32::from_str_radix(t, 16).ok();
            match (ty, quoted(r)) {
                // every string type ends with its NUL (a REG_MULTI_SZ's list then ends with two)
                (Some(ty), Some((raw, _))) => {
                    unescape(raw).map(|u| format!("hex({ty:x}):{}", utf16_hex(&fix(u), true)))
                }
                _ => None,
            }
        } else if let Some(v) = hex_strings.then(|| hex_string(data, fix)).flatten() {
            Some(v)
        } else if data.starts_with("dword:") || data.starts_with("hex:") || data.starts_with("hex(")
        {
            data.chars()
                .all(|c| c.is_ascii_hexdigit() || ",:()dwordhex".contains(c))
                .then(|| data.to_string())
        } else {
            None
        };
        if let Some(v) = value {
            out.push_str(&format!("{name}={v}\r\n"));
        }
    }
    (out, keys)
}

/// A `hex(1)`, `hex(2)` or `hex(7)` value (REG_SZ, REG_EXPAND_SZ, REG_MULTI_SZ) with `fix` applied
/// to its UTF-16LE text, its bytes otherwise kept (no NUL added or dropped). None for other types,
/// malformed bytes or an odd length (not UTF-16), and when `fix` changes nothing, so the value is
/// then written exactly as the bottle has it.
fn hex_string(data: &str, fix: impl Fn(Vec<u16>) -> Vec<u16>) -> Option<String> {
    let (ty, bytes) = data.strip_prefix("hex(")?.split_once("):")?;
    let ty = u32::from_str_radix(ty, 16)
        .ok()
        .filter(|t| matches!(t, 1 | 2 | 7))?;
    let b = if bytes.trim().is_empty() {
        vec![]
    } else {
        bytes
            .split(',')
            .map(|x| u8::from_str_radix(x.trim(), 16).ok())
            .collect::<Option<Vec<u8>>>()?
    };
    if b.len() % 2 != 0 {
        return None;
    }
    let u: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let fixed = fix(u.clone());
    (fixed != u).then(|| format!("hex({ty:x}):{}", utf16_hex(&fixed, false)))
}

/// The import's own registry step, `regedit /s bottle.reg`: `trial.rs` knows it by these two.
pub(crate) const REGEDIT: &str = "C:\\windows\\regedit.exe";
pub(crate) const BOTTLE_REG: &str = "C:\\vmmate\\import\\bottle.reg";

/// The regedit file for the bottle: UTF-16LE with a BOM, as regedit writes them.
fn regedit_file(body: &str) -> Vec<u8> {
    let text = format!("Windows Registry Editor Version 5.00\r\n{body}\r\n");
    let mut b = vec![0xff, 0xfe];
    for w in text.encode_utf16() {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b
}

// ---------------------------------------------------------------- 32-bit bottles (WoW64)

/// `VMMATE_IMPORT_WIN32=1` (release-v1 R3, default off): a 32-bit bottle is translated into the
/// WoW64 environment and a Whisky bottle's metadata is read. Off, a 32-bit bottle is refused and
/// everything else is imported as before.
fn win32_import_enabled() -> bool {
    std::env::var_os("VMMATE_IMPORT_WIN32").is_some_and(|v| v == "1")
}

/// A bottle's Windows architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Win32,
    Win64,
}

fn arch_named(s: &str) -> Option<Arch> {
    match s {
        "win32" => Some(Arch::Win32),
        "win64" => Some(Arch::Win64),
        _ => None,
    }
}

/// The `#arch=` line of a Wine hive's header (the lines before its first key); None without one.
fn hive_arch(text: &str) -> Result<Option<Arch>, String> {
    for l in text.lines().take(64) {
        let l = l.trim();
        if l.starts_with('[') {
            break;
        }
        if let Some(a) = l.strip_prefix("#arch=") {
            let a = a.trim().to_ascii_lowercase();
            return arch_named(&a).map(Some).ok_or_else(|| {
                let shown: String = a.chars().filter(char::is_ascii_graphic).take(32).collect();
                format!("its registry names an unknown architecture ({shown})")
            });
        }
    }
    Ok(None)
}

/// The architectures a CrossOver `cxbottle.conf` names in its `[Bottle]` section: its
/// `"WineArch"`, and the one its `"Template"` implies (64-bit templates end in `_64`, as
/// `win10_64`; `winxp` or `win7` are 32-bit). An unknown WineArch is an error.
fn cxbottle_arch(conf: &str) -> Result<(Option<Arch>, Option<Arch>), String> {
    let (mut in_bottle, mut arch, mut template) = (false, None, None);
    for l in conf.lines() {
        let l = l.trim();
        if l.starts_with('[') {
            in_bottle = l.eq_ignore_ascii_case("[bottle]");
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            continue;
        };
        if !in_bottle {
            continue;
        }
        let unquote = |s: &str| s.trim().trim_matches('"').trim().to_ascii_lowercase();
        match unquote(k).as_str() {
            "winearch" => arch = Some(unquote(v)),
            "template" => template = Some(unquote(v)),
            _ => {}
        }
    }
    let named = match arch.as_deref() {
        None | Some("") => None,
        Some(a) => Some(arch_named(a).ok_or("its cxbottle.conf names an unknown architecture")?),
    };
    let templ = template.filter(|t| t.starts_with("win")).map(|t| {
        if t.ends_with("_64") {
            Arch::Win64
        } else {
            Arch::Win32
        }
    });
    Ok((named, templ))
}

/// The bottle's architecture: its `system.reg` header (what Wine runs), else what CrossOver's
/// `cxbottle.conf` says. Switch on (`enabled`): it must be win32 or win64, an explicit WineArch
/// must agree with the header, and a bottle that names none (no `#arch` line, no cxbottle.conf)
/// is refused. Off: a 32-bit bottle is refused, and every other bottle is imported as before
/// (None).
fn arch_of(
    system_reg: &str,
    cxbottle: Option<&str>,
    enabled: bool,
) -> Result<Option<Arch>, String> {
    let hive = hive_arch(system_reg);
    let cx = cxbottle.map_or(Ok((None, None)), cxbottle_arch);
    if !enabled {
        let win32 = match &hive {
            Ok(Some(a)) => *a == Arch::Win32,
            _ => matches!(cx, Ok((Some(Arch::Win32), _) | (None, Some(Arch::Win32)))),
        };
        return if win32 {
            Err(
                "it is a 32-bit bottle, and importing 32-bit bottles is not turned on yet \
                 (VMMATE_IMPORT_WIN32=1)"
                    .into(),
            )
        } else {
            Ok(None)
        };
    }
    let (named, templ) = cx?;
    match hive? {
        Some(h) if named.is_some_and(|n| n != h) => {
            Err("its registry and its cxbottle.conf name different architectures".into())
        }
        Some(h) => Ok(Some(h)),
        None => match (named, templ) {
            (Some(n), Some(t)) if n != t => Err(
                "its cxbottle.conf names two architectures (WineArch and Template disagree)".into(),
            ),
            (Some(a), _) | (None, Some(a)) => Ok(Some(a)),
            (None, None) => Err(
                "its architecture is unknown (no #arch line in system.reg, no cxbottle.conf)"
                    .into(),
            ),
        },
    }
}

/// The engine's 8.3 names of `Program Files` and `Program Files (x86)`, as observed
/// (docs/specs/controller-short-names.md SN-1 to SN-3; `PROGRA~1` names nothing in a prefix).
const PF_WINE_SHORT: &str = "prog~fbu";
const X86_WINE_SHORT: &str = "Prog~5P2";

/// A 32-bit install's path string as the WoW64 environment holds it: `C:\Program Files` (the
/// folder or anything below it) to `C:\Program Files (x86)`, and `%ProgramFiles%` and
/// `%CommonProgramFiles%` to their `(x86)` forms, in any case. None when nothing changes.
/// The folder matches with either separator (`C:/Program Files/..`), and as Wine's 8.3 name
/// ([`PF_WINE_SHORT`]) or Windows' `PROGRA~1` (controller-short-names.md SN-4), which become
/// Wine's 8.3 name of the `(x86)` folder. It matches only directly after a `C:` root (SN-4b) and
/// only as a whole component (SN-4a): what follows is the end, a separator, a quote, a list
/// separator or a NUL, for a short form also a space, or for the long name a space before the
/// end of the string, a switch (`/` or `-` with a non-space after it: `/S`, `-q`), a double quote
/// or another drive path (`C:\Program Files /S`); never a longer folder name
/// (`C:\Program Files Foo`, `C:\Program Files - Copy`, `C:\Program Files (x86)`).
/// `system32` stays: the WoW64 file redirector maps it for 32-bit programs, as on Windows.
fn wow_path(s: &str) -> Option<String> {
    const VARS: [(&str, &str); 2] = [
        ("%programfiles%", "%ProgramFiles(x86)%"),
        ("%commonprogramfiles%", "%CommonProgramFiles(x86)%"),
    ];
    let ends =
        |n: Option<char>| n.is_none_or(|n| matches!(n, '\\' | '/' | '"' | '\'' | ';' | ',' | '\0'));
    let argument_after_space = |r: &str| {
        let t = r.trim_start_matches(' ');
        let b = t.as_bytes();
        t.is_empty()
            || b[0] == b'"'
            || (matches!(b[0], b'/' | b'-') && b.get(1).is_some_and(|c| !c.is_ascii_whitespace()))
            || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
    };
    let low = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len() + 8);
    let (mut i, mut changed) = (0, false);
    while let Some(c) = s[i..].chars().next() {
        let rest = &low[i..];
        if let Some(r) = rest
            .strip_prefix("c:")
            .and_then(|r| r.strip_prefix(['\\', '/']))
        {
            let at = i + 3;
            if let Some(after) = r.strip_prefix("program files")
                && (ends(after.chars().next())
                    || (after.starts_with(' ') && argument_after_space(after)))
            {
                let end = at + "program files".len();
                out.push_str(&s[i..end]);
                out.push_str(" (x86)");
                i = end;
                changed = true;
                continue;
            }
            // SN-4: Windows' PROGRA~1 names Program Files here too, written as SN-1's PROG~5P2
            if let Some(after) = r
                .strip_prefix(PF_WINE_SHORT)
                .or_else(|| r.strip_prefix("progra~1"))
                && (ends(after.chars().next()) || after.starts_with(' '))
            {
                out.push_str(&s[i..at]);
                out.push_str(X86_WINE_SHORT);
                i = at + PF_WINE_SHORT.len();
                changed = true;
                continue;
            }
        }
        if let Some((from, to)) = VARS.iter().find(|(f, _)| rest.starts_with(f)) {
            out.push_str(to);
            i += from.len();
            changed = true;
        } else {
            out.push(c);
            i += c.len_utf8();
        }
    }
    changed.then_some(out)
}

/// A shortcut's relative path (`..\..\Program Files\Acme\a.exe`) with the same move, when its
/// leading `..` components climb from `lnk_dir` (its `C:\` folder) exactly to the drive root.
fn wow_relative(lnk_dir: &str, rel: &str) -> Option<String> {
    let depth = lnk_dir
        .split('\\')
        .filter(|p| !p.is_empty())
        .count()
        .checked_sub(1)?;
    let mut parts: Vec<&str> = rel.split('\\').collect();
    let ups = parts.iter().take_while(|p| **p == "..").count();
    if ups != depth || !parts.get(ups)?.eq_ignore_ascii_case("program files") {
        return None;
    }
    parts[ups] = "Program Files (x86)";
    Some(parts.join("\\"))
}

/// The `Software\Classes` subtrees WoW64 keeps apart for 32-bit programs (Microsoft, "Registry
/// Keys Affected by WOW64", Windows 7 and later); the rest of Classes is shared by both views.
const WOW_CLASSES: &[&str] = &[
    "clsid",
    "directshow",
    "interface",
    "media type",
    "mediafoundation",
];

/// Where a 32-bit bottle's key goes in the WoW64 environment: the machine's `Software\X` into
/// `Software\Wow6432Node\X`, and its redirected Classes subtrees into
/// `Software\Classes\Wow6432Node\..`. None when the key stays where it is (all of the user's
/// hive: Wine shares only the machine's Classes\Wow6432Node and has no user-hive fallback; the
/// shared Classes; a key already below a `Wow6432Node`).
fn wow_key(key: &str, machine: bool) -> Option<String> {
    let low = key.to_ascii_lowercase();
    let at = "software\\".len();
    let rest = low.strip_prefix("software\\")?;
    let top = rest.split('\\').next().unwrap_or("");
    if top == "wow6432node" || top.is_empty() {
        return None;
    }
    if top == "classes" {
        // Wine shares only the machine's Classes\Wow6432Node (KEY_WOWSHARE): a user-hive
        // Wow6432Node would hide every shared per-user class from 32-bit programs
        if !machine {
            return None;
        }
        let at = at + "classes\\".len();
        let sub = low.get(at..)?.split('\\').next().unwrap_or("");
        return WOW_CLASSES
            .contains(&sub)
            .then(|| format!("{}Wow6432Node\\{}", &key[..at], &key[at..]));
    }
    machine.then(|| format!("{}Wow6432Node\\{}", &key[..at], &key[at..]))
}

/// UTF-16 [`wow_path`]; unchanged when it is not valid UTF-16.
fn wow_utf16(u: Vec<u16>) -> Vec<u16> {
    match String::from_utf16(&u).ok().as_deref().and_then(wow_path) {
        Some(s) => s.encode_utf16().collect(),
        None => u,
    }
}

/// How far the Start-menu walk ([`start_menu_links`]) goes. Suites (Office, Adobe, SDKs) keep
/// their shortcuts 2-6 folders deep and a few hundred in all; these bounds are far past that and
/// still stop a broken or hostile bottle within seconds.
struct WalkLimits {
    depth: usize,
    links: usize,
    entries: usize,
    time: std::time::Duration,
}

const WALK_LIMITS: WalkLimits = WalkLimits {
    depth: 16,
    links: 4096,
    entries: 65536,
    time: std::time::Duration::from_secs(30),
};

/// At most this many skipped shortcuts and folders are named in the result; the rest are counted.
const SKIPPED_SHOWN: usize = 100;

/// The Start-menu shortcuts to rebuild, and the ones left out: by `C:\` destination and reason.
struct Links {
    links: Vec<Copy>,
    skipped: Vec<(String, &'static str)>,
    skipped_total: usize,
}

impl Links {
    fn skip(&mut self, dest: &str, why: &'static str) {
        self.skipped_total += 1;
        if self.skipped.len() < SKIPPED_SHOWN {
            self.skipped.push((dest.to_string(), why));
        }
    }
}

/// What a planned Start-menu copy holds that is a shortcut: every `.lnk` below the copied
/// folders (or the copied file itself) with its `C:\` destination, no link followed, within
/// `lim`. What the limits leave out is named in `skipped` (a folder too deep, a shortcut past
/// the count, a folder or shortcut reached after the entry or time budget ran out), never
/// dropped silently.
fn start_menu_links(bottle_c: &Path, copies: &[Copy], lim: &WalkLimits) -> Links {
    struct Walk<'a> {
        root: &'a Path,
        lim: &'a WalkLimits,
        deadline: std::time::Instant,
        entries: usize,
        out: Links,
    }
    impl Walk<'_> {
        fn go(&mut self, src: &Path, dest: &str, depth: usize, dir: bool) {
            self.entries += 1;
            let stop = if self.entries > self.lim.entries {
                Some("the walk visited too many entries")
            } else if std::time::Instant::now() >= self.deadline {
                Some("the walk ran out of time")
            } else {
                None
            };
            if let Some(why) = stop {
                if dir || dest.to_ascii_lowercase().ends_with(".lnk") {
                    self.out.skip(dest, why);
                }
                return;
            }
            let Ok(m) = std::fs::symlink_metadata(src) else {
                return;
            };
            if m.is_file() && dest.to_ascii_lowercase().ends_with(".lnk") {
                if self.out.links.len() >= self.lim.links {
                    return self.out.skip(dest, "too many shortcuts");
                }
                self.out.links.push(Copy {
                    src: src.to_path_buf(),
                    dest: dest.to_string(),
                });
            } else if m.is_dir() && plain_dir(self.root, src) {
                if depth >= self.lim.depth {
                    return self.out.skip(dest, "folder too deep");
                }
                for (n, dir) in plain_entries(src) {
                    self.go(&src.join(&n), &format!("{dest}\\{n}"), depth + 1, dir);
                }
            }
        }
    }
    let mut w = Walk {
        root: bottle_c,
        lim,
        deadline: std::time::Instant::now() + lim.time,
        entries: 0,
        out: Links {
            links: vec![],
            skipped: vec![],
            skipped_total: 0,
        },
    };
    for c in copies {
        if c.dest
            .to_ascii_lowercase()
            .contains("\\start menu\\programs\\")
        {
            let dir = std::fs::symlink_metadata(&c.src).is_ok_and(|m| m.is_dir());
            w.go(&c.src, &c.dest, 0, dir);
        }
    }
    w.out
}

/// The file `p` (below `root`, whose open descriptor is `dir`) read through `dir`, never by
/// path: every folder opened from the one before with O_NOFOLLOW, the file too, and only a
/// regular file with one name and at most `cap` bytes. None otherwise.
fn read_below(dir: &std::os::fd::OwnedFd, root: &Path, p: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let names: Vec<&std::ffi::OsStr> = p
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|c| match c {
            std::path::Component::Normal(n) => Some(n),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (last, parents) = names.split_last()?;
    let open = |at: i32, name: &std::ffi::OsStr, flags: i32| {
        let n = std::ffi::CString::new(name.as_bytes()).ok()?;
        // SAFETY: `at` is an open directory descriptor, `n` is NUL-terminated.
        let fd =
            unsafe { libc::openat(at, n.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        // SAFETY: a descriptor just opened, owned here.
        (fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    };
    let mut cur: Option<std::os::fd::OwnedFd> = None;
    for n in parents {
        let at = cur.as_ref().map_or(dir.as_raw_fd(), |f| f.as_raw_fd());
        cur = Some(open(at, n, libc::O_RDONLY | libc::O_DIRECTORY)?);
    }
    let at = cur.as_ref().map_or(dir.as_raw_fd(), |f| f.as_raw_fd());
    let f = std::fs::File::from(open(at, last, libc::O_RDONLY | libc::O_NONBLOCK)?);
    let m = f.metadata().ok()?;
    if !m.is_file() || m.nlink() != 1 || m.len() > cap {
        return None;
    }
    let mut v = vec![];
    f.take(cap).read_to_end(&mut v).ok()?;
    Some(v)
}

/// What [`rewrite_lnk`] does with one fixed-size environment block.
enum Block {
    Keep,
    Drop,
    New(Vec<u8>),
}

/// An EnvironmentVariableDataBlock or IconEnvironmentDataBlock (MS-SHLLINK 2.5.4, 2.5.5: 260 ANSI
/// characters, then 260 UTF-16 ones) with [`wow_path`] on both strings.
fn rewrite_env_block(blk: &[u8]) -> Block {
    let (Some(ansi), Some(wide)) = (blk.get(8..268), blk.get(268..788)) else {
        return Block::Keep;
    };
    if blk.len() != 0x314 {
        return Block::Keep;
    }
    let a: String = ansi
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| char::from(c))
        .collect();
    let w: Vec<u16> = wide
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    let Ok(w) = String::from_utf16(&w) else {
        return Block::Keep;
    };
    let (na, nw) = (wow_path(&a), wow_path(&w));
    if na.is_none() && nw.is_none() {
        return Block::Keep;
    }
    let (a, w) = (na.unwrap_or(a), nw.unwrap_or(w));
    let w: Vec<u16> = w.encode_utf16().collect();
    if a.chars().count() >= 260 || w.len() >= 260 {
        return Block::Drop;
    }
    let mut out = blk[..8].to_vec();
    let mut a: Vec<u8> = a.chars().map(|c| u8::try_from(c).unwrap_or(b'?')).collect();
    a.resize(260, 0);
    out.extend_from_slice(&a);
    let mut wb: Vec<u8> = w.iter().flat_map(|u| u.to_le_bytes()).collect();
    wb.resize(520, 0);
    out.extend_from_slice(&wb);
    Block::New(out)
}

fn le32(b: &[u8], o: usize) -> Option<usize> {
    let s = b.get(o..o.checked_add(4)?)?;
    usize::try_from(u32::from_le_bytes([s[0], s[1], s[2], s[3]])).ok()
}

fn le16(b: &[u8], o: usize) -> Option<usize> {
    let s = b.get(o..o.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes([s[0], s[1]])))
}

/// A NUL-terminated ANSI string at `o`, its bytes kept as Latin-1 characters (lossless).
fn cstr_latin1(b: &[u8], o: usize) -> Option<String> {
    let s = b.get(o..)?;
    let n = s.iter().position(|&c| c == 0)?;
    Some(s[..n].iter().map(|&c| char::from(c)).collect())
}

/// A NUL-terminated UTF-16 string at `o`; None when unterminated or not valid UTF-16.
fn cstr_utf16(b: &[u8], o: usize) -> Option<String> {
    let s = b.get(o..)?;
    let u: Vec<u16> = s
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|&u| u != 0)
        .collect();
    if u.len() * 2 + 2 > s.len() {
        return None;
    }
    String::from_utf16(&u).ok()
}

/// A LinkInfo (MS-SHLLINK 2.3) whose local path [`wow_path`] changes, rebuilt with the new path
/// as its LocalBasePath (ANSI, and Unicode when its header has that field) and an empty suffix;
/// its VolumeID is kept, a network part dropped. None when the path does not change or the
/// structure is not one this reads.
fn rebuild_link_info(li: &[u8]) -> Option<Vec<u8>> {
    let header = le32(li, 4)?;
    let flags = le32(li, 8)?;
    if flags & 1 == 0 || !(header == 0x1c || (0x24..=0x100).contains(&header)) {
        return None;
    }
    let vol_at = le32(li, 12)?;
    let vol = li.get(vol_at..vol_at.checked_add(le32(li, vol_at)?)?)?;
    let join = |base: String, suffix: String| {
        if suffix.is_empty() || base.ends_with('\\') {
            base + &suffix
        } else {
            format!("{base}\\{suffix}")
        }
    };
    let ansi = join(
        cstr_latin1(li, le32(li, 16)?)?,
        cstr_latin1(li, le32(li, 24)?)?,
    );
    let wide = if header >= 0x24 {
        match (le32(li, 28)?, le32(li, 32)?) {
            (0, _) => None,
            (b, 0) => Some(cstr_utf16(li, b)?),
            (b, s) => Some(join(cstr_utf16(li, b)?, cstr_utf16(li, s)?)),
        }
    } else {
        None
    };
    let (na, nw) = (wow_path(&ansi), wide.as_deref().and_then(wow_path));
    if na.is_none() && nw.is_none() {
        return None;
    }
    let ansi = na.unwrap_or(ansi);
    let wide = nw.or(wide);
    let mut out = vec![0u8; header];
    let vol_at = out.len();
    out.extend_from_slice(vol);
    let base_at = out.len();
    out.extend(ansi.chars().map(|c| u8::try_from(c).unwrap_or(b'?')));
    out.push(0);
    let suffix_at = out.len();
    out.push(0);
    let mut wide_at = (0, 0);
    if let Some(w) = wide.filter(|_| header >= 0x24) {
        wide_at.0 = out.len();
        out.extend(w.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        wide_at.1 = out.len();
        out.extend([0, 0]);
    }
    let size = out.len();
    let mut put = |at: usize, v: usize| {
        out[at..at + 4].copy_from_slice(&u32::try_from(v).unwrap_or(0).to_le_bytes());
    };
    put(0, size);
    put(4, header);
    put(8, 1);
    put(12, vol_at);
    put(16, base_at);
    put(20, 0);
    put(24, suffix_at);
    if header >= 0x24 {
        put(28, wide_at.0);
        put(32, wide_at.1);
    }
    Some(out)
}

/// A Shell Link (MS-SHLLINK) of a 32-bit install rebuilt for the WoW64 environment (`lnk_dir` is
/// the `C:\` folder it lands in): its target ([`rebuild_link_info`]), relative path
/// ([`wow_relative`]), working folder, arguments and icon location rewritten. A changed target
/// drops the ID list (the shell then resolves the rebuilt path) and the extra blocks that point
/// into it or describe the old file, keeping the console, Darwin (installer) and shim blocks; the
/// two fixed-size environment blocks are rewritten in place, or dropped with their flag when the
/// new path does not fit. None when nothing changes or the bytes are not a well-formed link (it
/// then stays as copied).
fn rewrite_lnk(b: &[u8], lnk_dir: &str) -> Option<Vec<u8>> {
    const HEADER: usize = 0x4c;
    const ID_LIST: usize = 0x1;
    const LINK_INFO: usize = 0x2;
    const UNICODE: usize = 0x80;
    const EXP_STRING: usize = 0x200;
    const EXP_ICON: usize = 0x4000;
    if b.len() > 1 << 20 || le32(b, 0)? != HEADER || b.get(4..20)? != super::LNK_CLSID {
        return None;
    }
    let mut flags = le32(b, 0x14)?;
    let mut off = HEADER;
    let mut id_list = None;
    if flags & ID_LIST != 0 {
        let end = off.checked_add(2)?.checked_add(le16(b, off)?)?;
        id_list = Some(b.get(off..end)?);
        off = end;
    }
    let mut link_info = None;
    let mut target_moved = false;
    if flags & LINK_INFO != 0 {
        let end = off.checked_add(le32(b, off)?)?;
        let raw = b.get(off..end)?;
        if raw.len() < 0x1c {
            return None;
        }
        off = end;
        link_info = Some(match rebuild_link_info(raw) {
            Some(new) => {
                target_moved = true;
                new
            }
            None => raw.to_vec(),
        });
    }
    let unicode = flags & UNICODE != 0;
    let mut strings = vec![];
    let mut changed = target_moved;
    for (i, bit) in [0x4, 0x8, 0x10, 0x20, 0x40].into_iter().enumerate() {
        if flags & bit == 0 {
            continue;
        }
        let n = le16(b, off)?;
        off = off.checked_add(2)?;
        let len = if unicode { n.checked_mul(2)? } else { n };
        let raw = b.get(off..off.checked_add(len)?)?;
        off += len;
        let s = if unicode {
            let u: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(&u).ok()?
        } else {
            raw.iter().map(|&c| char::from(c)).collect()
        };
        let moved = match i {
            0 => None,
            1 => wow_relative(lnk_dir, &s),
            _ => wow_path(&s),
        };
        if moved.is_some() {
            changed = true;
            target_moved |= i == 1;
        }
        strings.push(moved.unwrap_or(s));
    }
    let mut extra = vec![];
    let mut env_blocks = vec![];
    loop {
        let size = le32(b, off)?;
        if size < 4 {
            break;
        }
        let blk = b.get(off..off.checked_add(size)?)?;
        off += size;
        let sig = le32(blk, 4)?;
        match sig {
            0xa000_0001 | 0xa000_0007 => env_blocks.push((sig, blk)),
            0xa000_0002 | 0xa000_0004 | 0xa000_0006 | 0xa000_0008 => extra.extend_from_slice(blk),
            _ if !target_moved => extra.extend_from_slice(blk),
            _ => {}
        }
    }
    for (sig, blk) in env_blocks {
        match rewrite_env_block(blk) {
            Block::Keep => extra.extend_from_slice(blk),
            Block::New(n) => {
                changed = true;
                extra.extend_from_slice(&n);
            }
            Block::Drop => {
                changed = true;
                flags &= !if sig == 0xa000_0001 {
                    EXP_STRING
                } else {
                    EXP_ICON
                };
            }
        }
    }
    if !changed {
        return None;
    }
    if target_moved {
        flags &= !ID_LIST;
    }
    let mut out = b[..HEADER].to_vec();
    out[0x14..0x18].copy_from_slice(&u32::try_from(flags).ok()?.to_le_bytes());
    if let Some(ids) = id_list.filter(|_| !target_moved) {
        out.extend_from_slice(ids);
    }
    if let Some(li) = link_info {
        out.extend_from_slice(&li);
    }
    for s in &strings {
        if unicode {
            let u: Vec<u16> = s.encode_utf16().collect();
            out.extend_from_slice(&u16::try_from(u.len()).ok()?.to_le_bytes());
            out.extend(u.iter().flat_map(|w| w.to_le_bytes()));
        } else {
            let a: Vec<u8> = s.chars().map(|c| u8::try_from(c).unwrap_or(b'?')).collect();
            out.extend_from_slice(&u16::try_from(a.len()).ok()?.to_le_bytes());
            out.extend_from_slice(&a);
        }
    }
    out.extend_from_slice(&extra);
    out.extend_from_slice(&[0; 4]);
    Some(out)
}

// ---------------------------------------------------------------- Whisky bottles

/// XML entities of a plist's text: the five named ones and numeric references. None for others.
fn unxml(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        let r = &rest[p + 1..];
        let end = r.find(';').filter(|&e| e <= 10)?;
        let ent = &r[..end];
        out.push(match ent {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let n = match ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    Some(h) => u32::from_str_radix(h, 16).ok()?,
                    None => ent.strip_prefix('#')?.parse().ok()?,
                };
                char::from_u32(n)?
            }
        });
        rest = &r[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// A reader of XML property lists (Whisky writes `Metadata.plist` and its program settings as
/// XML). No DTD, no external entity, at most 32 levels.
struct Plist<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> Plist<'a> {
    /// Past white space, the XML declaration, comments and the DOCTYPE.
    fn misc(&mut self) -> Option<()> {
        loop {
            let r = self.s.get(self.i..)?;
            let t = r.trim_start();
            self.i += r.len() - t.len();
            let end = if t.starts_with("<?") {
                "?>"
            } else if t.starts_with("<!--") {
                "-->"
            } else if t.starts_with("<!") {
                ">"
            } else {
                return Some(());
            };
            self.i += t.find(end)? + end.len();
        }
    }

    /// The next tag: its name, whether it closes, whether it closes itself.
    fn tag(&mut self) -> Option<(&'a str, bool, bool)> {
        self.misc()?;
        let s: &'a str = self.s;
        let r = s.get(self.i..)?.strip_prefix('<')?;
        let end = r.find('>')?;
        self.i += end + 2;
        let inner = &r[..end];
        let (closing, inner) = match inner.strip_prefix('/') {
            Some(x) => (true, x),
            None => (false, inner),
        };
        let (empty, inner) = match inner.strip_suffix('/') {
            Some(x) => (true, x),
            None => (false, inner),
        };
        Some((inner.split_whitespace().next()?, closing, empty))
    }

    /// Text up to the closing tag `name`.
    fn text(&mut self, name: &str) -> Option<String> {
        let r = self.s.get(self.i..)?;
        let end = r.find('<')?;
        let t = unxml(&r[..end])?;
        self.i += end;
        let (n, closing, _) = self.tag()?;
        (closing && n == name).then_some(t)
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > 32 {
            return None;
        }
        let (name, closing, empty) = self.tag()?;
        if closing {
            return None;
        }
        let text = |p: &mut Self| {
            if empty {
                Some(String::new())
            } else {
                p.text(name)
            }
        };
        match name {
            "plist" if !empty => {
                let v = self.value(depth + 1)?;
                let (n, c, _) = self.tag()?;
                (c && n == "plist").then_some(v)
            }
            "dict" => {
                let mut m = serde_json::Map::new();
                if empty {
                    return Some(Value::Object(m));
                }
                loop {
                    let (n, c, e) = self.tag()?;
                    if c && n == "dict" {
                        break;
                    }
                    if c || n != "key" {
                        return None;
                    }
                    let k = if e { String::new() } else { self.text("key")? };
                    let v = self.value(depth + 1)?;
                    m.insert(k, v);
                }
                Some(Value::Object(m))
            }
            "array" => {
                let mut v = vec![];
                if empty {
                    return Some(Value::Array(v));
                }
                loop {
                    let at = self.i;
                    let (n, c, _) = self.tag()?;
                    if c && n == "array" {
                        break;
                    }
                    self.i = at;
                    v.push(self.value(depth + 1)?);
                }
                Some(Value::Array(v))
            }
            "string" | "date" | "data" => text(self).map(Value::String),
            "integer" => {
                let t = text(self)?;
                Some(
                    t.trim()
                        .parse::<i64>()
                        .map_or(Value::String(t), Value::from),
                )
            }
            "real" => {
                let t = text(self)?;
                Some(
                    t.trim()
                        .parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map_or(Value::String(t), Value::Number),
                )
            }
            "true" | "false" => {
                if !empty {
                    let (n, c, _) = self.tag()?;
                    if !(c && n == name) {
                        return None;
                    }
                }
                Some(Value::Bool(name == "true"))
            }
            _ => None,
        }
    }
}

/// An XML property list as JSON (dict, array, string, integer, real, true/false; date and data
/// as strings). None for a binary plist or anything malformed.
fn parse_plist(xml: &str) -> Option<Value> {
    if xml.len() > 1 << 20 {
        return None;
    }
    let mut p = Plist { s: xml, i: 0 };
    let v = p.value(0)?;
    p.misc()?;
    (p.i == xml.len()).then_some(v)
}

/// A string from a bottle's metadata as vmmate shows it: no control or bidirectional-override
/// characters, at most `max`.
fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(max)
        .collect()
}

/// `%XX` escapes of a file URL's component decoded (invalid UTF-8 replaced).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(x)) => {
                out.push(x);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a Whisky bottle says about itself in its `Metadata.plist`: its name, Windows version and
/// pinned programs (by exe file name; the URLs are never opened), as the import result's
/// `source`. None when the bottle has no readable XML `Metadata.plist` (a link is not followed).
fn whisky_source(bottle: &Path) -> Option<Value> {
    let t = crate::guestfs::read_capped_one_link(bottle, &bottle.join("Metadata.plist"), 1 << 20)
        .ok()?;
    let v = parse_plist(std::str::from_utf8(&t).ok()?)?;
    const VERSIONS: &[&str] = &["winxp64", "win7", "win8", "win81", "win10", "win11"];
    let version = v["wineConfig"]["windowsVersion"]
        .as_str()
        .filter(|w| VERSIONS.contains(w));
    let pins: Vec<Value> = v["info"]["pins"]
        .as_array()
        .into_iter()
        .flatten()
        .take(64)
        .filter_map(|p| {
            let url = p["url"].as_str().or_else(|| p["url"]["relative"].as_str())?;
            let exe = percent_decode(url.rsplit('/').next()?);
            Some(json!({"name": clean(p["name"].as_str().unwrap_or(""), 256), "exe": clean(&exe, 256)}))
        })
        .collect();
    Some(json!({
        "kind": "whisky",
        "name": v["info"]["name"].as_str().map(|n| clean(n, 256)),
        "windows_version": version,
        "pins": pins,
    }))
}

/// Whisky's per-program settings (`Program Settings/<exe>.plist`): arguments, environment and
/// locale by lowercase exe file name. They become notes on the imported app; nothing applies them.
fn whisky_programs(bottle: &Path) -> std::collections::BTreeMap<String, Value> {
    let dir = bottle.join("Program Settings");
    let mut out = std::collections::BTreeMap::new();
    if !plain_dir(bottle, &dir) {
        return out;
    }
    for (n, is_dir) in plain_entries(&dir).into_iter().take(1024) {
        let Some(exe) = n
            .strip_suffix(".plist")
            .filter(|e| !is_dir && !e.is_empty())
        else {
            continue;
        };
        let Ok(t) = crate::guestfs::read_capped_one_link(bottle, &dir.join(&n), 256 << 10) else {
            continue;
        };
        let Some(v) = std::str::from_utf8(&t).ok().and_then(parse_plist) else {
            continue;
        };
        let env: serde_json::Map<String, Value> = v["environment"]
            .as_object()
            .into_iter()
            .flatten()
            .take(64)
            .filter_map(|(k, v)| Some((clean(k, 256), json!(clean(v.as_str()?, 4096)))))
            .collect();
        let args = v["arguments"]
            .as_str()
            .map_or(String::new(), |a| clean(a, 4096));
        let locale = v["locale"].as_str().map_or(String::new(), |l| clean(l, 64));
        if env.is_empty() && args.is_empty() && locale.is_empty() {
            continue;
        }
        out.insert(
            exe.to_ascii_lowercase(),
            json!({"arguments": args, "environment": env, "locale": locale}),
        );
    }
    out
}

/// `bytes` into a fresh owner-only file (nothing replaced, no link followed).
fn write_private(p: &Path, bytes: &[u8]) -> Res<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let _ = std::fs::remove_file(p);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(p)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| Failure::new("io", format!("write {}: {e}", p.display())))
}

// ---------------------------------------------------------------- the import

/// Copy, import, find (module docs). The environment is destroyed on any failure.
pub fn import(
    tools: &dyn AppTools,
    opts: &ImportOptions,
    cancel: &Cancel,
    say: &(dyn Fn(Value) + Sync),
) -> Res<Value> {
    let mac_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let bottle = checked(&opts.bottle, &opts.home, &mac_home).map_err(|why| {
        Failure::new("not_supported", format!("Can't import this bottle: {why}."))
    })?;
    if !opts.home.join("bases").join(&opts.base).is_dir() {
        return Err(Failure::new(
            "not_found",
            format!(
                "no Windows base {:?} (run `vmmate setup windows` first)",
                opts.base
            ),
        ));
    }
    let check = || {
        if cancel.is_cancelled() {
            Err(Failure::new("cancelled", "cancelled; nothing was kept"))
        } else {
            Ok(())
        }
    };
    // the bottle's hives, read once (its architecture, the registry import, the system-folder DLLs)
    let hive = |file: &str| {
        crate::guestfs::read_capped_one_link(&bottle, &bottle.join(file), 256 << 20)
            .ok()
            .map(|t| String::from_utf8_lossy(&t).into_owned())
    };
    let hives = [hive("system.reg"), hive("user.reg")];
    let enabled = opts.win32;
    let cxbottle =
        crate::guestfs::read_capped_one_link(&bottle, &bottle.join("cxbottle.conf"), 1 << 20)
            .ok()
            .map(|t| String::from_utf8_lossy(&t).into_owned());
    let arch = arch_of(
        hives[0].as_deref().unwrap_or(""),
        cxbottle.as_deref(),
        enabled,
    )
    .map_err(|why| Failure::new("not_supported", format!("Can't import this bottle: {why}.")))?;
    let win32 = arch == Some(Arch::Win32);
    let whisky = enabled.then(|| (whisky_source(&bottle), whisky_programs(&bottle)));
    let e = tools.call("env_create", json!({"base": opts.base}))?;
    let env = e["env"]
        .as_str()
        .ok_or_else(|| Failure::new("io", "env_create returned no env id"))?
        .to_string();
    let dir = PathBuf::from(e["dir"].as_str().unwrap_or_default());
    let r = (|| -> Res<Value> {
        check()?;
        say(json!({"step": "environment", "env": env, "base": opts.base}));
        let (bottle_fd, bottle_c) = pinned_drive_c(&bottle, &opts.home).map_err(|why| {
            Failure::new("not_supported", format!("Can't import this bottle: {why}."))
        })?;
        let env_c = dir.join("drive_c");
        let before = super::shortcuts(&dir);
        let hives_before: BTreeSet<String> =
            super::hives(&dir).into_iter().map(|u| u.key).collect();
        let registered = hives
            .iter()
            .flatten()
            .map(|t| t.to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join("\n");
        let copies = plan(&bottle_c, &env_c, arch.unwrap_or(Arch::Win64))
            .into_iter()
            .filter(|c| system_dll_registered(&c.dest, &registered))
            .collect::<Vec<_>>();
        say(json!({"step": "copying", "items": copies.len()}));
        for c in &copies {
            check()?;
            tools.call(
                "install",
                // the copy reads only what its own descriptor names inside drive_c
                json!({"env": env, "path": c.src.to_string_lossy(), "dest": c.dest,
                       "within": bottle_c.to_string_lossy()}),
            )?;
        }
        let tmp = opts.home.join("tmp");
        // a 32-bit bottle's Start-menu shortcuts that name Program Files, rebuilt from the bottle's
        // bytes and installed over their copies
        let mut shortcuts = None;
        if win32 {
            let mut rebuilt = 0;
            let mut found = start_menu_links(&bottle_c, &copies, &WALK_LIMITS);
            for (i, l) in std::mem::take(&mut found.links).iter().enumerate() {
                check()?;
                let Some(b) = read_below(&bottle_fd, &bottle_c, &l.src, 1 << 20) else {
                    found.skip(&l.dest, "not a plain file of at most 1 MiB");
                    continue;
                };
                let dir = l.dest.rsplit_once('\\').map_or("C:", |x| x.0);
                let Some(new) = rewrite_lnk(&b, dir) else {
                    continue;
                };
                std::fs::create_dir_all(&tmp)
                    .map_err(|e| Failure::new("io", format!("create {}: {e}", tmp.display())))?;
                let f = tmp.join(format!("import-{env}-{i}.lnk"));
                write_private(&f, &new)?;
                let r = tools.call(
                    "install",
                    json!({"env": env, "path": f.to_string_lossy(), "dest": l.dest}),
                );
                let _ = std::fs::remove_file(&f);
                r?;
                rebuilt += 1;
            }
            say(json!({"step": "shortcuts", "rebuilt": rebuilt, "skipped": found.skipped_total}));
            shortcuts = Some(found);
        }
        // the registry, converted on the host (the bottle's files are only read)
        let (from, to) = (
            user_of(&bottle_c).unwrap_or_default(),
            user_of(&env_c).unwrap_or_default(),
        );
        let mut body = String::new();
        let mut keys = 0;
        // the environment's own COM registrations, both hives: HKEY_CLASSES_ROOT merges
        // HKCU\Software\Classes over HKLM's, so a user-hive key may not shadow a machine one
        let mut base = BTreeSet::new();
        for file in ["system.reg", "user.reg"] {
            if let Ok(t) = crate::guestfs::read_capped_one_link(&dir, &dir.join(file), 256 << 20) {
                base.extend(class_units(&String::from_utf8_lossy(&t)));
            }
        }
        for (text, root) in hives
            .iter()
            .zip(["HKEY_LOCAL_MACHINE", "HKEY_CURRENT_USER"])
        {
            if let Some(t) = text {
                let (b, k) = convert(t, root, &from, &to, &base, win32, enabled);
                body.push_str(&b);
                keys += k;
            }
        }
        if keys > 0 {
            check()?;
            say(json!({"step": "registry", "keys": keys}));
            std::fs::create_dir_all(&tmp)
                .map_err(|e| Failure::new("io", format!("create {}: {e}", tmp.display())))?;
            let regf = tmp.join(format!("import-{env}.reg"));
            // the bottle's vendor keys (licence keys among them): owner-only, a fresh file, no link
            write_private(&regf, &regedit_file(&body))?;
            let dest = BOTTLE_REG;
            let r = tools.call(
                "install",
                json!({"env": env, "path": regf.to_string_lossy(), "dest": dest}),
            );
            let _ = std::fs::remove_file(&regf);
            r?;
            let ran = tools.call(
                "run",
                json!({"env": env, "exe": REGEDIT, "args": ["/s", dest], "timeout_ms": 300000}),
            );
            // the converted keys (licence keys among them) do not stay in the environment
            let imp = dir.join("drive_c/vmmate/import");
            if let Ok(fd) = crate::guestfs::open_dir(&dir, &imp) {
                let _ = crate::guestfs::unlink_in(&fd, "bottle.reg", &imp.join("bottle.reg"));
            }
            let ran = ran?;
            if ran["exit_code"].as_i64() != Some(0) {
                return Err(Failure::new(
                    "installer_failed",
                    format!(
                        "The bottle's registry settings could not be imported (regedit exit {}).",
                        ran["exit_code"]
                    ),
                ));
            }
        }
        say(json!({"step": "finding"}));
        tools.call("stop", json!({"env": env}))?;
        let new: BTreeSet<String> = super::shortcuts(&dir)
            .difference(&before)
            .cloned()
            .collect();
        let mut found: Vec<Found> = super::from_shortcuts(&dir, &new);
        if found.is_empty() {
            let added: Vec<super::Uninstall> = super::hives(&dir)
                .into_iter()
                .filter(|u| !hives_before.contains(&u.key))
                .collect();
            found = super::from_uninstall(&dir, &added);
        }
        if found.is_empty() {
            return Err(Failure::new(
                "nothing_installed",
                "The bottle has no app VMMate can open (no Start-menu shortcut or Uninstall entry).",
            ));
        }
        let mut apps =
            super::app_entries(&opts.home, &env, &dir, &found, &mut Default::default(), say);
        if let Some((_, programs)) = &whisky {
            for a in &mut apps {
                let exe = a["exe"].as_str().unwrap_or("");
                let file = exe.rsplit('\\').next().unwrap_or(exe).to_ascii_lowercase();
                if let Some(notes) = programs.get(&file) {
                    a["whisky"] = notes.clone();
                }
            }
        }
        super::write_record(&opts.home, &env, &apps);
        let mut done = json!({"env": env, "kind": "import", "apps": apps, "copied": copies.len(), "registry_keys": keys});
        if enabled {
            done["arch"] = json!(if win32 { "win32" } else { "win64" });
        }
        if let Some((Some(source), _)) = &whisky {
            done["source"] = source.clone();
        }
        if let Some(s) = shortcuts.filter(|s| s.skipped_total > 0) {
            done["shortcuts_skipped"] = s
                .skipped
                .iter()
                .map(|(path, why)| json!({"path": path, "why": why}))
                .collect();
            done["shortcuts_skipped_total"] = json!(s.skipped_total);
        }
        Ok(done)
    })();
    if r.is_err() {
        let _ = tools.call("env_destroy", json!({"env": env}));
    }
    r
}

pub fn cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    let usage = |m: &str| {
        eprintln!("vmmate apps import: {m}\n{}", super::CLI_USAGE);
        2
    };
    let (mut bottle, mut base, mut json_out) = (None::<PathBuf>, None::<String>, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json_out = true,
            "--base" => match it.next() {
                Some(b) => base = Some(b.clone()),
                None => return usage("--base needs a value"),
            },
            f if bottle.is_none() && !f.starts_with("--") => {
                bottle = Some(crate::grants::absolute(Path::new(f)))
            }
            o => return usage(&format!("unknown argument {o:?}")),
        }
    }
    let Some(bottle) = bottle else {
        return usage("missing the bottle folder");
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => {
            let f = Failure::from(e);
            println!("{}", json!({"error": f.json()}));
            return 1;
        }
    };
    let defaulted = base.is_none();
    let chosen = base.unwrap_or_else(|| crate::setup::DEFAULT_WINDOWS_BASE.to_string());
    // refused before the bottle is copied, not at the import's registry step
    let allowed = crate::trial::check(&crate::default_home(), false, "launch", &json!({}))
        .and_then(|()| {
            if defaulted {
                rt.check_person_default_base(&chosen)?;
            }
            Ok(())
        });
    if let Err(e) = allowed {
        let f = Failure::from(e);
        if json_out {
            println!("{}", json!({"error": f.json()}));
        } else {
            eprintln!("vmmate apps import: {} ({})", f.message, f.kind);
        }
        return 1;
    }
    let opts = ImportOptions {
        bottle,
        base: chosen,
        home: crate::default_home(),
        win32: win32_import_enabled(),
    };
    let tools = Forwarding {
        rt: &rt,
        home: opts.home.clone(),
    };
    let emit = |v: Value| {
        if json_out {
            println!("{v}");
        } else if let Some(s) = v["step"].as_str() {
            println!("{s}");
        }
    };
    match import(&tools, &opts, &Cancel::with_sigint(), &emit) {
        Ok(v) => {
            if json_out {
                println!("{}", json!({"result": v}));
            } else {
                println!(
                    "imported into environment {}:",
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
            if json_out {
                println!("{}", json!({"error": f.json()}));
            } else {
                eprintln!("vmmate apps import: {} ({})", f.message, f.kind);
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_conversion() {
        let text = r#"WINE REGISTRY Version 2
;; All keys relative to \\Machine
#arch=win64

[Software\\Wine\\Drivers] 1700000000
"Audio"="coreaudio"

[Software\\Acme\\Editor] 1700000000
#time=1da
@="Acme"
"Path"="C:\\users\\crossover\\AppData\\Roaming\\Acme"
"Q"="say \"hi\"\x00e9"
"N"=dword:00000010
"B"=hex:01,02,\
  03
"E"=str(2):"%ProgramFiles%\\Acme"
"M"=str(7):"a\0b\0"
"Bad"=bogus

[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Acme] 1700000000
"DisplayName"="Acme Editor"

[Software\\Microsoft\\Windows\\CurrentVersion\\Run] 1700000000
"x"="y"
"#;
        let (out, keys) = convert(
            text,
            "HKEY_LOCAL_MACHINE",
            "crossover",
            "anna",
            &BTreeSet::new(),
            false,
            false,
        );
        assert_eq!(keys, 2, "{out}");
        assert!(out.contains("[HKEY_LOCAL_MACHINE\\Software\\Acme\\Editor]"));
        assert!(out.contains(
            "[HKEY_LOCAL_MACHINE\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Acme]"
        ));
        assert!(!out.contains("Wine") && !out.contains("\\Run]"), "{out}");
        assert!(out.contains("\"N\"=dword:00000010"));
        assert!(out.contains("\"B\"=hex:01,02,03"), "{out}");
        assert!(!out.contains("Bad"));
        let hexof = |s: &str| utf16_hex(&s.encode_utf16().collect::<Vec<_>>(), true);
        assert!(
            out.contains(&format!(
                "\"Path\"=hex(1):{}",
                hexof("C:\\users\\anna\\AppData\\Roaming\\Acme")
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!("\"Q\"=hex(1):{}", hexof("say \"hi\"é"))),
            "{out}"
        );
        assert!(out.contains(&format!("\"E\"=hex(2):{}", hexof("%ProgramFiles%\\Acme"))));
        assert!(out.contains(&format!("\"M\"=hex(7):{}", hexof("a\0b\0"))));
        assert!(out.contains(&format!("@=hex(1):{}", hexof("Acme"))));
    }

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("vmm-imp-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn plan_copies_what_the_environment_lacks_and_follows_no_link() {
        let t = tmp("plan");
        let b = t.join("bottle/drive_c");
        let e = t.join("env/drive_c");
        for d in [
            "Program Files/Acme",
            "Program Files/Common Files/x",
            "Program Files/Internet Explorer",
            "GOG Games/Game",
            "windows/system32",
            "users/crossover/AppData/Roaming/Acme",
            "users/crossover/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Acme",
            "ProgramData/Microsoft/Windows/Start Menu/Programs/Tool",
        ] {
            std::fs::create_dir_all(b.join(d)).unwrap();
        }
        for d in [
            "Program Files/Internet Explorer",
            "windows",
            "users/anna/AppData/Roaming",
            "users/Public",
            "ProgramData/Microsoft/Windows/Start Menu/Programs",
        ] {
            std::fs::create_dir_all(e.join(d)).unwrap();
        }
        let outside = tmp("outside");
        std::os::unix::fs::symlink(&outside, b.join("Program Files/Linked")).unwrap();
        std::os::unix::fs::symlink(&outside, b.join("users/crossover/Documents")).unwrap();
        let p = plan(&b, &e, Arch::Win64);
        let dests: Vec<&str> = p.iter().map(|c| c.dest.as_str()).collect();
        assert!(dests.contains(&"C:\\Program Files\\Acme"), "{dests:?}");
        assert!(dests.contains(&"C:\\GOG Games"));
        assert!(dests.contains(&"C:\\users\\anna\\AppData\\Roaming\\Acme"));
        assert!(dests.contains(&"C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Tool"));
        assert!(
            !dests.iter().any(|d| d.contains("Linked")
                || d.contains("Internet Explorer")
                || d.contains("Common Files")),
            "{dests:?}"
        );
        assert!(
            !dests
                .iter()
                .any(|d| d.contains("windows") || d.contains("Documents"))
        );
        let _ = std::fs::remove_dir_all(&t);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn refusals() {
        let t = tmp("refuse");
        let home = t.join("home");
        let mac = t.join("mac");
        let b = t.join("Bottles/Steam");
        std::fs::create_dir_all(b.join("drive_c")).unwrap();
        assert!(refuse(&b, &home, &mac).unwrap().contains("Wine prefix"));
        std::fs::write(b.join("system.reg"), b"WINE REGISTRY Version 2\n").unwrap();
        assert_eq!(refuse(&b, &home, &mac), None);
        assert!(
            refuse(
                &mac.join("Library/Containers/com.isaacmarovitz.Whisky/Bottles/1"),
                &home,
                &mac
            )
            .unwrap()
            .contains("container")
        );
        assert!(
            refuse(&home.join("envs/x"), &home, &mac)
                .unwrap()
                .contains("VMMate")
        );
        let l = t.join("link");
        std::os::unix::fs::symlink(&b, &l).unwrap();
        assert!(refuse(&l, &home, &mac).unwrap().contains("link"));
        // a link in a parent folder is resolved and the rules hold on the target, which is never
        // looked inside; `..` is refused outright
        let cont = mac.join("Library/Containers/com.x/Data");
        std::fs::create_dir_all(&cont).unwrap();
        std::os::unix::fs::symlink(&cont, t.join("via")).unwrap();
        assert!(
            refuse(&t.join("via/Bottles/1"), &home, &mac)
                .unwrap()
                .contains("container")
        );
        let b = t.join("Bottles/Other");
        std::fs::create_dir_all(b.join("drive_c")).unwrap();
        std::fs::write(b.join("system.reg"), b"WINE REGISTRY Version 2\n").unwrap();
        std::os::unix::fs::symlink(t.join("Bottles"), t.join("bl")).unwrap();
        assert_eq!(
            checked(&t.join("bl/Other"), &home, &mac).unwrap(),
            std::fs::canonicalize(&b).unwrap()
        );
        assert!(
            refuse(&t.join("x/../Bottles/Steam"), &home, &mac)
                .unwrap()
                .contains("..")
        );
        // privacy-guarded folders and other volumes, and case or firmlink spellings
        for g in [
            "Documents/b",
            "Desktop/b",
            "Downloads/b",
            "Library/Mobile Documents/b",
        ] {
            assert!(
                refuse(&mac.join(g), &home, &mac)
                    .unwrap()
                    .contains("permission"),
                "{g}"
            );
        }
        assert!(
            refuse(Path::new("/Volumes/Ext/b"), &home, &mac)
                .unwrap()
                .contains("permission")
        );
        assert!(
            refuse(&mac.join("library/CONTAINERS/x"), &home, &mac)
                .unwrap()
                .contains("container")
        );
        let fl = Path::new("/System/Volumes/Data").join(mac.strip_prefix("/").unwrap());
        assert!(
            refuse(&fl.join("Library/Containers/x"), &home, &mac)
                .unwrap()
                .contains("container")
        );
        // the install `within` check (F_GETPATH spelling against the canonical folder)
        assert!(crate::grants::path_within(
            Path::new("/System/Volumes/Data/Users/A/b/drive_c/x"),
            Path::new("/users/a/b/drive_c"),
            false
        ));
        assert!(!crate::grants::path_within(
            Path::new("/Users/A/Documents/x"),
            Path::new("/Users/A/b/drive_c"),
            false
        ));
        assert!(!crate::grants::path_within(
            Path::new("/a/B"),
            Path::new("/a/b"),
            true
        ));
        // a link inside drive_c on the way to a copied folder: nothing below it is planned
        let ext = t.join("outside");
        std::fs::create_dir_all(ext.join("App")).unwrap();
        std::os::unix::fs::symlink(&ext, b.join("drive_c/Program Files")).unwrap();
        let env_c = t.join("envc");
        std::fs::create_dir_all(&env_c).unwrap();
        assert!(plan(&b.join("drive_c"), &env_c, Arch::Win64).is_empty());

        // always-offline list: without a list, oversized or linked cxbottle.conf is allowed
        let mk_bottle = |p: &Path| {
            std::fs::create_dir_all(p.join("drive_c")).unwrap();
            std::fs::write(p.join("system.reg"), b"WINE REGISTRY Version 2\n").unwrap();
        };
        let big = t.join("Bottles/BigConf");
        mk_bottle(&big);
        std::fs::write(big.join("cxbottle.conf"), vec![b'x'; (1 << 20) + 1]).unwrap();
        assert_eq!(refuse(&big, &home, &mac), None);

        let linked_conf = t.join("Bottles/LinkedConf");
        mk_bottle(&linked_conf);
        let conf_target = t.join("real-conf.txt");
        std::fs::write(&conf_target, b"[Bottle]\n").unwrap();
        std::os::unix::fs::symlink(&conf_target, linked_conf.join("cxbottle.conf")).unwrap();
        assert_eq!(refuse(&linked_conf, &home, &mac), None);

        let listed_path = t.join("Bottles/My Offline Tool");
        mk_bottle(&listed_path);
        let via_target = t.join("Offline-Tool-Parent/Sub/Inner");
        mk_bottle(&via_target);
        std::os::unix::fs::symlink(t.join("Offline-Tool-Parent/Sub"), t.join("via-plain")).unwrap();
        let conf_match = t.join("Bottles/Unrelated");
        mk_bottle(&conf_match);
        std::fs::write(
            conf_match.join("cxbottle.conf"),
            b"[Bottle]\n\"Description\" = \"My Offline Tool\"\n",
        )
        .unwrap();
        let plain = t.join("Bottles/Plain");
        mk_bottle(&plain);
        assert_eq!(refuse(&listed_path, &home, &mac), None);
        assert_eq!(refuse(&t.join("via-plain/Inner"), &home, &mac), None);
        assert_eq!(refuse(&conf_match, &home, &mac), None);

        // write a valid always-offline list
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&home).unwrap();
            let list_path = home.join(crate::alwaysoffline::FILE);
            std::fs::write(&list_path, br#"{"words":["offline tool","offline-tool"]}"#).unwrap();
            std::fs::set_permissions(&list_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(
            refuse(&listed_path, &home, &mac).as_deref(),
            Some("it is on your list of programs that always stay offline")
        );
        assert_eq!(
            refuse(&t.join("via-plain/Inner"), &home, &mac).as_deref(),
            Some("it is on your list of programs that always stay offline")
        );
        assert_eq!(
            refuse(&conf_match, &home, &mac).as_deref(),
            Some("it is on your list of programs that always stay offline")
        );
        assert!(refuse(&big, &home, &mac).is_some());
        assert!(refuse(&linked_conf, &home, &mac).is_some());
        assert_eq!(refuse(&plain, &home, &mac), None);
        assert_eq!(
            path_refusal(&listed_path, &home).as_deref(),
            Some("it is on your list of programs that always stay offline")
        );
        assert_eq!(path_refusal(&plain, &home), None);

        // damaged list refuses every import and every within path
        {
            use std::os::unix::fs::PermissionsExt;
            let list_path = home.join(crate::alwaysoffline::FILE);
            std::fs::write(&list_path, b"{").unwrap();
            std::fs::set_permissions(&list_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let damaged_msg = "your list of programs that always stay offline (always-offline.json) can't be read; fix it, then import";
        assert_eq!(refuse(&plain, &home, &mac).as_deref(), Some(damaged_msg));
        assert_eq!(path_refusal(&plain, &home).as_deref(), Some(damaged_msg));

        // removing the list restores previous behavior
        std::fs::remove_file(home.join(crate::alwaysoffline::FILE)).unwrap();
        assert_eq!(refuse(&plain, &home, &mac), None);
        assert_eq!(refuse(&big, &home, &mac), None);
        assert_eq!(refuse(&linked_conf, &home, &mac), None);
        assert_eq!(path_refusal(&plain, &home), None);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn classes_are_imported_per_unit_and_never_over_the_environments() {
        let base = class_units(
            "[Software\\\\Classes\\\\CLSID\\\\{0000-wine}\\\\InprocServer32] 1\n[Software\\\\Classes\\\\.txt] 1\n[Software\\\\Classes\\\\*\\\\shellex] 1\n",
        );
        assert!(base.contains("clsid\\{0000-wine}") && base.contains(".txt") && base.contains("*"));
        let text = r#"WINE REGISTRY Version 2
[Software\\Classes\\CLSID\\{0000-wine}\\InprocServer32] 1
@="C:\\windows\\system32\\other.dll"
[Software\\Classes\\CLSID\\{1111-acme}\\InprocServer32] 1
@="C:\\windows\\system32\\acme.ocx"
"ThreadingModel"="Apartment"
[Software\\Classes\\TypeLib\\{2222-acme}\\1.0\\0\\win32] 1
@="C:\\windows\\system32\\acme.ocx"
[Software\\Classes\\.acme] 1
@="Acme.Document"
[Software\\Classes\\Acme.Document\\shell\\open\\command] 1
@="\"C:\\Program Files\\Acme\\acme.exe\" \"%1\""
[Software\\Classes\\.txt] 1
@="Acme.Document"
[Software\\Classes\\*\\shellex\\ContextMenuHandlers\\Acme] 1
@="{1111-acme}"
[Software\\Classes\\CLSID] 1
[Software\\Classes\\Wine\\x] 1
[Software\\Classes\\Wow6432Node\\CLSID\\{3333-acme}] 1
@="x"
"#;
        let (out, keys) = convert(text, "HKEY_LOCAL_MACHINE", "a", "b", &base, false, false);
        assert_eq!(keys, 5, "{out}");
        for k in [
            "CLSID\\{1111-acme}\\InprocServer32]",
            "TypeLib\\{2222-acme}",
            "Classes\\.acme]",
            "Acme.Document\\shell",
            "Wow6432Node\\CLSID\\{3333-acme}]",
        ] {
            assert!(out.contains(k), "{k}: {out}");
        }
        for k in [
            "{0000-wine}",
            "Classes\\.txt]",
            "Classes\\*",
            "Classes\\CLSID]",
            "Classes\\Wine",
        ] {
            assert!(!out.contains(k), "{k}: {out}");
        }
    }

    #[test]
    fn system_folder_dlls_go_only_when_the_bottles_registry_names_them() {
        let reg = r#"[software\\classes\\clsid\\{1}\\inprocserver32] 1
@="c:\\windows\\syswow64\\acmegrid.dll"
[software\\classes\\clsid\\{2}\\inprocserver32] 1
@="vbhelper.dll""#;
        let ok = |d: &str| system_dll_registered(d, reg);
        assert!(ok("C:\\windows\\syswow64\\AcmeGrid.dll"));
        assert!(ok("C:\\windows\\system32\\vbhelper.dll"));
        // CrossOver's own shims (nvapi64, atiadlxx) are not COM servers: left behind
        assert!(!ok("C:\\windows\\system32\\nvapi64.dll"));
        assert!(
            !ok("C:\\windows\\system32\\grid.dll"),
            "a name inside another name"
        );
        // OCX and type libraries, and everything outside the system folders, go as planned
        assert!(ok("C:\\windows\\syswow64\\mscomctl.ocx"));
        assert!(ok("C:\\Program Files\\Acme\\acme.dll"));
    }

    #[test]
    fn system_folder_com_servers_the_environment_lacks_are_copied() {
        let t = tmp("sys32");
        let b = t.join("bottle/drive_c");
        let e = t.join("env/drive_c");
        for d in [&b, &e] {
            std::fs::create_dir_all(d.join("windows/system32")).unwrap();
            std::fs::create_dir_all(d.join("windows/syswow64")).unwrap();
        }
        let mut stub = b"MZ".to_vec();
        stub.extend_from_slice(&[0u8; 62]);
        stub.extend_from_slice(b"Wine placeholder DLL");
        std::fs::write(b.join("windows/syswow64/mscomctl.ocx"), b"MZ real").unwrap();
        std::fs::write(b.join("windows/system32/cxonly.dll"), &stub).unwrap();
        std::fs::write(b.join("windows/system32/kernel32.dll"), b"MZ k").unwrap();
        std::fs::write(e.join("windows/system32/KERNEL32.dll"), b"MZ ours").unwrap();
        std::fs::write(b.join("windows/system32/notes.txt"), b"MZ").unwrap();
        std::fs::write(b.join("windows/system32/fake.dll"), b"not pe").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", b.join("windows/system32/link.dll")).unwrap();
        let p = plan(&b, &e, Arch::Win64);
        let dests: Vec<&str> = p.iter().map(|c| c.dest.as_str()).collect();
        assert_eq!(
            dests,
            vec!["C:\\windows\\syswow64\\mscomctl.ocx"],
            "{dests:?}"
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    // ------------------------------------------------ 32-bit bottles and Whisky (R3)

    #[test]
    fn architecture_and_the_switch() {
        let reg = |a: &str| {
            format!(
                "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n{a}\n\n[Software] 1\n#arch=win32\n"
            )
        };
        assert_eq!(hive_arch(&reg("#arch=win32")), Ok(Some(Arch::Win32)));
        assert_eq!(hive_arch(&reg("#arch=win64")), Ok(Some(Arch::Win64)));
        assert_eq!(
            hive_arch(&reg("")),
            Ok(None),
            "an #arch below a key is not the header's"
        );
        assert!(hive_arch(&reg("#arch=arm64")).is_err());
        let cx = |body: &str| {
            cxbottle_arch(&format!(
                "[Bottle]\n{body}\n[EnvironmentVariables]\n\"WineArch\" = \"win64\"\n"
            ))
        };
        assert_eq!(
            cx("\"Template\" = \"winxp\""),
            Ok((None, Some(Arch::Win32)))
        );
        assert_eq!(cx("\"Template\" = \"win7\""), Ok((None, Some(Arch::Win32))));
        assert_eq!(
            cx("\"Template\" = \"win10_64\""),
            Ok((None, Some(Arch::Win64)))
        );
        assert_eq!(
            cx("\"WineArch\" = \"win32\"\n\"Template\" = \"win7\""),
            Ok((Some(Arch::Win32), Some(Arch::Win32)))
        );
        assert!(cx("\"WineArch\" = \"x86\"").is_err());
        assert_eq!(
            cx("\"Description\" = \"x\""),
            Ok((None, None)),
            "only the [Bottle] section counts"
        );
        let (w32, w64, none) = (reg("#arch=win32"), reg("#arch=win64"), reg(""));
        let xp = Some("[Bottle]\n\"Template\" = \"winxp\"\n");
        let arch32 = Some("[Bottle]\n\"WineArch\" = \"win32\"\n");
        let both = Some("[Bottle]\n\"WineArch\" = \"win32\"\n\"Template\" = \"win10_64\"\n");
        // switch off: today's import, except that a 32-bit bottle is refused; the header wins
        assert!(arch_of(&w32, None, false).unwrap_err().contains("32-bit"));
        assert!(arch_of(&none, xp, false).unwrap_err().contains("32-bit"));
        assert_eq!(
            arch_of(&w64, xp, false),
            Ok(None),
            "a template name never overrides the header"
        );
        assert_eq!(arch_of(&w64, None, false), Ok(None));
        assert_eq!(arch_of(&none, None, false), Ok(None));
        assert_eq!(arch_of(&reg("#arch=arm64"), None, false), Ok(None));
        // switch on: named and agreeing, or refused
        assert_eq!(arch_of(&w32, xp, true), Ok(Some(Arch::Win32)));
        assert_eq!(arch_of(&w64, None, true), Ok(Some(Arch::Win64)));
        assert_eq!(arch_of(&none, xp, true), Ok(Some(Arch::Win32)));
        assert!(arch_of(&none, None, true).unwrap_err().contains("unknown"));
        assert_eq!(arch_of(&w64, xp, true), Ok(Some(Arch::Win64)));
        assert!(
            arch_of(&w64, arch32, true)
                .unwrap_err()
                .contains("different")
        );
        assert!(arch_of(&none, both, true).unwrap_err().contains("disagree"));
        assert!(arch_of(&reg("#arch=arm64"), None, true).is_err());
    }

    #[test]
    fn wow64_paths_and_keys() {
        let w = |s: &str| wow_path(s);
        assert_eq!(
            w("C:\\Program Files\\Acme\\a.exe").as_deref(),
            Some("C:\\Program Files (x86)\\Acme\\a.exe")
        );
        assert_eq!(
            w("c:\\PROGRAM FILES").as_deref(),
            Some("c:\\PROGRAM FILES (x86)")
        );
        assert_eq!(
            w("\"C:\\Program Files\\A\\u.exe\" /x \"C:\\Program Files\\A\\log\"").as_deref(),
            Some("\"C:\\Program Files (x86)\\A\\u.exe\" /x \"C:\\Program Files (x86)\\A\\log\"")
        );
        assert_eq!(
            w("%ProgramFiles%\\A;%COMMONPROGRAMFILES%\\B").as_deref(),
            Some("%ProgramFiles(x86)%\\A;%CommonProgramFiles(x86)%\\B")
        );
        assert_eq!(
            w("C:\\Program Files\\a\0C:\\Program Files\0").as_deref(),
            Some("C:\\Program Files (x86)\\a\0C:\\Program Files (x86)\0")
        );
        assert_eq!(w("C:\\Program Files (x86)\\A"), None);
        assert_eq!(w("C:\\Program Filesx\\A"), None);
        assert_eq!(w("D:\\Program Files\\A"), None);
        assert_eq!(w("C:\\windows\\system32\\acme.ocx"), None);
        assert_eq!(
            w("é C:\\Program Files").as_deref(),
            Some("é C:\\Program Files (x86)")
        );
        let dir = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme";
        let rel = "..\\..\\..\\..\\..\\..\\Program Files\\Acme\\a.exe";
        assert_eq!(
            wow_relative(dir, rel).as_deref(),
            Some("..\\..\\..\\..\\..\\..\\Program Files (x86)\\Acme\\a.exe")
        );
        assert_eq!(
            wow_relative(dir, "..\\..\\Program Files\\a.exe"),
            None,
            "not the drive root"
        );
        assert_eq!(wow_relative(dir, "acme.exe"), None);
        let k = |key: &str, m: bool| wow_key(key, m);
        assert_eq!(
            k("Software\\Acme\\Editor", true).as_deref(),
            Some("Software\\Wow6432Node\\Acme\\Editor")
        );
        assert_eq!(
            k("Software\\Acme\\Editor", false),
            None,
            "the user's Software is shared"
        );
        assert_eq!(
            k("Software\\Classes\\CLSID\\{1}", true).as_deref(),
            Some("Software\\Classes\\Wow6432Node\\CLSID\\{1}")
        );
        assert_eq!(
            k("Software\\Classes\\CLSID\\{1}", false),
            None,
            "the user's Classes stay where Wine's 32-bit view finds them"
        );
        assert_eq!(
            k("Software\\Classes\\Interface\\{1}", true).as_deref(),
            Some("Software\\Classes\\Wow6432Node\\Interface\\{1}")
        );
        for shared in [
            "Software\\Classes\\TypeLib\\{1}",
            "Software\\Classes\\.acme",
            "Software\\Classes\\AppID\\{1}",
            "Software\\Classes",
            "Software\\Wow6432Node\\Acme",
            "Software\\Classes\\Wow6432Node\\CLSID\\{1}",
            "System\\X",
        ] {
            assert_eq!(k(shared, true), None, "{shared}");
        }
    }

    #[test]
    fn a_32_bit_registry_goes_where_wow64_keeps_it() {
        let text = r#"WINE REGISTRY Version 2
#arch=win32
[Software\\Acme\\Editor] 1
"Path"="C:\\Program Files\\Acme"
"E"=str(2):"%ProgramFiles%\\Acme"
"X"="C:\\Program Files (x86)\\Other"
"M"=str(7):"C:\\Program Files\\a\0C:\\Program Files\\b\0"
"S"="C:\\windows\\system32\\acme.ocx"
"N"=dword:00000001
[Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Acme] 1
"DisplayName"="Acme"
"UninstallString"="\"C:\\Program Files\\Acme\\unins000.exe\""
[Software\\Classes\\CLSID\\{1111-acme}\\InprocServer32] 1
@="C:\\windows\\system32\\acme.ocx"
[Software\\Classes\\CLSID\\{0000-wine}\\InprocServer32] 1
@="x"
[Software\\Classes\\Interface\\{4444-acme}] 1
[Software\\Classes\\TypeLib\\{2222-acme}\\1.0\\0\\win32] 1
@="C:\\Program Files\\Acme\\acme.tlb"
[Software\\Classes\\.acme] 1
@="Acme.Document"
[Software\\Wow6432Node\\Odd] 1
[Software\\Wine\\X] 1
"#;
        let base = class_units("[Software\\\\Classes\\\\Wow6432Node\\\\CLSID\\\\{0000-wine}] 1\n");
        let (out, keys) = convert(text, "HKEY_LOCAL_MACHINE", "a", "b", &base, true, true);
        let hexof = |s: &str| utf16_hex(&s.encode_utf16().collect::<Vec<_>>(), true);
        for k in [
            "[HKEY_LOCAL_MACHINE\\Software\\Wow6432Node\\Acme\\Editor]",
            "[HKEY_LOCAL_MACHINE\\Software\\Wow6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Acme]",
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\Wow6432Node\\CLSID\\{1111-acme}\\InprocServer32]",
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\Wow6432Node\\Interface\\{4444-acme}]",
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\TypeLib\\{2222-acme}\\1.0\\0\\win32]",
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\.acme]",
            "[HKEY_LOCAL_MACHINE\\Software\\Wow6432Node\\Odd]",
        ] {
            assert!(out.contains(k), "{k}: {out}");
        }
        assert_eq!(keys, 7, "{out}");
        assert!(
            !out.contains("{0000-wine}")
                && !out.contains("Wine")
                && !out.contains("Wow6432Node\\Wow6432Node"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "\"Path\"=hex(1):{}",
                hexof("C:\\Program Files (x86)\\Acme")
            )),
            "{out}"
        );
        assert!(out.contains(&format!(
            "\"E\"=hex(2):{}",
            hexof("%ProgramFiles(x86)%\\Acme")
        )));
        assert!(out.contains(&format!(
            "\"X\"=hex(1):{}",
            hexof("C:\\Program Files (x86)\\Other")
        )));
        assert!(out.contains(&format!(
            "\"M\"=hex(7):{}",
            hexof("C:\\Program Files (x86)\\a\0C:\\Program Files (x86)\\b\0")
        )));
        assert!(out.contains(&format!(
            "\"S\"=hex(1):{}",
            hexof("C:\\windows\\system32\\acme.ocx")
        )));
        assert!(out.contains(&format!(
            "\"UninstallString\"=hex(1):{}",
            hexof("\"C:\\Program Files (x86)\\Acme\\unins000.exe\"")
        )));
        assert!(out.contains("\"N\"=dword:00000001"));
        // the user's hive stays as it is: Wine has no user-hive Wow6432Node fallback
        let user = "[Software\\\\Acme] 1\n\"P\"=\"C:\\\\Program Files\\\\Acme\"\n[Software\\\\Classes\\\\CLSID\\\\{5}] 1\n";
        let (u, _) = convert(
            user,
            "HKEY_CURRENT_USER",
            "a",
            "b",
            &BTreeSet::new(),
            true,
            true,
        );
        assert!(u.contains("[HKEY_CURRENT_USER\\Software\\Acme]"), "{u}");
        assert!(
            u.contains("[HKEY_CURRENT_USER\\Software\\Classes\\CLSID\\{5}]"),
            "{u}"
        );
        assert!(!u.contains("Wow6432Node"), "{u}");
        assert!(u.contains(&hexof("C:\\Program Files (x86)\\Acme")), "{u}");
        // switch off: today's conversion
        let (off, _) = convert(text, "HKEY_LOCAL_MACHINE", "a", "b", &base, false, false);
        assert!(off.contains("[HKEY_LOCAL_MACHINE\\Software\\Acme\\Editor]"));
        assert!(off.contains(
            "[HKEY_LOCAL_MACHINE\\Software\\Classes\\CLSID\\{1111-acme}\\InprocServer32]"
        ));
        assert!(off.contains(&format!(
            "\"Path\"=hex(1):{}",
            hexof("C:\\Program Files\\Acme")
        )));
    }

    #[test]
    fn a_32_bit_plan_goes_to_program_files_x86_and_syswow64() {
        let t = tmp("plan32");
        let b = t.join("bottle/drive_c");
        let e = t.join("env/drive_c");
        for d in [
            "Program Files/Acme",
            "Program Files/Common Files/x",
            "Program Files (x86)/Acme",
            "windows/system32",
            "ProgramData/Microsoft/Windows/Start Menu/Programs/Acme",
        ] {
            std::fs::create_dir_all(b.join(d)).unwrap();
        }
        for d in [
            "Program Files/Acme",
            "Program Files (x86)/Existing",
            "windows/system32",
            "windows/syswow64",
            "ProgramData/Microsoft/Windows/Start Menu/Programs",
        ] {
            std::fs::create_dir_all(e.join(d)).unwrap();
        }
        std::fs::create_dir_all(b.join("Program Files/Existing")).unwrap();
        std::fs::write(b.join("windows/system32/acme.ocx"), b"MZ real").unwrap();
        std::fs::write(e.join("windows/system32/acme.ocx"), b"MZ 64-bit").unwrap();
        let dests =
            |a: Arch| -> Vec<String> { plan(&b, &e, a).into_iter().map(|c| c.dest).collect() };
        let d32 = dests(Arch::Win32);
        assert_eq!(
            d32.iter()
                .filter(|d| d.eq_ignore_ascii_case("C:\\Program Files (x86)\\Acme"))
                .count(),
            1,
            "{d32:?}"
        );
        assert!(
            d32.contains(&"C:\\windows\\syswow64\\acme.ocx".to_string()),
            "{d32:?}"
        );
        assert!(d32.contains(
            &"C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme".to_string()
        ));
        assert!(
            !d32.iter().any(|d| d.starts_with("C:\\Program Files\\")
                || d.contains("Existing")
                || d.contains("Common Files")
                || d.contains("system32")),
            "{d32:?}"
        );
        // 64-bit: as before
        let d64 = dests(Arch::Win64);
        assert!(
            d64.contains(&"C:\\Program Files (x86)\\Acme".to_string()),
            "{d64:?}"
        );
        assert!(
            !d64.iter()
                .any(|d| d == "C:\\Program Files\\Acme" || d.contains("acme.ocx")),
            "{d64:?}"
        );
        let _ = std::fs::remove_dir_all(&t);
    }

    /// A shell link as Windows writes one: header, ID list, LinkInfo (ANSI, or ANSI and Unicode),
    /// Unicode strings and extra blocks (environment, console, tracker, special folder).
    fn lnk(
        target: &str,
        wide_info: bool,
        rel: Option<&str>,
        wd: Option<&str>,
        env: Option<&str>,
    ) -> Vec<u8> {
        let le = |v: usize| u32::try_from(v).unwrap().to_le_bytes();
        let mut flags = 0x1 | 0x2 | 0x80;
        if rel.is_some() {
            flags |= 0x8;
        }
        if wd.is_some() {
            flags |= 0x10;
        }
        if env.is_some() {
            flags |= 0x200;
        }
        let mut b = vec![0u8; 0x4c];
        b[..4].copy_from_slice(&le(0x4c));
        b[4..20].copy_from_slice(&super::super::LNK_CLSID);
        b[0x14..0x18].copy_from_slice(&le(flags));
        b.extend([6, 0, 4, 0, 0xaa, 0xbb, 0, 0]);
        let header = if wide_info { 0x24 } else { 0x1c };
        let mut li = vec![0u8; header];
        let vol_at = li.len();
        li.extend(le(0x11));
        li.extend(le(3));
        li.extend(le(0x1234));
        li.extend(le(0x10));
        li.push(0);
        let base_at = li.len();
        li.extend(target.bytes());
        li.push(0);
        let suffix_at = li.len();
        li.push(0);
        let (mut wb, mut ws) = (0, 0);
        if wide_info {
            wb = li.len();
            li.extend(target.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
            ws = li.len();
            li.extend([0, 0]);
        }
        let size = li.len();
        for (at, v) in [
            (0, size),
            (4, header),
            (8, 1),
            (12, vol_at),
            (16, base_at),
            (24, suffix_at),
        ] {
            li[at..at + 4].copy_from_slice(&le(v));
        }
        if wide_info {
            li[28..32].copy_from_slice(&le(wb));
            li[32..36].copy_from_slice(&le(ws));
        }
        b.extend(li);
        for s in [rel, wd].into_iter().flatten() {
            let u: Vec<u16> = s.encode_utf16().collect();
            b.extend(u16::try_from(u.len()).unwrap().to_le_bytes());
            b.extend(u.iter().flat_map(|w| w.to_le_bytes()));
        }
        if let Some(env) = env {
            let mut blk = le(0x314).to_vec();
            blk.extend(le(0xa000_0001));
            let mut a = env.as_bytes().to_vec();
            a.resize(260, 0);
            blk.extend(a);
            let mut w: Vec<u8> = env.encode_utf16().flat_map(u16::to_le_bytes).collect();
            w.resize(520, 0);
            blk.extend(w);
            b.extend(blk);
        }
        let mut console = le(0xcc).to_vec();
        console.extend(le(0xa000_0002));
        console.resize(0xcc, 7);
        b.extend(console);
        let mut tracker = le(0x60).to_vec();
        tracker.extend(le(0xa000_0003));
        tracker.resize(0x60, 0);
        b.extend(tracker);
        let mut special = le(0x10).to_vec();
        special.extend(le(0xa000_0005));
        special.extend(le(0x24));
        special.extend(le(2));
        b.extend(special);
        b.extend([0; 4]);
        b
    }

    fn has_block(b: &[u8], sig: u32) -> bool {
        b.windows(4).any(|w| w == sig.to_le_bytes())
    }

    #[test]
    fn a_32_bit_shortcut_is_rebuilt_for_program_files_x86() {
        let dir = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme";
        let rel = "..\\..\\..\\..\\..\\..\\Program Files\\Acme\\acme.exe";
        for wide in [false, true] {
            let old = lnk(
                "C:\\Program Files\\Acme\\acme.exe",
                wide,
                Some(rel),
                Some("C:\\Program Files\\Acme"),
                Some("%ProgramFiles%\\Acme\\acme.exe"),
            );
            let s = super::super::parse_lnk(&old).unwrap();
            assert_eq!(
                s.target.as_deref(),
                Some("C:\\Program Files\\Acme\\acme.exe")
            );
            let new = rewrite_lnk(&old, dir).unwrap();
            let s = super::super::parse_lnk(&new).unwrap();
            assert_eq!(
                s.target.as_deref(),
                Some("C:\\Program Files (x86)\\Acme\\acme.exe"),
                "wide {wide}"
            );
            let r = s.relative.unwrap();
            assert_eq!(
                super::super::resolve_relative(dir, &r).as_deref(),
                Some("C:\\Program Files (x86)\\Acme\\acme.exe")
            );
            let flags = le32(&new, 0x14).unwrap();
            assert_eq!(flags & 0x1, 0, "the ID list (old path) is dropped");
            assert_ne!(flags & 0x200, 0, "the environment block is kept");
            let wide_x86: Vec<u8> = "(x86)".encode_utf16().flat_map(u16::to_le_bytes).collect();
            assert!(
                new.windows(wide_x86.len())
                    .filter(|w| *w == wide_x86.as_slice())
                    .count()
                    >= 3
            );
            assert!(
                new.windows(17).any(|w| w == b"%ProgramFiles(x86"),
                "ANSI env path"
            );
            assert!(has_block(&new, 0xa000_0002), "console kept");
            assert!(
                !has_block(&new, 0xa000_0003) && !has_block(&new, 0xa000_0005),
                "IDList-bound blocks dropped"
            );
            assert_eq!(&new[new.len() - 4..], &[0; 4]);
            assert_eq!(rewrite_lnk(&new, dir), None, "rebuilt once");
        }
        // nothing under Program Files: left as copied
        let other = lnk(
            "C:\\GOG Games\\x.exe",
            true,
            Some("..\\..\\..\\..\\..\\..\\GOG Games\\x.exe"),
            None,
            None,
        );
        assert_eq!(rewrite_lnk(&other, dir), None);
        assert_eq!(rewrite_lnk(b"not a link", dir), None);
        // an environment path that no longer fits its 260 characters: the block goes with its flag
        let long = format!("C:\\Program Files\\{}\\a.exe", "x".repeat(234));
        let new = rewrite_lnk(&lnk(&long, true, None, None, Some(&long)), dir).unwrap();
        assert_eq!(le32(&new, 0x14).unwrap() & 0x200, 0);
        assert!(!has_block(&new, 0xa000_0001));
        assert!(
            super::super::parse_lnk(&new)
                .unwrap()
                .target
                .unwrap()
                .contains("(x86)")
        );
    }

    #[test]
    fn hostile_shortcut_bytes_never_panic() {
        let dir = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs";
        let good = lnk(
            "C:\\Program Files\\Acme\\acme.exe",
            true,
            Some("..\\..\\..\\..\\..\\Program Files\\Acme\\acme.exe"),
            Some("C:\\Program Files"),
            Some("C:\\Program Files\\a"),
        );
        for n in 0..good.len() {
            let _ = rewrite_lnk(&good[..n], dir);
        }
        let mut seed: u32 = 0x9e37_79b9;
        for i in 0..good.len() {
            for v in [0x00, 0xff, 0x7f, 0x80] {
                let mut m = good.clone();
                m[i] = v;
                let _ = rewrite_lnk(&m, dir);
            }
            // a few random words through every offset field
            let mut m = good.clone();
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let at = i.min(m.len() - 4);
            m[at..at + 4].copy_from_slice(&seed.to_le_bytes());
            let _ = rewrite_lnk(&m, dir);
        }
    }

    const METADATA: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>dxvkConfig</key>
	<dict>
		<key>dxvk</key>
		<false/>
		<key>dxvkHud</key>
		<dict><key>off</key><dict/></dict>
	</dict>
	<key>fileVersion</key>
	<dict><key>major</key><integer>1</integer><key>minor</key><integer>0</integer></dict>
	<key>info</key>
	<dict>
		<key>blocklist</key>
		<array/>
		<key>name</key>
		<string>Steam &amp; Friends</string>
		<key>pins</key>
		<array>
			<dict>
				<key>name</key>
				<string>Acme</string>
				<key>removable</key>
				<false/>
				<key>url</key>
				<dict>
					<key>relative</key>
					<string>file:///Users/a/Bottles/X/drive_c/Program%20Files/Acme/Acme.exe</string>
				</dict>
			</dict>
		</array>
	</dict>
	<key>wineConfig</key>
	<dict>
		<key>avxEnabled</key>
		<true/>
		<key>windowsVersion</key>
		<string>win7</string>
		<key>scale</key>
		<real>1.5</real>
	</dict>
</dict>
</plist>
"#;

    #[test]
    fn xml_property_lists() {
        let v = parse_plist(METADATA).unwrap();
        assert_eq!(v["info"]["name"], "Steam & Friends");
        assert_eq!(v["wineConfig"]["avxEnabled"], true);
        assert_eq!(v["wineConfig"]["scale"], 1.5);
        assert_eq!(v["fileVersion"]["major"], 1);
        assert_eq!(v["info"]["blocklist"], json!([]));
        assert_eq!(v["dxvkConfig"]["dxvkHud"]["off"], json!({}));
        assert_eq!(
            parse_plist("<plist><string>a&#x41;&#66;&lt;</string></plist>").unwrap(),
            "aAB<"
        );
        for bad in [
            "bplist00\u{1}\u{2}",
            "<plist><string>a</plist>",
            "<plist><dict><string>a</string></dict></plist>",
            "<plist><string>&bogus;</string></plist>",
            "<plist><string>a</string></plist> trailing",
            "<plist><dict><key>a</key></dict></plist>",
            "",
        ] {
            assert_eq!(parse_plist(bad), None, "{bad:?}");
        }
        assert_eq!(clean("a\u{202e}b\u{7}c\u{2066}", 10), "abc");
        let deep = format!(
            "<plist>{}{}</plist>",
            "<array>".repeat(40),
            "</array>".repeat(40)
        );
        assert_eq!(parse_plist(&deep), None, "depth cap");
        for n in 0..METADATA.len() {
            if METADATA.is_char_boundary(n) {
                let _ = parse_plist(&METADATA[..n]);
            }
        }
    }

    /// A Whisky bottle moved out of its container: Metadata.plist, Program Settings, a 64-bit
    /// prefix; plus links that must not be followed.
    fn whisky_bottle(t: &Path) -> PathBuf {
        let b = t.join("Bottles/Whisky");
        std::fs::create_dir_all(b.join("drive_c/Program Files/Acme")).unwrap();
        std::fs::create_dir_all(b.join("Program Settings/dir.plist")).unwrap();
        std::fs::write(
            b.join("system.reg"),
            b"WINE REGISTRY Version 2\n#arch=win64\n",
        )
        .unwrap();
        std::fs::write(b.join("Metadata.plist"), METADATA).unwrap();
        std::fs::write(
            b.join("Program Settings/Acme.exe.plist"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>arguments</key><string>-windowed</string>
<key>environment</key><dict><key>DXVK_ASYNC</key><string>1</string><key>N</key><integer>3</integer></dict>
<key>locale</key><string>en_US</string>
</dict></plist>"#,
        )
        .unwrap();
        std::fs::write(
            b.join("Program Settings/Empty.exe.plist"),
            "<plist><dict/></plist>",
        )
        .unwrap();
        let outside = t.join("outside.plist");
        std::fs::write(
            &outside,
            "<plist><dict><key>arguments</key><string>leak</string></dict></plist>",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside, b.join("Program Settings/Linked.exe.plist")).unwrap();
        b
    }

    #[test]
    fn whisky_metadata_and_program_settings() {
        let t = tmp("whisky");
        let b = whisky_bottle(&t);
        let s = whisky_source(&b).unwrap();
        assert_eq!(s["kind"], "whisky");
        assert_eq!(s["name"], "Steam & Friends");
        assert_eq!(s["windows_version"], "win7");
        assert_eq!(s["pins"], json!([{"name": "Acme", "exe": "Acme.exe"}]));
        // pins are display-only: a name and a decoded file name, never a path vmmate opens
        let hostile = METADATA.replace(
            "file:///Users/a/Bottles/X/drive_c/Program%20Files/Acme/Acme.exe",
            "file:///etc/x/..%2F..%2Fetc%2Fpasswd",
        );
        std::fs::write(b.join("Metadata.plist"), hostile).unwrap();
        let s = whisky_source(&b).unwrap();
        assert_eq!(
            s["pins"],
            json!([{"name": "Acme", "exe": "../../etc/passwd"}])
        );
        std::fs::write(b.join("Metadata.plist"), METADATA).unwrap();
        let p = whisky_programs(&b);
        assert_eq!(p.keys().collect::<Vec<_>>(), vec!["acme.exe"], "{p:?}");
        assert_eq!(p["acme.exe"]["arguments"], "-windowed");
        assert_eq!(p["acme.exe"]["environment"], json!({"DXVK_ASYNC": "1"}));
        assert_eq!(p["acme.exe"]["locale"], "en_US");
        // a linked or binary Metadata.plist is not read
        std::fs::remove_file(b.join("Metadata.plist")).unwrap();
        std::os::unix::fs::symlink(t.join("outside.plist"), b.join("Metadata.plist")).unwrap();
        assert_eq!(whisky_source(&b), None);
        std::fs::remove_file(b.join("Metadata.plist")).unwrap();
        std::fs::write(b.join("Metadata.plist"), b"bplist00\x00\x01").unwrap();
        assert_eq!(whisky_source(&b), None);
        // a linked Program Settings folder is not read
        std::fs::rename(b.join("Program Settings"), t.join("ps")).unwrap();
        std::os::unix::fs::symlink(t.join("ps"), b.join("Program Settings")).unwrap();
        assert!(whisky_programs(&b).is_empty());
        let _ = std::fs::remove_dir_all(&t);
    }

    /// Every entry below `root` (links as links): its path, kind, size, mtime and bytes.
    fn snapshot(root: &Path) -> Vec<(PathBuf, String, u64, i64, Vec<u8>)> {
        use std::os::unix::fs::MetadataExt as _;
        let mut out = vec![];
        let mut stack = vec![root.to_path_buf()];
        while let Some(p) = stack.pop() {
            let m = std::fs::symlink_metadata(&p).unwrap();
            let (kind, bytes) = if m.file_type().is_symlink() {
                (
                    "link",
                    std::fs::read_link(&p)
                        .unwrap()
                        .into_os_string()
                        .into_encoded_bytes(),
                )
            } else if m.is_dir() {
                for e in std::fs::read_dir(&p).unwrap() {
                    stack.push(e.unwrap().path());
                }
                ("dir", vec![])
            } else {
                ("file", std::fs::read(&p).unwrap())
            };
            out.push((
                p,
                kind.into(),
                m.len(),
                m.mtime_nsec() + m.mtime() * 1_000_000_000,
                bytes,
            ));
        }
        out.sort();
        out
    }

    #[test]
    fn the_new_reads_leave_the_bottle_as_it_was_and_follow_no_link() {
        let t = tmp("ro32");
        let b = whisky_bottle(&t);
        let c = b.join("drive_c");
        let sm = c.join("ProgramData/Microsoft/Windows/Start Menu/Programs");
        std::fs::create_dir_all(sm.join("Acme")).unwrap();
        std::fs::create_dir_all(c.join("windows/system32")).unwrap();
        std::fs::write(c.join("windows/system32/acme.ocx"), b"MZ real").unwrap();
        let dir = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme";
        let link = lnk("C:\\Program Files\\Acme\\acme.exe", true, None, None, None);
        std::fs::write(sm.join("Acme/Acme.lnk"), &link).unwrap();
        std::fs::write(sm.join("Top.lnk"), &link).unwrap();
        let outside = t.join("evil.lnk");
        std::fs::write(&outside, &link).unwrap();
        std::os::unix::fs::symlink(&outside, sm.join("Acme/Evil.lnk")).unwrap();
        let ext = t.join("ext");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("Ext.lnk"), &link).unwrap();
        std::os::unix::fs::symlink(&ext, sm.join("Linked")).unwrap();
        let env_c = t.join("env/drive_c");
        std::fs::create_dir_all(env_c.join("ProgramData/Microsoft/Windows/Start Menu/Programs"))
            .unwrap();
        let before = snapshot(&t);
        let reg = std::fs::read_to_string(b.join("system.reg")).unwrap();
        assert_eq!(arch_of(&reg, None, true), Ok(Some(Arch::Win64)));
        let copies = plan(&c, &env_c, Arch::Win32);
        let links = start_menu_links(&c, &copies, &WALK_LIMITS).links;
        let mut dests: Vec<&str> = links.iter().map(|l| l.dest.as_str()).collect();
        dests.sort_unstable();
        assert_eq!(
            dests,
            vec![
                "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme\\Acme.lnk",
                "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Top.lnk",
            ]
        );
        let cfd = std::os::fd::OwnedFd::from(std::fs::File::open(&c).unwrap());
        assert_eq!(
            read_below(&cfd, &c, &sm.join("Acme/Evil.lnk"), 1 << 20),
            None,
            "a linked file"
        );
        assert_eq!(
            read_below(&cfd, &c, &sm.join("Linked/Ext.lnk"), 1 << 20),
            None,
            "a linked folder"
        );
        assert_eq!(
            read_below(&cfd, &c, &outside, 1 << 20),
            None,
            "outside the root"
        );
        assert_eq!(
            read_below(&cfd, &c, &sm.join("Top.lnk"), 8),
            None,
            "over the cap"
        );
        for l in &links {
            let bytes = read_below(&cfd, &c, &l.src, 1 << 20).unwrap();
            assert!(rewrite_lnk(&bytes, dir).is_some());
        }
        assert!(whisky_source(&b).is_some());
        assert_eq!(whisky_programs(&b).len(), 1);
        assert_eq!(snapshot(&t), before);
        let _ = std::fs::remove_dir_all(&t);
    }

    /// The tools an import calls, played on a folder: `install` copies into its `drive_c` (the
    /// regedit files it is given are kept), `run` (regedit) succeeds.
    struct FakeEnv {
        dir: PathBuf,
        calls: std::sync::Mutex<Vec<String>>,
        regs: std::sync::Mutex<Vec<Vec<u8>>>,
        sources: std::sync::Mutex<Vec<PathBuf>>,
    }

    fn copy_tree(src: &Path, to: &Path) {
        if std::fs::symlink_metadata(src).unwrap().is_dir() {
            std::fs::create_dir_all(to).unwrap();
            for e in std::fs::read_dir(src).unwrap() {
                let e = e.unwrap();
                copy_tree(&e.path(), &to.join(e.file_name()));
            }
        } else {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(src, to).unwrap();
        }
    }

    impl crate::setup::Tools for FakeEnv {
        fn call(&self, tool: &str, args: Value) -> crate::error::Result<Value> {
            self.calls.lock().unwrap().push(tool.to_string());
            if tool == "install" {
                let src = PathBuf::from(args["path"].as_str().unwrap());
                self.sources.lock().unwrap().push(src.clone());
                let dest = args["dest"].as_str().unwrap();
                if dest.ends_with(".reg") {
                    self.regs.lock().unwrap().push(std::fs::read(&src).unwrap());
                }
                copy_tree(
                    &src,
                    &self.dir.join("drive_c").join(dest[3..].replace('\\', "/")),
                );
            }
            Ok(match tool {
                "env_create" => json!({"env": "e1", "dir": self.dir}),
                "run" => json!({"exit_code": 0}),
                _ => json!({}),
            })
        }
    }

    fn fake_env(t: &Path) -> FakeEnv {
        let dir = t.join("env");
        for d in [
            "drive_c/Program Files (x86)",
            "drive_c/Program Files",
            "drive_c/users/anna/AppData/Roaming",
            "drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(
            dir.join("system.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("user.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n",
        )
        .unwrap();
        FakeEnv {
            dir,
            calls: Default::default(),
            regs: Default::default(),
            sources: Default::default(),
        }
    }

    #[test]
    fn importing_a_32_bit_crossover_bottle_and_a_whisky_bottle() {
        let t = tmp("e2e32");
        let home = t.join("home");
        std::fs::create_dir_all(home.join("bases/b")).unwrap();
        let b = t.join("Bottles/XP");
        let c = b.join("drive_c");
        let sm = c.join("ProgramData/Microsoft/Windows/Start Menu/Programs/Acme");
        std::fs::create_dir_all(c.join("Program Files/Acme")).unwrap();
        std::fs::create_dir_all(c.join("users/crossover")).unwrap();
        std::fs::create_dir_all(&sm).unwrap();
        std::fs::write(c.join("Program Files/Acme/acme.exe"), b"MZ").unwrap();
        std::fs::write(
            sm.join("Acme.lnk"),
            lnk(
                "C:\\Program Files\\Acme\\acme.exe",
                true,
                None,
                Some("C:\\Program Files\\Acme"),
                None,
            ),
        )
        .unwrap();
        std::fs::write(
            b.join("system.reg"),
            "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n#arch=win32\n\n[Software\\\\Acme] 1\n\"Path\"=\"C:\\\\Program Files\\\\Acme\"\n",
        )
        .unwrap();
        std::fs::write(
            b.join("cxbottle.conf"),
            "[Bottle]\n\"Template\" = \"winxp\"\n",
        )
        .unwrap();
        let before = snapshot(&b);
        let opts = |bottle: &Path, win32: bool| ImportOptions {
            bottle: bottle.to_path_buf(),
            base: "b".into(),
            home: home.clone(),
            win32,
        };
        let quiet = |_: Value| {};
        // switch off: refused before any environment is made
        let env = fake_env(&t.join("off"));
        let err = import(&env, &opts(&b, false), &Cancel::default(), &quiet).unwrap_err();
        assert!(err.message.contains("32-bit"), "{}", err.message);
        assert!(env.calls.lock().unwrap().is_empty());
        // switch on
        let env = fake_env(&t.join("on"));
        let r = import(&env, &opts(&b, true), &Cancel::default(), &quiet).unwrap();
        assert_eq!(r["arch"], "win32");
        assert_eq!(
            r["apps"][0]["exe"], "C:\\Program Files (x86)\\Acme\\acme.exe",
            "{r}"
        );
        assert!(
            env.dir
                .join("drive_c/Program Files (x86)/Acme/acme.exe")
                .is_file()
        );
        assert!(!env.dir.join("drive_c/Program Files/Acme").exists());
        let reg = env.regs.lock().unwrap().concat();
        let reg = String::from_utf16_lossy(
            &reg[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect::<Vec<_>>(),
        );
        assert!(
            reg.contains("[HKEY_LOCAL_MACHINE\\Software\\Wow6432Node\\Acme]"),
            "{reg}"
        );
        assert!(!env.calls.lock().unwrap().iter().any(|c| c == "env_destroy"));
        assert_eq!(snapshot(&b), before, "the bottle is only read");
        // a Whisky bottle: its settings become notes, its name the source
        let w = whisky_bottle(&t);
        let wsm = w.join("drive_c/ProgramData/Microsoft/Windows/Start Menu/Programs");
        std::fs::create_dir_all(&wsm).unwrap();
        std::fs::write(w.join("drive_c/Program Files/Acme/Acme.exe"), b"MZ").unwrap();
        std::fs::write(
            wsm.join("Acme.lnk"),
            lnk("C:\\Program Files\\Acme\\Acme.exe", true, None, None, None),
        )
        .unwrap();
        // a pin naming a file outside the bottle is shown, never opened or copied
        let secret = t.join("secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("Pinned.exe"), b"MZ").unwrap();
        let pin = format!("file://{}", secret.join("Pinned.exe").display());
        std::fs::write(
            w.join("Metadata.plist"),
            METADATA.replace(
                "file:///Users/a/Bottles/X/drive_c/Program%20Files/Acme/Acme.exe",
                &pin,
            ),
        )
        .unwrap();
        let env = fake_env(&t.join("whisky"));
        let r = import(&env, &opts(&w, true), &Cancel::default(), &quiet).unwrap();
        assert_eq!(r["source"]["pins"][0]["exe"], "Pinned.exe");
        let sources = env.sources.lock().unwrap().clone();
        assert!(
            sources
                .iter()
                .all(|s| !s.starts_with(&secret) && !s.ends_with("Pinned.exe")),
            "{sources:?}"
        );
        assert!(!env.dir.join("drive_c").join("Pinned.exe").exists());
        assert_eq!(r["arch"], "win64");
        assert_eq!(r["source"]["name"], "Steam & Friends");
        assert_eq!(
            r["apps"][0]["exe"], "C:\\Program Files\\Acme\\Acme.exe",
            "{r}"
        );
        assert_eq!(r["apps"][0]["whisky"]["arguments"], "-windowed");
        let _ = std::fs::remove_dir_all(&t);
    }

    /// SN-T1: the two constants against SN-1's table, ignoring case (probe record:
    /// docs/specs/controller-short-names.md, probes/shortprobe run 1).
    #[test]
    fn sn_t1_short_names_are_the_observed_ones() {
        assert!(PF_WINE_SHORT.eq_ignore_ascii_case("PROG~FBU"));
        assert!(X86_WINE_SHORT.eq_ignore_ascii_case("PROG~5P2"));
    }

    /// SN-2: the engine resolves the short name in any letter case, so a path naming it in any
    /// case is rewritten.
    #[test]
    fn sn2_the_short_name_matches_in_any_case() {
        for (from, to) in [
            ("C:\\Prog~Fbu\\A", "C:\\Prog~5P2\\A"),
            ("c:/PROG~fbu/a.exe", "c:/Prog~5P2/a.exe"),
            ("C:\\pRoG~fBu", "C:\\Prog~5P2"),
        ] {
            assert_eq!(wow_path(from).as_deref(), Some(to), "{from}");
        }
    }

    #[test]
    fn short_slash_and_whole_component_program_files_paths() {
        let w = |s: &str| wow_path(s);
        for (from, to) in [
            (
                "C:/Program Files/Acme/a.exe",
                "C:/Program Files (x86)/Acme/a.exe",
            ),
            ("C:\\Program Files/Acme", "C:\\Program Files (x86)/Acme"),
            (
                "file:///C:/Program Files/Acme/",
                "file:///C:/Program Files (x86)/Acme/",
            ),
            // SN-4 (controller-short-names.md): PROGRA~1 in any case, as a whole component
            ("C:\\PROGRA~1\\Acme\\a.exe", "C:\\Prog~5P2\\Acme\\a.exe"),
            ("c:\\prog~fbu\\acme", "c:\\Prog~5P2\\acme"),
            ("C:\\PROG~FBU", "C:\\Prog~5P2"),
            ("C:/PROGRA~1/A.EXE /S", "C:/Prog~5P2/A.EXE /S"),
            ("C:\\PROGRA~1 /S", "C:\\Prog~5P2 /S"),
            ("C:\\Program Files /S", "C:\\Program Files (x86) /S"),
            ("C:\\Program Files -q", "C:\\Program Files (x86) -q"),
            ("C:\\Program Files ", "C:\\Program Files (x86) "),
            (
                "C:\\Program Files C:\\temp",
                "C:\\Program Files (x86) C:\\temp",
            ),
            ("C:\\Program Files \"x\"", "C:\\Program Files (x86) \"x\""),
            // SN-4a (SN-T2): a short form ends at any space and at ; , ' " and NUL
            ("C:\\PROGRA~1 x", "C:\\Prog~5P2 x"),
            (
                "C:\\PROGRA~1;C:\\PROG~FBU,\"C:\\progra~1\"",
                "C:\\Prog~5P2;C:\\Prog~5P2,\"C:\\Prog~5P2\"",
            ),
            ("C:\\PROGRA~1'", "C:\\Prog~5P2'"),
            ("C:\\PROGRA~1\0", "C:\\Prog~5P2\0"),
            ("C:\\Program Files;D:\\x", "C:\\Program Files (x86);D:\\x"),
            ("C:\\Program Files,x", "C:\\Program Files (x86),x"),
            // SN-4b (SN-T3): directly after a C: root, either separator, any case
            ("c:/program files/a", "c:/program files (x86)/a"),
        ] {
            assert_eq!(w(from).as_deref(), Some(to), "{from}");
        }
        for same in [
            "C:\\Program Files Foo\\a.exe",
            "C:\\Program Files - Copy\\app.exe",
            "C:\\Program Files 'x'",
            "C:\\Program Files -",
            "C:/Program Files Foo",
            "C:\\Program Files (x86)\\A",
            "C:/Program Files (x86)/A",
            "C:\\PROGRA~2\\A",
            "C:\\PROGRA~10\\A",
            "C:\\Prog~5P2\\A",
            "C:\\Prog~FBUX",
            "D:/Program Files/A",
            "C:Program Files",
            "C:\\x\\Program Files\\A",
            "C:\\Program Files x",
            "D:\\PROGRA~1\\A",
            "C:\\x\\PROGRA~1\\A",
            "C:PROGRA~1\\A",
        ] {
            assert_eq!(w(same), None, "{same}");
        }
    }

    #[test]
    fn string_values_written_as_hex_get_the_same_rewrite() {
        let hexof = |s: &str, nul: bool| utf16_hex(&s.encode_utf16().collect::<Vec<_>>(), nul);
        let e = hexof("%ProgramFiles%\\Acme", true);
        // Wine wraps long hex data over lines ending in a backslash
        let (e1, e2) = e.split_at(e.len() / 2 / 3 * 3);
        let text = format!(
            "WINE REGISTRY Version 2\n#arch=win32\n[Software\\\\Acme] 1\n\
             \"E\"=hex(2):{e1}\\\n  {e2}\n\
             \"M\"=hex(7):{m}\n\
             \"S\"=hex(1):{s}\n\
             \"U\"=hex(1):{u}\n\
             \"Odd\"=hex(1):43,00,3a\n\
             \"Bin\"=hex:{bin}\n\
             \"D\"=hex(4):01,00,00,00\n\
             \"Same\"=hex(2):{same}\n",
            m = hexof("C:\\PROGRA~1\\a\0C:/Program Files/b\0", true),
            s = hexof("C:\\Program Files /S", false),
            u = hexof("C:\\users\\crossover\\AppData", true),
            bin = hexof("C:\\Program Files\\Acme", true),
            same = hexof("C:\\windows\\system32", true),
        );
        let (out, keys) = convert(
            &text,
            "HKEY_LOCAL_MACHINE",
            "crossover",
            "anna",
            &BTreeSet::new(),
            true,
            true,
        );
        assert_eq!(keys, 1, "{out}");
        for want in [
            format!("\"E\"=hex(2):{}", hexof("%ProgramFiles(x86)%\\Acme", true)),
            format!(
                "\"M\"=hex(7):{}",
                hexof("C:\\Prog~5P2\\a\0C:/Program Files (x86)/b\0", true)
            ),
            format!(
                "\"S\"=hex(1):{}",
                hexof("C:\\Program Files (x86) /S", false)
            ),
            format!("\"U\"=hex(1):{}", hexof("C:\\users\\anna\\AppData", true)),
            "\"Odd\"=hex(1):43,00,3a".to_string(),
            format!("\"Bin\"=hex:{}", hexof("C:\\Program Files\\Acme", true)),
            "\"D\"=hex(4):01,00,00,00".to_string(),
            format!("\"Same\"=hex(2):{}", hexof("C:\\windows\\system32", true)),
        ] {
            assert!(out.contains(&format!("{want}\r\n")), "{want}\n{out}");
        }
        // switch off: every hex value byte-identical, as before
        let (off, _) = convert(
            &text,
            "HKEY_LOCAL_MACHINE",
            "crossover",
            "anna",
            &BTreeSet::new(),
            false,
            false,
        );
        assert!(off.contains(&format!("\"E\"=hex(2):{e}\r\n")), "{off}");
        assert!(off.contains(&format!(
            "\"U\"=hex(1):{}\r\n",
            hexof("C:\\users\\crossover\\AppData", true)
        )));
        assert_eq!(hex_string("hex(2):zz", |u| u), None);
        assert_eq!(
            hex_string("hex(2):", |mut u| {
                u.push(0);
                u
            })
            .as_deref(),
            Some("hex(2):00,00")
        );
        assert_eq!(
            hex_string("hex(3):00,00", |mut u| {
                u.push(0);
                u
            }),
            None
        );
    }

    #[test]
    fn the_shortcut_walk_names_what_its_limits_leave_out() {
        let t = tmp("walk");
        let c = t.join("drive_c");
        let sm = c.join("ProgramData/Microsoft/Windows/Start Menu/Programs");
        let mut deep = sm.join("Acme");
        for i in 1..=20 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("Deep.lnk"), b"x").unwrap();
        for i in 0..5 {
            std::fs::write(sm.join(format!("Acme/{i}.lnk")), b"x").unwrap();
        }
        std::fs::write(sm.join("Acme/readme.txt"), b"x").unwrap();
        let dest = "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme";
        let copies = [Copy {
            src: sm.join("Acme"),
            dest: dest.into(),
        }];
        let lim = |depth, links, entries, secs| WalkLimits {
            depth,
            links,
            entries,
            time: std::time::Duration::from_secs(secs),
        };
        // the real limits: everything but the 20-deep shortcut, which is named
        let all = start_menu_links(&c, &copies, &WALK_LIMITS);
        assert_eq!(all.links.len(), 5);
        let d16: String = (1..=16).map(|i| format!("\\d{i}")).collect();
        assert_eq!(
            all.skipped,
            vec![(format!("{dest}{d16}"), "folder too deep")]
        );
        assert_eq!(all.skipped_total, 1);
        // 21 deep is past the old 8 and the new 16: found with a deeper limit
        let deeper = start_menu_links(&c, &copies, &lim(32, 100, 1000, 30));
        assert_eq!(deeper.links.len(), 6);
        assert_eq!(deeper.skipped_total, 0);
        // a count limit names the shortcuts past it
        let few = start_menu_links(&c, &copies, &lim(32, 2, 1000, 30));
        assert_eq!(few.links.len(), 2);
        assert_eq!(few.skipped_total, 4, "{:?}", few.skipped);
        assert!(
            few.skipped
                .iter()
                .all(|(_, why)| *why == "too many shortcuts")
        );
        assert!(few.skipped.iter().any(|(p, _)| p.ends_with("\\Deep.lnk")));
        // the entry and time budgets end the walk and name where it stopped
        let budget = start_menu_links(&c, &copies, &lim(32, 100, 3, 30));
        assert_eq!(
            budget.links.len(),
            2,
            "{:?}",
            budget.links.iter().map(|l| &l.dest).collect::<Vec<_>>()
        );
        assert!(
            budget
                .skipped
                .iter()
                .all(|(_, why)| *why == "the walk visited too many entries")
        );
        assert_eq!(budget.skipped_total, 4, "{:?}", budget.skipped);
        assert!(
            budget
                .skipped
                .iter()
                .all(|(p, _)| !p.ends_with("readme.txt")),
            "only shortcuts and folders are named"
        );
        let late = start_menu_links(&c, &copies, &lim(32, 100, 1000, 0));
        assert!(late.links.is_empty());
        assert_eq!(
            late.skipped,
            vec![(dest.to_string(), "the walk ran out of time")]
        );
        // the names shown are capped, the count is not
        let mut many = Links {
            links: vec![],
            skipped: vec![],
            skipped_total: 0,
        };
        for i in 0..SKIPPED_SHOWN + 7 {
            many.skip(&format!("{i}"), "too many shortcuts");
        }
        assert_eq!(many.skipped.len(), SKIPPED_SHOWN);
        assert_eq!(many.skipped_total, SKIPPED_SHOWN + 7);
        let _ = std::fs::remove_dir_all(&t);
    }

    #[test]
    fn importing_a_32_bit_bottle_with_short_paths_hex_values_and_a_deep_start_menu() {
        let t = tmp("gaps32");
        let home = t.join("home");
        std::fs::create_dir_all(home.join("bases/b")).unwrap();
        let b = t.join("Bottles/Win7");
        let c = b.join("drive_c");
        let sm = c.join("ProgramData/Microsoft/Windows/Start Menu/Programs/Acme");
        std::fs::create_dir_all(c.join("Program Files/Acme")).unwrap();
        std::fs::create_dir_all(c.join("users/crossover")).unwrap();
        std::fs::write(c.join("Program Files/Acme/acme.exe"), b"MZ").unwrap();
        let mut deep = sm.clone();
        for i in 1..=20 {
            deep = deep.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("Deep.lnk"), b"not a link").unwrap();
        std::fs::write(
            sm.join("Acme.lnk"),
            lnk("C:\\Program Files\\Acme\\acme.exe", true, None, None, None),
        )
        .unwrap();
        let hexof = |s: &str| utf16_hex(&s.encode_utf16().collect::<Vec<_>>(), true);
        std::fs::write(
            b.join("system.reg"),
            format!(
                "WINE REGISTRY Version 2\n#arch=win32\n\n[Software\\\\Acme] 1\n\
                 \"Short\"=\"C:\\\\PROG~FBU\\\\Acme\\\\acme.exe\"\n\
                 \"Slash\"=\"C:/Program Files/Acme\"\n\
                 \"Cmd\"=\"C:\\\\Program Files /S\"\n\
                 \"Other\"=\"C:\\\\Program Files Foo\"\n\
                 \"Exp\"=hex(2):{}\n",
                hexof("%ProgramFiles%\\Acme")
            ),
        )
        .unwrap();
        std::fs::write(
            b.join("cxbottle.conf"),
            "[Bottle]\n\"Template\" = \"win7\"\n",
        )
        .unwrap();
        let before = snapshot(&b);
        let env = fake_env(&t.join("on"));
        let opts = ImportOptions {
            bottle: b.clone(),
            base: "b".into(),
            home: home.clone(),
            win32: true,
        };
        let r = import(&env, &opts, &Cancel::default(), &|_: Value| {}).unwrap();
        assert_eq!(r["arch"], "win32");
        assert!(
            r["apps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["exe"] == "C:\\Program Files (x86)\\Acme\\acme.exe"),
            "{r}"
        );
        let d16: String = (1..=16).map(|i| format!("\\d{i}")).collect();
        assert_eq!(r["shortcuts_skipped_total"], 1, "{r}");
        assert_eq!(
            r["shortcuts_skipped"][0]["path"],
            format!("C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs\\Acme{d16}"),
            "{r}"
        );
        assert_eq!(r["shortcuts_skipped"][0]["why"], "folder too deep");
        let reg = env.regs.lock().unwrap().concat();
        let reg = String::from_utf16_lossy(
            &reg[2..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect::<Vec<_>>(),
        );
        for (name, value) in [
            ("Short", "C:\\Prog~5P2\\Acme\\acme.exe"),
            ("Slash", "C:/Program Files (x86)/Acme"),
            ("Cmd", "C:\\Program Files (x86) /S"),
            ("Other", "C:\\Program Files Foo"),
            ("Exp", "%ProgramFiles(x86)%\\Acme"),
        ] {
            let ty = if name == "Exp" { 2 } else { 1 };
            assert!(
                reg.contains(&format!("\"{name}\"=hex({ty}):{}", hexof(value))),
                "{name}: {reg}"
            );
        }
        assert_eq!(snapshot(&b), before, "the bottle is only read");
        let _ = std::fs::remove_dir_all(&t);
    }
}

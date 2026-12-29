//! The Windows Steam client's installed games, read from an environment's files: its
//! `steamapps/libraryfolders.vdf` (the library folders, as Windows paths), each library's
//! `appmanifest_<appid>.acf` (app id, name, install folder, state), the game's main program (for
//! its icon) and the client's artwork cache (`appcache/librarycache`). Everything here came from
//! the guest: every read is an lstat-checked regular file of bounded size, every folder an
//! lstat-checked real folder (never through a link), every listing bounded.

use std::path::{Path, PathBuf};

use crate::kv;

/// One installed app of a Steam library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub appid: u64,
    pub name: String,
    pub installdir: String,
    pub state_flags: u64,
}

/// `StateFlags` bit 2: fully installed (Steam's EAppState: 4).
pub const FULLY_INSTALLED: u64 = 4;

/// Steam's own tools that install as apps: redistributables and the Linux/Proton runtimes.
const TOOL_APPIDS: &[u64] = &[
    228_980,   // Steamworks Common Redistributables
    1_070_560, // Steam Linux Runtime 1.0 (scout)
    1_391_110, // Steam Linux Runtime 2.0 (soldier)
    1_628_350, // Steam Linux Runtime 3.0 (sniper)
    1_493_710, // Proton Experimental
    2_180_100, // Proton Hotfix
    1_826_330, // Proton EasyAntiCheat Runtime
    1_161_040, // Proton BattlEye Runtime
];

const MANIFEST_CAP: u64 = 64 << 10;
const LIST_CAP: usize = 4096;

/// Bidi controls and invisible characters (the common Unicode format characters) that would make a
/// name read differently from what it is.
fn invisible(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x061C | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F
        | 0xFE00..=0xFE0F | 0xFEFF | 0xFFF9..=0xFFFB | 0xE0000..=0xE0FFF)
}

/// A name shown on the Mac: control, bidi and invisible characters removed, at most 128 characters.
pub fn display_name(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !invisible(*c))
        .take(128)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The manifest's app (None when it is not one: no `AppState`, a bad app id or no install folder).
pub fn parse_manifest(text: &str) -> Option<Manifest> {
    let v = kv::parse(text)?;
    let a = v.get("AppState")?;
    let appid: u64 = a.str("appid")?.trim().parse().ok().filter(|&n| n > 0)?;
    let installdir = a.str("installdir")?.trim().to_string();
    if installdir.is_empty()
        || installdir == "."
        || installdir == ".."
        || installdir.contains(['/', '\\', ':', '\0'])
    {
        return None;
    }
    let name = display_name(a.str("name").unwrap_or(""));
    let state_flags = a
        .str("StateFlags")
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    Some(Manifest {
        appid,
        name: if name.is_empty() {
            format!("Steam app {appid}")
        } else {
            name
        },
        installdir,
        state_flags,
    })
}

/// A game the person installed and can play: fully installed, and not one of Steam's tools.
pub fn is_game(m: &Manifest) -> bool {
    m.state_flags & FULLY_INSTALLED != 0
        && !TOOL_APPIDS.contains(&m.appid)
        && !["Proton ", "Steam Linux Runtime", "Steamworks Common"]
            .iter()
            .any(|p| m.name.starts_with(p))
}

/// Whether `p` is a real folder (not a link to one).
pub fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// The bytes of the regular file `p` (not a link), when it has at most `cap` bytes.
pub fn read_regular(p: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.is_file() || m.len() > cap {
        return None;
    }
    let f = open_nofollow(p).ok()?;
    // what was opened is still a regular file (not a FIFO swapped in after the lstat)
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut b = Vec::with_capacity(m.len() as usize);
    f.take(cap + 1).read_to_end(&mut b).ok()?;
    (b.len() as u64 <= cap).then_some(b)
}

#[cfg(unix)]
fn open_nofollow(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
}

#[cfg(not(unix))]
fn open_nofollow(p: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(p)
}

/// The bytes of the regular file `p` below the folder `root`, when it has at most `cap` bytes:
/// `root` and every folder after it opened relative to the one before (`openat`, `O_NOFOLLOW`),
/// so a folder swapped for a link after `p` was found is not followed.
#[cfg(unix)]
pub fn read_beneath(root: &Path, p: &Path, cap: u64) -> Option<Vec<u8>> {
    use std::ffi::CString;
    use std::io::Read as _;
    use std::os::fd::{FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Component;
    let names: Vec<CString> = p
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|c| match c {
            Component::Normal(n) => CString::new(n.as_bytes()).ok(),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (file, dirs) = names.split_last()?;
    use std::os::fd::AsRawFd as _;
    let open = |at: libc::c_int, name: &CString, flags: libc::c_int| -> Option<OwnedFd> {
        // SAFETY: name is NUL-terminated; at is a descriptor this function owns or AT_FDCWD.
        let fd = unsafe {
            libc::openat(
                at,
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        // SAFETY: a fresh descriptor, owned from here on.
        (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
    };
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY;
    let mut dir = open(
        libc::AT_FDCWD,
        &CString::new(root.as_os_str().as_bytes()).ok()?,
        dir_flags,
    )?;
    for d in dirs {
        dir = open(dir.as_raw_fd(), d, dir_flags)?;
    }
    let f = std::fs::File::from(open(
        dir.as_raw_fd(),
        file,
        libc::O_RDONLY | libc::O_NONBLOCK,
    )?);
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > cap {
        return None;
    }
    let mut b = Vec::with_capacity(m.len() as usize);
    f.take(cap + 1).read_to_end(&mut b).ok()?;
    (b.len() as u64 <= cap).then_some(b)
}

#[cfg(not(unix))]
pub fn read_beneath(root: &Path, p: &Path, cap: u64) -> Option<Vec<u8>> {
    p.strip_prefix(root).ok()?;
    read_regular(p, cap)
}

/// The installed apps of one `steamapps` folder (each `appmanifest_<id>.acf` whose app id matches
/// its name), sorted by app id.
pub fn scan_steamapps(steamapps: &Path) -> Vec<Manifest> {
    if !real_dir(steamapps) {
        return vec![];
    }
    let Ok(rd) = std::fs::read_dir(steamapps) else {
        return vec![];
    };
    let mut out: Vec<Manifest> = rd
        .take(LIST_CAP)
        .filter_map(Result::ok)
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let id: u64 = n
                .strip_prefix("appmanifest_")?
                .strip_suffix(".acf")?
                .parse()
                .ok()?;
            let b = read_regular(&e.path(), MANIFEST_CAP)?;
            parse_manifest(&String::from_utf8_lossy(&b)).filter(|m| m.appid == id)
        })
        .collect();
    out.sort_by_key(|m| m.appid);
    out.dedup_by_key(|m| m.appid);
    out
}

/// The library folders of a `libraryfolders.vdf` (Windows paths, as written; both the current
/// layout, `"0" { "path" "D:\\SteamLibrary" }`, and the old `"1" "D:\\SteamLibrary"`), at most 64.
pub fn library_paths(text: &str) -> Vec<String> {
    let Some(v) = kv::parse(text) else {
        return vec![];
    };
    let Some(root) = v.get("libraryfolders") else {
        return vec![];
    };
    root.entries()
        .iter()
        .filter(|(k, _)| k.chars().all(|c| c.is_ascii_digit()))
        .filter_map(|(_, v)| match v {
            kv::Kv::Str(s) => Some(s.clone()),
            kv::Kv::Map(_) => v.str("path").map(str::to_string),
        })
        .filter(|p| !p.is_empty() && !p.contains('\0'))
        .take(64)
        .collect()
}

/// The client's cached artwork of an app (host paths of regular JPEG files in
/// `<Steam>/appcache/librarycache`, the 2024+ per-app folder first, then the older flat names).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Art {
    /// 600x900 capsule (Mac Steam's grid portrait).
    pub portrait: Option<PathBuf>,
    /// 460x215 header (the wide grid image).
    pub header: Option<PathBuf>,
    /// The library hero banner.
    pub hero: Option<PathBuf>,
    /// The environment's `drive_c`: the files above are read only beneath it, one folder at a
    /// time with no link followed ([`read_beneath`]); without it none is read.
    pub root: Option<PathBuf>,
}

impl Art {
    pub fn is_empty(&self) -> bool {
        self.portrait.is_none() && self.header.is_none() && self.hero.is_none()
    }
}

pub fn cached_art(librarycache: &Path, appid: u64) -> Art {
    if !real_dir(librarycache) {
        return Art::default();
    }
    let sub = librarycache.join(appid.to_string());
    let sub_ok = real_dir(&sub);
    let pick = |name: &str| -> Option<PathBuf> {
        let mut c = Vec::new();
        if sub_ok {
            c.push(sub.join(name));
        }
        c.push(librarycache.join(format!("{appid}_{name}")));
        c.into_iter()
            .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
    };
    Art {
        portrait: pick("library_600x900.jpg"),
        header: pick("header.jpg"),
        hero: pick("library_hero.jpg"),
        root: None,
    }
}

/// Programs that are not the game itself (installers, crash reporters, anti-cheat bootstrappers'
/// helpers, runtimes), compared on the lower-case file name.
const NOT_THE_GAME: &[&str] = &[
    "unins",
    "setup",
    "install",
    "redist",
    "vcredist",
    "vc_redist",
    "dxsetup",
    "dotnet",
    "directx",
    "crash",
    "prereq",
    "update",
    "cefprocess",
    "webhelper",
    "report",
    "easyanticheat",
    "battleye",
    "helper",
    "launcherpatcher",
];

/// The game's main program below its install folder `game_dir`, relative to it: the largest
/// `.exe` at the shallowest level (the folder itself, then up to three levels down: Unreal's
/// `<Game>\Binaries\Win64`), leaving out installers and helpers. Bounded (4000 entries), no links
/// followed.
pub fn main_exe(game_dir: &Path) -> Option<PathBuf> {
    if !real_dir(game_dir) {
        return None;
    }
    let mut seen = 0usize;
    let mut level = vec![PathBuf::new()];
    for _depth in 0..4 {
        let mut best: Option<(u64, PathBuf)> = None;
        let mut next = Vec::new();
        for rel in &level {
            let Ok(rd) = std::fs::read_dir(game_dir.join(rel)) else {
                continue;
            };
            for e in rd.filter_map(Result::ok) {
                seen += 1;
                if seen > 4000 {
                    return best.map(|b| b.1);
                }
                let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                    continue;
                };
                let name = e.file_name().to_string_lossy().to_lowercase();
                if m.is_dir() {
                    if next.len() < 64 && !name.starts_with('.') {
                        next.push(rel.join(e.file_name()));
                    }
                } else if m.is_file()
                    && name.ends_with(".exe")
                    && !NOT_THE_GAME.iter().any(|n| name.contains(n))
                    && best.as_ref().is_none_or(|(s, _)| m.len() > *s)
                {
                    best = Some((m.len(), rel.join(e.file_name())));
                }
            }
        }
        if let Some((_, p)) = best {
            return Some(p);
        }
        next.sort();
        level = next;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "vmmate-macsteam-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn acf(id: u64, name: &str, dir: &str, flags: u64) -> String {
        format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{name}\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\t\"installdir\"\t\t\"{dir}\"\n}}\n"
        )
    }

    #[test]
    fn manifests_are_read_and_tools_left_out() {
        let d = tmp("scan");
        let sa = d.join("steamapps");
        std::fs::create_dir_all(&sa).unwrap();
        std::fs::write(
            sa.join("appmanifest_480.acf"),
            acf(480, "Spacewar", "Spacewar", 4),
        )
        .unwrap();
        std::fs::write(
            sa.join("appmanifest_228980.acf"),
            acf(
                228_980,
                "Steamworks Common Redistributables",
                "Steamworks Shared",
                4,
            ),
        )
        .unwrap();
        std::fs::write(
            sa.join("appmanifest_70.acf"),
            acf(70, "Half-Life", "Half-Life", 1030),
        )
        .unwrap();
        // downloading: not yet a game
        std::fs::write(
            sa.join("appmanifest_10.acf"),
            acf(10, "Counter-Strike", "Half-Life", 1026 & !4),
        )
        .unwrap();
        // the file's name and its app id disagree: left out
        std::fs::write(sa.join("appmanifest_11.acf"), acf(12, "X", "X", 4)).unwrap();
        // a bad install folder
        std::fs::write(sa.join("appmanifest_13.acf"), acf(13, "Y", "..", 4)).unwrap();
        std::fs::write(sa.join("appmanifest_junk.acf"), "x").unwrap();
        let all = scan_steamapps(&sa);
        assert_eq!(
            all.iter().map(|m| m.appid).collect::<Vec<_>>(),
            [10, 70, 480, 228_980]
        );
        let games: Vec<u64> = all.iter().filter(|m| is_game(m)).map(|m| m.appid).collect();
        assert_eq!(games, [70, 480]);
        #[cfg(unix)]
        {
            let link = d.join("linked");
            std::os::unix::fs::symlink(&sa, &link).unwrap();
            assert!(scan_steamapps(&link).is_empty());
            std::os::unix::fs::symlink(
                sa.join("appmanifest_480.acf"),
                sa.join("appmanifest_481.acf"),
            )
            .unwrap();
            assert!(!scan_steamapps(&sa).iter().any(|m| m.appid == 481));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn library_folders_both_layouts() {
        let new = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t\t\"apps\" { \"480\" \"1\" }\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"D:\\\\SteamLibrary\"\n\t}\n\t\"contentstatsid\"\t\t\"123\"\n}\n";
        assert_eq!(
            library_paths(new),
            ["C:\\Program Files (x86)\\Steam", "D:\\SteamLibrary"]
        );
        let old = "\"LibraryFolders\" { \"TimeNextStatsReport\" \"1\" \"1\" \"E:\\\\Games\" }";
        assert_eq!(library_paths(old), ["E:\\Games"]);
        assert!(library_paths("junk {").is_empty());
    }

    #[test]
    fn art_prefers_the_per_app_folder() {
        let d = tmp("art");
        std::fs::create_dir_all(d.join("480")).unwrap();
        std::fs::write(d.join("480/library_600x900.jpg"), b"x").unwrap();
        std::fs::write(d.join("480_library_600x900.jpg"), b"x").unwrap();
        std::fs::write(d.join("480_header.jpg"), b"x").unwrap();
        let a = cached_art(&d, 480);
        assert_eq!(a.portrait, Some(d.join("480/library_600x900.jpg")));
        assert_eq!(a.header, Some(d.join("480_header.jpg")));
        assert_eq!(a.hero, None);
        assert!(cached_art(&d, 1).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_main_program_is_the_largest_shallowest_exe() {
        let d = tmp("exe");
        std::fs::create_dir_all(d.join("Engine/Binaries")).unwrap();
        std::fs::create_dir_all(d.join("Game/Binaries/Win64")).unwrap();
        std::fs::write(
            d.join("Game/Binaries/Win64/Game-Win64-Shipping.exe"),
            vec![0; 900],
        )
        .unwrap();
        std::fs::write(d.join("UnityCrashHandler64.exe"), vec![0; 5000]).unwrap();
        std::fs::write(d.join("unins000.exe"), vec![0; 5000]).unwrap();
        assert_eq!(
            main_exe(&d),
            Some(PathBuf::from("Game/Binaries/Win64/Game-Win64-Shipping.exe"))
        );
        std::fs::write(d.join("Game.exe"), vec![0; 100]).unwrap();
        std::fs::write(d.join("Small.exe"), vec![0; 10]).unwrap();
        assert_eq!(main_exe(&d), Some(PathBuf::from("Game.exe")));
        assert_eq!(main_exe(&d.join("none")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(display_name(" A\u{7}B\n "), "AB");
        assert_eq!(display_name("x\u{202e}gpj.exe\u{200b}"), "xgpj.exe");
        assert_eq!(display_name(&"x".repeat(300)).len(), 128);
        let m = parse_manifest(&acf(5, "", "D", 4)).unwrap();
        assert_eq!(m.name, "Steam app 5");
    }
}

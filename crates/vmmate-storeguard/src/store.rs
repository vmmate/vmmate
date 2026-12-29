//! The store clients the guard knows: how a launch names one, where its files are, what tells its
//! version, which windows show that it works, what a rollback keeps, and how it is pinned.
//!
//! Layouts come from the vendors' installers as the launchers suite installs them
//! (tests/compat/launchers.json) and from the vendors' own support pages; the Mac check
//! (docs/designs/store-guard.md, "Mac check") confirms each one on a real install.
//!
//! A client's root is accepted only when the client's own install layout is there:
//! the launched exe at one of the client's own relative paths, the root named as the vendor
//! names it, several of the client's files and folders at their expected places, never a shared
//! or personal folder (the drive root, Program Files, ProgramData, Windows, users\<name> and its
//! Desktop, Documents, Downloads, AppData), and at most [ROOT_ENTRIES_MAX] entries.

use crate::fingerprint::{resolve, split};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A store client the guard watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Store {
    Steam,
    Battlenet,
    Epic,
    Ea,
    Ubisoft,
    Gog,
}

/// What tells the client's version, relative to its root.
#[derive(Clone, Copy, Debug)]
pub enum Probe {
    /// A file's size and content.
    File(&'static str),
    /// A Steam client manifest (`package/steam_client_win32.manifest`): its `"version"` value.
    SteamManifest(&'static str),
    /// The names of the folder's entries that start with this prefix (Battle.net's
    /// `Battle.net.<build>` folders): the highest number after it is the version.
    Versioned(&'static str),
}

/// How a window title shows the client.
#[derive(Clone, Copy, Debug)]
pub enum Title {
    /// The whole title, case-insensitive (Steam's main window is just "Steam").
    Exact(&'static str),
    /// Part of the title, case-insensitive.
    Contains(&'static str),
}

/// How the client is kept on the version that works after a rollback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinKind {
    /// Valve's own steam.cfg next to steam.exe (BootStrapperInhibitAll): Steam starts the client
    /// it has and does not update it.
    SteamCfg,
    /// The client has no switch of its own: nothing is written. It updates again at its next
    /// start, and the guard judges that update too.
    None,
}

/// A folder outside the client's root that belongs to the client (Battle.net's Agent).
#[derive(Clone, Copy, Debug)]
pub struct Extra {
    /// Relative to drive_c, '/'-separated.
    pub rel: &'static str,
    /// The folder's own entries (the client's files: patterns as in [Spec::client]).
    pub client: &'static [&'static str],
    /// Entries a rollback always leaves as they are, even when they match [Extra::client].
    pub keep: &'static [&'static str],
    pub probes: &'static [Probe],
}

/// One store client.
#[derive(Debug)]
pub struct Spec {
    pub store: Store,
    /// The name people know it by ("Battle.net").
    pub name: &'static str,
    /// Where the exes whose launch starts the client are, relative to its root ('/'-separated,
    /// matched case-insensitively; a component ending in '*' is a name prefix).
    pub exes: &'static [&'static str],
    /// The root folder's own name (case-insensitive): every vendor's installer fixes it.
    pub root_name: Option<&'static str>,
    /// The client's own install layout under its root: every group must be there, as one of its
    /// alternatives ('/'-separated; a trailing '/' is a folder, else a file; the last component
    /// may end in '*', a name prefix).
    pub layout: &'static [&'static [&'static str]],
    /// The root's entries that are the client's own files (top-level names, patterns as in
    /// [name_matches]). A rollback puts back only these from the rollback point; every other
    /// entry (games, saves, sign-in, skins, caches, anything the person or a later client added)
    /// stays as it is now.
    pub client: &'static [&'static str],
    /// Entries of the root a rollback always leaves as they are, even when a [Spec::client]
    /// pattern matches them: the games, saves, the sign-in and the library list, which belong to
    /// the person and not to the client's version (from the vendor's layout).
    pub keep: &'static [&'static str],
    pub probes: &'static [Probe],
    pub extra: &'static [Extra],
    /// Windows that show the client works: its main window or its sign-in window.
    pub titles: &'static [Title],
    /// The smallest such window (an updater or splash window is smaller).
    pub min_size: (u32, u32),
    /// How long its window may take after a start: a first start downloads its update.
    pub ready_s: u64,
    pub pin: PinKind,
}

/// Entries a client's root may hold at most: a client's own folder has a few dozen, a shared
/// folder (C:\Games, a Desktop) is refused by its size too.
pub const ROOT_ENTRIES_MAX: usize = 200;

pub static SPECS: &[Spec] = &[
    Spec {
        store: Store::Steam,
        name: "Steam",
        exes: &["steam.exe"],
        // Steam's installer names its folder Steam; a steam.exe in a mixed folder (C:\Games)
        // is never the client
        root_name: Some("Steam"),
        layout: &[
            &["steam.exe"],
            &["package/"],
            &["bin/"],
            &["steamclient.dll", "steamclient64.dll"],
        ],
        client: &[
            "*.exe",
            "*.dll",
            "*.signatures",
            "package",
            "bin",
            "public",
            "steamui",
            "clientui",
            "resource",
            "friends",
            "graphics",
            "servers",
            "tenfoot",
            "controller_base",
        ],
        keep: &[
            "steamapps",
            "userdata",
            "config",
            "steam.cfg",
            "skins",
            "depotcache",
            "appcache",
            "htmlcache",
            "music",
            "controller_config",
            "logs",
            "dumps",
        ],
        probes: &[
            // the 64-bit client first: Windows Steam moved to it, and a 32-bit manifest left
            // behind by an older install is stale
            Probe::SteamManifest("package/steam_client_win64.manifest"),
            Probe::SteamManifest("package/steam_client_win32.manifest"),
            Probe::File("steam.exe"),
            Probe::File("steamclient.dll"),
            Probe::File("steamclient64.dll"),
        ],
        extra: &[],
        titles: &[Title::Exact("Steam"), Title::Contains("Sign in to Steam")],
        min_size: (480, 320),
        ready_s: 300,
        pin: PinKind::SteamCfg,
    },
    Spec {
        store: Store::Battlenet,
        name: "Battle.net",
        exes: &[
            "Battle.net Launcher.exe",
            "Battle.net.exe",
            "Battle.net.*/Battle.net.exe",
        ],
        root_name: Some("Battle.net"),
        layout: &[&["Battle.net Launcher.exe"], &["Battle.net.*/"]],
        client: &["Battle.net.*", "*.exe", "*.dll"],
        keep: &[],
        probes: &[
            Probe::Versioned("Battle.net."),
            Probe::File("Battle.net Launcher.exe"),
            Probe::File("Battle.net.exe"),
        ],
        extra: &[Extra {
            rel: "ProgramData/Battle.net/Agent",
            client: &["Agent.*", "*.exe", "*.dll"],
            keep: &["product.db", "data"],
            probes: &[Probe::Versioned("Agent.")],
        }],
        titles: &[Title::Contains("Battle.net")],
        min_size: (400, 300),
        ready_s: 180,
        pin: PinKind::None,
    },
    Spec {
        store: Store::Epic,
        name: "Epic Games Launcher",
        exes: &[
            "Portal/Binaries/Win64/EpicGamesLauncher.exe",
            "Portal/Binaries/Win32/EpicGamesLauncher.exe",
        ],
        root_name: Some("Launcher"),
        layout: &[
            &[
                "Portal/Binaries/Win64/EpicGamesLauncher.exe",
                "Portal/Binaries/Win32/EpicGamesLauncher.exe",
            ],
            &["Engine/"],
            &["Portal/Binaries/"],
        ],
        client: &["Engine", "Portal", "*.exe", "*.dll"],
        keep: &["VaultCache"],
        probes: &[
            Probe::File("Portal/Binaries/Win64/EpicGamesLauncher.exe"),
            Probe::File("Portal/Binaries/Win32/EpicGamesLauncher.exe"),
            Probe::File("Engine/Binaries/Win64/EpicWebHelper.exe"),
        ],
        extra: &[],
        titles: &[Title::Contains("Epic Games")],
        min_size: (400, 300),
        ready_s: 180,
        pin: PinKind::None,
    },
    Spec {
        store: Store::Ea,
        name: "EA app",
        exes: &["EA Desktop/EADesktop.exe", "EA Desktop/EALauncher.exe"],
        root_name: Some("EA Desktop"),
        layout: &[
            &["EA Desktop/EADesktop.exe"],
            &[
                "EA Desktop/EALauncher.exe",
                "EA Desktop/EABackgroundService.exe",
            ],
        ],
        client: &["EA Desktop", "*.exe", "*.dll"],
        keep: &[],
        probes: &[
            Probe::File("EA Desktop/EADesktop.exe"),
            Probe::File("EA Desktop/EALauncher.exe"),
            Probe::File("EA Desktop/EABackgroundService.exe"),
        ],
        extra: &[],
        titles: &[
            Title::Exact("EA"),
            Title::Contains("EA app"),
            Title::Contains("Electronic Arts"),
        ],
        min_size: (400, 300),
        ready_s: 180,
        pin: PinKind::None,
    },
    Spec {
        store: Store::Ubisoft,
        name: "Ubisoft Connect",
        exes: &["UbisoftConnect.exe", "upc.exe"],
        root_name: Some("Ubisoft Game Launcher"),
        layout: &[
            &["UbisoftConnect.exe", "upc.exe"],
            &["uplay_r1_loader.dll", "uplay_r1_loader64.dll"],
            &["locales/"],
        ],
        client: &["*.exe", "*.dll", "*.pak", "*.bin", "icudtl.dat", "locales"],
        keep: &["games", "savegames", "data", "cache", "logs"],
        probes: &[
            Probe::File("upc.exe"),
            Probe::File("UbisoftConnect.exe"),
            Probe::File("uplay_r1_loader.dll"),
        ],
        extra: &[],
        titles: &[Title::Contains("Ubisoft")],
        min_size: (400, 300),
        ready_s: 180,
        pin: PinKind::None,
    },
    Spec {
        store: Store::Gog,
        name: "GOG Galaxy",
        exes: &["GalaxyClient.exe"],
        root_name: Some("GOG Galaxy"),
        layout: &[
            &["GalaxyClient.exe"],
            &["GalaxyClient.dll"],
            &["GalaxyClient Helper.exe", "GalaxyCommunication.exe"],
        ],
        client: &["*.exe", "*.dll", "*.pak", "*.bin", "icudtl.dat", "locales"],
        keep: &["Games", "Storage"],
        probes: &[
            Probe::File("GalaxyClient.exe"),
            Probe::File("GalaxyClient.dll"),
        ],
        extra: &[],
        titles: &[Title::Contains("GOG"), Title::Contains("Galaxy")],
        min_size: (400, 300),
        ready_s: 180,
        pin: PinKind::None,
    },
];

/// The spec of a store.
pub fn spec(store: Store) -> &'static Spec {
    SPECS.iter().find(|s| s.store == store).unwrap_or(&SPECS[0])
}

/// A DOS path inside drive C (`C:\Program Files (x86)\Steam\steam.exe`) as its components, or
/// None when it is elsewhere or not plain (an empty, `.` or `..` component).
pub fn drive_c_components(dos: &str) -> Option<Vec<String>> {
    let t = dos.trim().trim_matches('"');
    let rest = t
        .strip_prefix("C:\\")
        .or_else(|| t.strip_prefix("c:\\"))
        .or_else(|| t.strip_prefix("C:/"))
        .or_else(|| t.strip_prefix("c:/"))?;
    let parts: Vec<String> = rest
        .split(['\\', '/'])
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|p| p == "." || p == ".." || p.contains(':') || p.contains('\0'))
    {
        return None;
    }
    Some(parts)
}

/// Whether a name matches a pattern: case-insensitive, a trailing '*' a prefix, a leading '*' a
/// suffix.
pub fn name_matches(pat: &str, name: &str) -> bool {
    let (p, n) = (pat.to_ascii_lowercase(), name.to_ascii_lowercase());
    if let Some(pre) = p.strip_suffix('*') {
        n.starts_with(pre)
    } else if let Some(suf) = p.strip_prefix('*') {
        n.ends_with(suf)
    } else {
        n == p
    }
}

/// Folders that are never a client's root: shared by programs or the person's own.
const PERSONAL: &[&str] = &[
    "desktop",
    "documents",
    "my documents",
    "downloads",
    "music",
    "pictures",
    "videos",
    "favorites",
    "links",
    "saved games",
    "searches",
    "contacts",
    "onedrive",
    "appdata",
    "temp",
];
const SHARED_TOP: &[&str] = &[
    "program files",
    "program files (x86)",
    "programdata",
    "users",
    "windows",
];

/// Whether a drive_c-relative folder is shared or the person's own, so never a client's root.
pub fn shared_folder(root: &[String]) -> bool {
    let l: Vec<String> = root.iter().map(|c| c.to_ascii_lowercase()).collect();
    match l.as_slice() {
        [] => true,
        [w, ..] if w == "windows" => true,
        [top] if SHARED_TOP.contains(&top.as_str()) => true,
        [u, _] if u == "users" => true,
        [u, _, a, rest @ ..] if u == "users" && a == "appdata" && rest.len() <= 1 => true,
        [.., last] => PERSONAL.contains(&last.as_str()),
    }
}

/// What a launch starts: the store client and its root (drive_c-relative components), when the
/// exe sits at one of a client's own relative paths in a folder that may be a client's root.
/// The layout on disk is checked separately ([check_root]).
pub fn identify(dos_exe: &str) -> Option<(&'static Spec, Vec<String>)> {
    let parts = drive_c_components(dos_exe)?;
    for spec in SPECS {
        for at in spec.exes {
            let rel = split(at);
            if rel.len() >= parts.len() {
                continue;
            }
            let root_len = parts.len() - rel.len();
            if !rel
                .iter()
                .zip(&parts[root_len..])
                .all(|(p, n)| name_matches(p, n))
            {
                continue;
            }
            let root = parts[..root_len].to_vec();
            if spec
                .root_name
                .is_some_and(|n| !root.last().is_some_and(|l| l.eq_ignore_ascii_case(n)))
                || shared_folder(&root)
            {
                continue;
            }
            return Some((spec, root));
        }
    }
    None
}

fn real_kind(p: &Path, dir: bool) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| if dir { m.is_dir() } else { m.is_file() })
}

/// Whether one layout entry is there under `base` (no link followed).
fn present(base: &Path, entry: &str) -> bool {
    let dir = entry.ends_with('/');
    let comps = split(entry);
    let Some((last, parents)) = comps.split_last() else {
        return false;
    };
    let Some(parent) = resolve(base, parents).filter(|p| real_kind(p, true)) else {
        return false;
    };
    if !last.contains('*') {
        return resolve(&parent, &[last]).is_some_and(|p| real_kind(&p, dir));
    }
    std::fs::read_dir(&parent).is_ok_and(|rd| {
        rd.take(ROOT_ENTRIES_MAX + 1).flatten().any(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| name_matches(last, n))
                && real_kind(&e.path(), dir)
        })
    })
}

/// The client's root on the host side, when it holds the client's own install layout: never a
/// shared folder, no link on the way, at most [ROOT_ENTRIES_MAX] entries, every layout group
/// present. Every rollback point and every rollback checks this first.
pub fn check_root(drive_c: &Path, spec: &Spec, root: &[String]) -> Result<PathBuf, String> {
    let shown = root.join("/");
    if shared_folder(root) {
        return Err(format!(
            "{shown} is a shared folder, not {}'s own",
            spec.name
        ));
    }
    if spec
        .root_name
        .is_some_and(|n| !root.last().is_some_and(|l| l.eq_ignore_ascii_case(n)))
    {
        return Err(format!("{shown} is not named as {}'s folder", spec.name));
    }
    let comps: Vec<&str> = root.iter().map(String::as_str).collect();
    let p = resolve(drive_c, &comps)
        .filter(|p| real_kind(p, true))
        .ok_or_else(|| format!("{shown} is not a folder (or a link is on the way)"))?;
    let n = std::fs::read_dir(&p)
        .map_err(|e| format!("read {shown}: {e}"))?
        .take(ROOT_ENTRIES_MAX + 1)
        .count();
    if n > ROOT_ENTRIES_MAX {
        return Err(format!(
            "{shown} holds more than {ROOT_ENTRIES_MAX} entries: not {}'s own folder",
            spec.name
        ));
    }
    for group in spec.layout {
        if !group.iter().any(|e| present(&p, e)) {
            return Err(format!(
                "{shown} lacks {}'s {} (not its install)",
                spec.name,
                group.join(" or ")
            ));
        }
    }
    Ok(p)
}

/// Whether a top-level entry of a client folder is the client's own file: it matches a
/// `client` pattern and is not on the `keep` list.
pub fn is_client(client: &[&str], keep: &[&str], name: &str) -> bool {
    !keep.iter().any(|k| k.eq_ignore_ascii_case(name))
        && client.iter().any(|p| name_matches(p, name))
}

/// What a start asks of the client, from its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartKind {
    /// The client's own window.
    Client,
    /// A game or a store link (`-applaunch 480`, `steam://run/480`, `battlenet://`): the client
    /// may stay hidden and the game's window is in front.
    Game,
    /// `-silent`: no window at all (the client starts in the tray).
    Silent,
}

/// What a launch's arguments start.
pub fn start_kind(args: &[String]) -> StartKind {
    let l: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
    if l.iter().any(|a| {
        a == "-applaunch"
            || a.contains("://")
            || a.starts_with("--exec")
            || a.starts_with("/command=")
    }) {
        StartKind::Game
    } else if l
        .iter()
        .any(|a| a == "-silent" || a == "/silent" || a == "--silent")
    {
        StartKind::Silent
    } else {
        StartKind::Client
    }
}

impl Spec {
    /// The file names of the client's own exes (for its crashes).
    pub fn exe_names(&self) -> impl Iterator<Item = &'static str> {
        self.exes.iter().filter_map(|e| split(e).last().copied())
    }
}

impl Title {
    pub fn matches(self, title: &str) -> bool {
        let t = title.trim();
        match self {
            Title::Exact(s) => t.eq_ignore_ascii_case(s),
            Title::Contains(s) => t.to_ascii_lowercase().contains(&s.to_ascii_lowercase()),
        }
    }
}

impl Spec {
    /// Whether a window title shows this client.
    pub fn shows(&self, title: &str) -> bool {
        self.titles.iter().any(|t| t.matches(title))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fingerprint::tests::{put, tmp};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// Steam's own install layout under `root` (drive_c-relative, '/'-separated).
    pub(crate) fn steam_layout(c: &Path, root: &str) {
        put(c, &format!("{root}/steam.exe"), b"MZ steam");
        put(c, &format!("{root}/steamclient.dll"), b"MZ client");
        put(
            c,
            &format!("{root}/package/steam_client_win32.manifest"),
            b"\"version\" \"1\"",
        );
        put(c, &format!("{root}/bin/cef/x.dll"), b"MZ cef");
    }

    #[test]
    fn launches_name_their_client_and_its_root() {
        let (sp, root) = identify(r"C:\Program Files (x86)\Steam\steam.exe").unwrap();
        assert_eq!(sp.store, Store::Steam);
        assert_eq!(root, s(&["Program Files (x86)", "Steam"]));
        // Steam installed elsewhere: its root is the Steam folder holding steam.exe
        let (_, root) = identify(r"c:\Games\STEAM\STEAM.EXE").unwrap();
        assert_eq!(root, s(&["Games", "STEAM"]));
        // a mixed folder is never Steam's
        assert!(identify(r"c:\Games\Valve\steam.exe").is_none());
        assert!(identify(r"C:\Games\steam.exe").is_none());
        let (sp, root) = identify(
            r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe",
        )
        .unwrap();
        assert_eq!(sp.store, Store::Epic);
        assert_eq!(root, s(&["Program Files (x86)", "Epic Games", "Launcher"]));
        // the outer of two "EA Desktop" folders
        let (sp, root) =
            identify(r"C:\Program Files\Electronic Arts\EA Desktop\EA Desktop\EADesktop.exe")
                .unwrap();
        assert_eq!(sp.store, Store::Ea);
        assert_eq!(root, s(&["Program Files", "Electronic Arts", "EA Desktop"]));
        let (sp, root) =
            identify(r"C:\Program Files (x86)\Battle.net\Battle.net Launcher.exe").unwrap();
        assert_eq!(sp.store, Store::Battlenet);
        assert_eq!(root, s(&["Program Files (x86)", "Battle.net"]));
        let (sp, root) =
            identify(r"C:\Program Files (x86)\Battle.net\Battle.net.15301\Battle.net.exe").unwrap();
        assert_eq!(sp.store, Store::Battlenet);
        assert_eq!(root, s(&["Program Files (x86)", "Battle.net"]));
        let (sp, root) = identify(r"C:\Program Files (x86)\GOG Galaxy\GalaxyClient.exe").unwrap();
        assert_eq!(sp.store, Store::Gog);
        assert_eq!(root, s(&["Program Files (x86)", "GOG Galaxy"]));
        let (sp, _) =
            identify(r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\UbisoftConnect.exe")
                .unwrap();
        assert_eq!(sp.store, Store::Ubisoft);
    }

    #[test]
    fn other_programs_odd_paths_and_shared_folders_are_not_clients() {
        assert!(identify(r"C:\Games\Spacewar\Spacewar.exe").is_none());
        // a client's exe name outside its named folder, or not at its relative path
        assert!(identify(r"C:\Downloads\EpicGamesLauncher.exe").is_none());
        assert!(identify(r"C:\Launcher\x\y\EpicGamesLauncher.exe").is_none());
        assert!(identify(r"C:\Launcher\EpicGamesLauncher.exe").is_none());
        assert!(identify(r"D:\Steam\steam.exe").is_none());
        assert!(identify(r"C:\Steam\..\steam.exe").is_none());
        assert!(identify(r"C:\steam.exe").is_none());
        assert!(identify("").is_none());
        // the reviewer's probe: a steam.exe on the Desktop never makes it a client
        assert!(identify(r"C:\users\me\Desktop\steam.exe").is_none());
        for p in [
            r"C:\users\steam.exe",
            r"C:\users\me\steam.exe",
            r"C:\users\Public\steam.exe",
            r"C:\users\me\Documents\steam.exe",
            r"C:\users\me\Downloads\steam.exe",
            r"C:\users\me\AppData\steam.exe",
            r"C:\users\me\AppData\Local\steam.exe",
            r"C:\Program Files\steam.exe",
            r"C:\Program Files (x86)\steam.exe",
            r"C:\ProgramData\steam.exe",
            r"C:\windows\steam.exe",
            r"C:\windows\system32\steam.exe",
            r"C:\Games\Downloads\steam.exe",
        ] {
            assert!(identify(p).is_none(), "{p}");
        }
        // a person's own games folder may hold a Steam install; check_root decides
        assert!(identify(r"C:\users\me\Games\Steam\steam.exe").is_some());
    }

    #[test]
    fn a_root_is_a_client_only_with_its_own_layout() {
        let c = tmp("store-layout");
        let sp = spec(Store::Steam);
        // the reviewer's probe: Desktop\steam.exe with the person's files beside it
        put(&c, "users/me/Desktop/steam.exe", b"MZ");
        put(&c, "users/me/Desktop/notes.txt", b"mine");
        let desk = s(&["users", "me", "Desktop"]);
        assert!(
            check_root(&c, sp, &desk)
                .unwrap_err()
                .contains("shared folder")
        );
        // C:\Games with a stray steam.exe and other games: not named Steam's
        put(&c, "Games/steam.exe", b"MZ");
        put(&c, "Games/Other/other.exe", b"MZ");
        let e = check_root(&c, sp, &s(&["Games"])).unwrap_err();
        assert!(e.contains("not named"), "{e}");
        // a folder named Steam with a stray steam.exe: no Steam layout
        put(&c, "Games/Steam/steam.exe", b"MZ");
        let e = check_root(&c, sp, &s(&["Games", "Steam"])).unwrap_err();
        assert!(e.contains("lacks"), "{e}");
        // a real Steam install
        steam_layout(&c, "Program Files (x86)/Steam");
        let root = s(&["Program Files (x86)", "Steam"]);
        assert!(check_root(&c, sp, &root).is_ok());
        // ... is refused when one of its folders is a file, a link, or missing
        let st = c.join("Program Files (x86)/Steam");
        std::fs::remove_dir_all(st.join("bin")).unwrap();
        std::fs::write(st.join("bin"), b"not a folder").unwrap();
        assert!(check_root(&c, sp, &root).is_err());
        std::fs::remove_file(st.join("bin")).unwrap();
        std::os::unix::fs::symlink(&c, st.join("bin")).unwrap();
        assert!(check_root(&c, sp, &root).is_err());
        std::fs::remove_file(st.join("bin")).unwrap();
        std::fs::create_dir(st.join("bin")).unwrap();
        assert!(check_root(&c, sp, &root).is_ok());
        // a folder with too many entries is not a client's own
        for i in 0..ROOT_ENTRIES_MAX {
            put(&c, &format!("Program Files (x86)/Steam/f{i}"), b"x");
        }
        assert!(check_root(&c, sp, &root).unwrap_err().contains("more than"));
        // Battle.net's build folder by prefix; a file of that name does not count
        put(
            &c,
            "Program Files (x86)/Battle.net/Battle.net Launcher.exe",
            b"MZ",
        );
        let bn = s(&["Program Files (x86)", "Battle.net"]);
        put(
            &c,
            "Program Files (x86)/Battle.net/Battle.net.15301",
            b"file",
        );
        assert!(check_root(&c, spec(Store::Battlenet), &bn).is_err());
        std::fs::create_dir(c.join("Program Files (x86)/Battle.net/Battle.net.15302")).unwrap();
        assert!(check_root(&c, spec(Store::Battlenet), &bn).is_ok());
        // the root's name must be the vendor's
        assert!(
            check_root(
                &c,
                spec(Store::Battlenet),
                &s(&["Program Files (x86)", "Steam"])
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(&c);
    }

    #[test]
    fn titles_and_game_starts() {
        let st = spec(Store::Steam);
        assert!(st.shows("Steam"));
        assert!(st.shows("Sign in to Steam"));
        assert!(!st.shows("Steam - Updating"));
        assert!(spec(Store::Battlenet).shows("Battle.net Login"));
        assert!(spec(Store::Ea).shows("EA"));
        assert!(!spec(Store::Ea).shows("Search"));
        assert_eq!(start_kind(&s(&["-applaunch", "480"])), StartKind::Game);
        assert_eq!(start_kind(&s(&["steam://rungameid/480"])), StartKind::Game);
        assert_eq!(start_kind(&s(&["-silent"])), StartKind::Silent);
        assert_eq!(start_kind(&s(&["-cef-disable-gpu"])), StartKind::Client);
        let st = spec(Store::Steam);
        assert!(is_client(st.client, st.keep, "steamclient64.dll"));
        assert!(is_client(st.client, st.keep, "Package"));
        for person in [
            "steamapps",
            "userdata",
            "config",
            "skins",
            "depotcache",
            "Later",
            "notes.txt",
        ] {
            assert!(!is_client(st.client, st.keep, person), "{person}");
        }
        let ep = spec(Store::Epic);
        assert!(!is_client(ep.client, ep.keep, "VaultCache"));
        assert_eq!(
            spec(Store::Battlenet).exe_names().collect::<Vec<_>>(),
            [
                "Battle.net Launcher.exe",
                "Battle.net.exe",
                "Battle.net.exe"
            ]
        );
        assert!(name_matches("Battle.net.*", "battle.net.15301"));
        assert!(name_matches("*.DLL", "steamclient.dll"));
        assert!(!name_matches("steam.exe", "steam.exe.bak"));
    }

    #[test]
    fn every_store_has_one_spec_with_titles_probes_and_a_layout() {
        for st in [
            Store::Steam,
            Store::Battlenet,
            Store::Epic,
            Store::Ea,
            Store::Ubisoft,
            Store::Gog,
        ] {
            let sp = spec(st);
            assert_eq!(sp.store, st);
            assert!(!sp.titles.is_empty() && !sp.probes.is_empty() && !sp.exes.is_empty());
            assert!(sp.layout.len() >= 2, "{st:?}: several layout entries");
            assert!(!sp.client.is_empty());
            // no keep entry and no layout folder is ever both the person's and the client's
            for g in sp.layout {
                for e in *g {
                    let top = split(e)[0];
                    assert!(!sp.keep.iter().any(|k| k.eq_ignore_ascii_case(top)), "{e}");
                }
            }
            assert_eq!(SPECS.iter().filter(|x| x.store == st).count(), 1);
        }
    }
}

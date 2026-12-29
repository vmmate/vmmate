//! Per-game Mac launchers for store games: which games the Windows Steam client of an environment
//! has installed, as vmmate app records (`<env>-steam-<appid>`), and what to add and remove so the
//! app list (and its launchers in ~/Applications/vmmate) follows the client's installs and
//! uninstalls. Behind [`SWITCH`] (default off).

use std::path::{Path, PathBuf};

use crate::steam;

/// The switch: `VMMATE_STORE_MACSTEAM=1` turns store-game launchers and "Add to Mac Steam" on.
pub const SWITCH: &str = "VMMATE_STORE_MACSTEAM";

/// On only for `1` (default off until its Mac A/B).
pub fn switch_value(v: Option<&str>) -> bool {
    v.map(str::trim) == Some("1")
}

/// A store game's vmmate app id.
pub fn app_id(env: &str, appid: u64) -> String {
    format!("{env}-steam-{appid}")
}

/// (env, Steam app id) of a store game's app id.
pub fn parse_app_id(id: &str) -> Option<(&str, u64)> {
    let (env, n) = id.rsplit_once("-steam-")?;
    let appid = n.parse().ok().filter(|&a| a > 0)?;
    (!env.is_empty() && n.chars().all(|c| c.is_ascii_digit())).then_some((env, appid))
}

/// One installed store game, as `vmmate store games` reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Game {
    pub env: String,
    pub appid: u64,
    pub name: String,
    /// The game's main program (a `C:\` path), when one was found.
    #[serde(default)]
    pub exe: Option<String>,
    /// The store client (`C:\...\steam.exe`) that opens it.
    pub client: String,
    /// vmmate's icon of it (`<home>/apps/icons/<id>.png`), when one was made.
    #[serde(default)]
    pub icon: Option<PathBuf>,
    /// Host paths of the client's cached artwork.
    #[serde(default)]
    pub portrait: Option<PathBuf>,
    #[serde(default)]
    pub header: Option<PathBuf>,
    #[serde(default)]
    pub hero: Option<PathBuf>,
    /// The kernel anti-cheat its folder ships (the controller's post-install scan), when any:
    /// the record is labelled "not supported", as an install's is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anticheat: Option<String>,
    /// The environment's `drive_c` (the art is read only beneath it; never sent on).
    #[serde(skip)]
    pub root: Option<PathBuf>,
}

impl Game {
    pub fn id(&self) -> String {
        app_id(&self.env, self.appid)
    }

    pub fn art(&self) -> crate::steam::Art {
        crate::steam::Art {
            portrait: self.portrait.clone(),
            header: self.header.clone(),
            hero: self.hero.clone(),
            root: self.root.clone(),
        }
    }
}

/// What the app list must change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// Newly installed games.
    pub add: Vec<Game>,
    /// App ids of store games that are gone (uninstalled, or their environment's client is).
    pub remove: Vec<String>,
}

/// `existing`: the app list's ids; `scanned`: the environments whose client was read this time
/// (a store game of another environment is left alone: a failed read never removes anything);
/// `found`: the games installed now.
pub fn plan<'a>(
    existing: impl IntoIterator<Item = &'a str>,
    scanned: &[String],
    found: &[Game],
) -> Plan {
    let existing: Vec<&str> = existing.into_iter().collect();
    let found_ids: Vec<String> = found.iter().map(Game::id).collect();
    let remove = existing
        .iter()
        .filter(|id| {
            parse_app_id(id).is_some_and(|(env, _)| scanned.iter().any(|s| s == env))
                && !found_ids.iter().any(|f| f == *id)
        })
        .map(|s| s.to_string())
        .collect();
    let add = found
        .iter()
        .zip(&found_ids)
        .filter(|(_, id)| !existing.contains(&id.as_str()))
        .map(|(g, _)| g.clone())
        .collect();
    Plan { add, remove }
}

/// Where the Windows client installs (the store recipes' default).
pub const STEAM_DOS: &str = "C:\\Program Files (x86)\\Steam";

/// The host path of `dos` (a `C:\` path) inside the environment folder `env_dir`, when it neither
/// climbs out (`..`, another drive) nor passes through a link on the way (the last component may
/// be one; callers lstat it). The controller's dos_to_host and no_symlinks_in_parents, together.
pub fn host(env_dir: &Path, dos: &str) -> Option<PathBuf> {
    let d = dos.trim();
    let rest = d
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("C:\\"))
        .map(|_| &d[3..])?;
    let parts: Vec<&str> = rest
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.iter().any(|p| *p == ".." || p.contains([':', '\0'])) {
        return None;
    }
    let mut out = env_dir.join("drive_c");
    for p in parts {
        if std::fs::symlink_metadata(&out).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        out.push(p);
    }
    Some(out)
}

/// The most games read from one environment.
pub const MAX_GAMES: usize = 512;

/// The installed games of one environment's Windows Steam (none when it has no client; None when it
/// could not be read, e.g. a link on the way: then nothing of it is removed): the client's
/// own library and those of its `libraryfolders.vdf` on drive C:. `icon` makes vmmate's icon of a
/// game (its app id, its main program) and returns its path.
pub fn env_games(
    env: &str,
    dir: &Path,
    icon: &mut dyn FnMut(&str, &str) -> Option<PathBuf>,
) -> Option<Vec<Game>> {
    let client = format!("{STEAM_DOS}\\steam.exe");
    match std::fs::symlink_metadata(host(dir, &client)?) {
        Ok(m) if m.is_file() => {}
        // no Windows Steam (never installed, or uninstalled): read, with no games
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(vec![]),
        _ => return None,
    }
    let mut libs = vec![STEAM_DOS.to_string()];
    if let Some(b) = host(dir, &format!("{STEAM_DOS}\\steamapps\\libraryfolders.vdf"))
        .and_then(|p| steam::read_regular(&p, 1 << 20))
    {
        for l in steam::library_paths(&String::from_utf8_lossy(&b)) {
            let l = l.trim_end_matches(['\\', '/']).replace('/', "\\");
            if !libs.iter().any(|x| x.eq_ignore_ascii_case(&l)) {
                libs.push(l);
            }
        }
    }
    let cache = host(dir, &format!("{STEAM_DOS}\\appcache\\librarycache"));
    let mut out: Vec<Game> = Vec::new();
    for lib in libs {
        // a library on another drive letter is not inside the environment: left out
        let Some(steamapps) = host(dir, &format!("{lib}\\steamapps")) else {
            continue;
        };
        for m in steam::scan_steamapps(&steamapps) {
            if !steam::is_game(&m) || out.iter().any(|g| g.appid == m.appid) {
                continue;
            }
            if out.len() >= MAX_GAMES {
                return Some(out);
            }
            let game_dos = format!("{lib}\\steamapps\\common\\{}", m.installdir);
            let exe = host(dir, &game_dos)
                .and_then(|g| steam::main_exe(&g))
                .map(|rel| {
                    let parts: Vec<String> = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect();
                    format!("{game_dos}\\{}", parts.join("\\"))
                });
            let id = app_id(env, m.appid);
            let icon = exe.as_deref().and_then(|e| icon(&id, e));
            let art = cache
                .as_deref()
                .map(|c| steam::cached_art(c, m.appid))
                .unwrap_or_default();
            out.push(Game {
                env: env.to_string(),
                appid: m.appid,
                name: m.name,
                exe,
                client: client.clone(),
                icon,
                portrait: art.portrait,
                header: art.header,
                hero: art.hero,
                anticheat: None,
                root: Some(dir.join("drive_c")),
            });
        }
    }
    Some(out)
}

/// The store games of the app list (`apps.json`'s bytes) whose launcher is in one of
/// `launcher_dirs` (vmmate's own folders): what Mac Steam should list, with the art of `found`.
/// None when the list does not parse (a sync then changes nothing rather than remove every entry).
pub fn wanted(
    apps_json: &[u8],
    launcher_dirs: &[PathBuf],
    found: &[Game],
) -> Option<Vec<crate::macsteam::Item>> {
    let v = serde_json::from_slice::<serde_json::Value>(apps_json).ok()?;
    let apps = v["apps"].as_array()?;
    let w = apps
        .iter()
        .filter_map(|a| {
            let id = a["id"].as_str()?;
            parse_app_id(id)?;
            let launcher = PathBuf::from(a["launcher"].as_str()?);
            if !launcher_dirs.iter().any(|d| {
                launcher
                    .parent()
                    .is_some_and(|p| vmmate_brand::same_launchers_dir(p, d))
            }) {
                return None;
            }
            let g = found.iter().find(|g| g.id() == id);
            Some(crate::macsteam::Item {
                app_id: id.to_string(),
                name: a["name"].as_str().unwrap_or(id).to_string(),
                launcher,
                art: g.map(Game::art).unwrap_or_default(),
            })
        })
        .collect();
    Some(w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acf(id: u64, name: &str, dir: &str) -> String {
        format!(
            "\"AppState\"\n{{\n\t\"appid\"\t\t\"{id}\"\n\t\"name\"\t\t\"{name}\"\n\t\"StateFlags\"\t\t\"4\"\n\t\"installdir\"\t\t\"{dir}\"\n}}\n"
        )
    }

    struct Env(PathBuf);

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An environment whose Windows Steam has Spacewar installed, plus a library on D:.
    fn env(tag: &str) -> (Env, PathBuf) {
        let d = std::env::temp_dir().join(format!(
            "vmmate-store-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        let steam = d.join("drive_c/Program Files (x86)/Steam");
        std::fs::create_dir_all(steam.join("steamapps/common/Spacewar")).unwrap();
        std::fs::create_dir_all(steam.join("appcache/librarycache/480")).unwrap();
        std::fs::create_dir_all(d.join("drive_c/Games/steamapps/common/HL")).unwrap();
        std::fs::write(steam.join("steam.exe"), b"MZ").unwrap();
        std::fs::write(
            steam.join("steamapps/appmanifest_480.acf"),
            acf(480, "Spacewar", "Spacewar"),
        )
        .unwrap();
        std::fs::write(
            steam.join("steamapps/appmanifest_228980.acf"),
            acf(228_980, "Steamworks Common Redistributables", "S"),
        )
        .unwrap();
        std::fs::write(
            steam.join("steamapps/common/Spacewar/SteamworksExample.exe"),
            b"MZ",
        )
        .unwrap();
        std::fs::write(steam.join("appcache/librarycache/480/header.jpg"), b"x").unwrap();
        std::fs::write(
            steam.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\" { \"0\" { \"path\" \"C:\\\\Program Files (x86)\\\\Steam\" } \"1\" { \"path\" \"C:\\\\Games\\\\\" } \"2\" { \"path\" \"D:\\\\Lib\" } }",
        )
        .unwrap();
        std::fs::write(
            d.join("drive_c/Games/steamapps/appmanifest_70.acf"),
            acf(70, "Half-Life", "HL"),
        )
        .unwrap();
        (Env(d.clone()), steam)
    }

    #[test]
    fn host_paths_stay_inside_and_refuse_links() {
        let (e, steam) = env("host");
        let d = &e.0;
        assert_eq!(
            host(d, "c:\\Program Files (x86)\\Steam"),
            Some(steam.clone())
        );
        assert_eq!(host(d, "C:\\a\\..\\b"), None);
        assert_eq!(host(d, "D:\\x"), None);
        assert_eq!(host(d, "C:\\a\\b:c"), None);
        let moved = d.join("elsewhere");
        std::fs::rename(steam.join("steamapps"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, steam.join("steamapps")).unwrap();
        // the link itself may be named, nothing below it
        assert!(host(d, "C:\\Program Files (x86)\\Steam\\steamapps").is_some());
        assert_eq!(
            host(d, "C:\\Program Files (x86)\\Steam\\steamapps\\x.acf"),
            None
        );
        let mut calls = 0;
        let g = env_games("s1", d, &mut |_, _| {
            calls += 1;
            None
        })
        .unwrap();
        assert!(g.iter().all(|g| g.appid != 480));
        assert!(calls <= 1);
    }

    #[test]
    fn an_environments_games_across_its_libraries() {
        let (e, steam) = env("games");
        let mut asked = Vec::new();
        let games = env_games("s1", &e.0, &mut |id, exe| {
            asked.push((id.to_string(), exe.to_string()));
            Some(PathBuf::from(format!("/h/apps/icons/{id}.png")))
        })
        .unwrap();
        assert_eq!(
            games.iter().map(Game::id).collect::<Vec<_>>(),
            ["s1-steam-480", "s1-steam-70"]
        );
        let g = &games[0];
        assert_eq!(g.client, "C:\\Program Files (x86)\\Steam\\steam.exe");
        assert_eq!(
            g.exe.as_deref(),
            Some(
                "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Spacewar\\SteamworksExample.exe"
            )
        );
        assert_eq!(
            g.icon,
            Some(PathBuf::from("/h/apps/icons/s1-steam-480.png"))
        );
        assert_eq!(
            g.header,
            Some(steam.join("appcache/librarycache/480/header.jpg"))
        );
        // Half-Life's folder has no program: no exe, no icon asked for
        assert_eq!(games[1].exe, None);
        assert_eq!(asked.len(), 1);
        let none = std::env::temp_dir().join("vmmate-store-no-such-env");
        assert_eq!(env_games("x", &none, &mut |_, _| None), Some(vec![]));
    }

    #[test]
    fn wanted_takes_store_games_with_vmmate_launchers() {
        let dirs = [PathBuf::from("/Users/p/Applications/vmmate")];
        let mut g480 = g("s1", 480);
        g480.header = Some(PathBuf::from("/e/h.jpg"));
        let apps = serde_json::json!({"apps": [
            {"id": "s1-steam-480", "name": "Spacewar", "env": "s1", "exe": "C:\\x.exe", "launcher": "/Users/p/Applications/vmmate/Spacewar.app"},
            {"id": "e2-0", "name": "7-Zip", "env": "e2", "exe": "C:\\7z.exe", "launcher": "/Users/p/Applications/vmmate/7-Zip.app"},
            {"id": "s1-steam-70", "name": "HL", "env": "s1", "exe": "C:\\y.exe", "launcher": "/tmp/Evil.app"},
            {"id": "s1-steam-71", "name": "No launcher", "env": "s1", "exe": "C:\\y.exe"},
        ]});
        let w = wanted(apps.to_string().as_bytes(), &dirs, &[g480]).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].app_id, "s1-steam-480");
        assert_eq!(
            w[0].launcher,
            PathBuf::from("/Users/p/Applications/vmmate/Spacewar.app")
        );
        assert_eq!(w[0].art.header, Some(PathBuf::from("/e/h.jpg")));
        assert_eq!(wanted(b"junk", &dirs, &[]), None);
    }

    /// After ~/Applications/vmmate was renamed to VMMate in Finder the saved launchers keep the old
    /// case: their games stay wanted, or the next sync would take them out of Mac Steam.
    #[test]
    fn wanted_keeps_games_whose_launcher_folder_changed_case() {
        for (saved, now) in [("vmmate", "VMMate"), ("VMMate", "vmmate")] {
            let dirs = [PathBuf::from("/Users/p/Applications").join(now)];
            let launcher = format!("/Users/p/Applications/{saved}/Spacewar.app");
            let apps = serde_json::json!({"apps": [
                {"id": "s1-steam-480", "name": "Spacewar", "env": "s1", "launcher": launcher},
                {"id": "s1-steam-70", "name": "HL", "env": "s1", "launcher": "/Users/x/Applications/vmmate/HL.app"},
            ]});
            let w = wanted(apps.to_string().as_bytes(), &dirs, &[]).unwrap();
            assert_eq!(w.len(), 1, "{saved} -> {now}");
            assert_eq!(w[0].launcher, PathBuf::from(&launcher));
        }
    }

    fn g(env: &str, appid: u64) -> Game {
        Game {
            env: env.into(),
            appid,
            name: format!("G{appid}"),
            exe: None,
            client: "C:\\Program Files (x86)\\Steam\\steam.exe".into(),
            icon: None,
            portrait: None,
            header: None,
            hero: None,
            anticheat: None,
            root: None,
        }
    }

    #[test]
    fn ids_round_trip() {
        assert_eq!(app_id("steam-1", 480), "steam-1-steam-480");
        assert_eq!(parse_app_id("steam-1-steam-480"), Some(("steam-1", 480)));
        assert_eq!(parse_app_id("e1-0"), None);
        assert_eq!(parse_app_id("-steam-480"), None);
        assert_eq!(parse_app_id("e-steam-0"), None);
        assert_eq!(parse_app_id("e-steam-+5"), None);
    }

    #[test]
    fn installs_add_and_uninstalls_remove_only_in_scanned_envs() {
        let existing = ["e1-0", "s1-steam-480", "s1-steam-70", "s2-steam-10"];
        let found = [g("s1", 480), g("s1", 220)];
        let p = plan(existing, &["s1".into()], &found);
        assert_eq!(p.add, [g("s1", 220)]);
        // s2 was not read: its game stays; e1-0 is not a store game
        assert_eq!(p.remove, ["s1-steam-70"]);
        assert_eq!(plan(existing, &[], &[]), Plan::default());
    }

    #[test]
    fn the_switch_is_off_unless_one() {
        assert!(switch_value(Some("1")));
        for v in [None, Some("0"), Some(""), Some("true"), Some("yes")] {
            assert!(!switch_value(v));
        }
    }
}

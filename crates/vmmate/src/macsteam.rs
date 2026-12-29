//! `vmmate macsteam ...` (block LS2, docs/designs/store-macsteam.md; behind
//! `VMMATE_STORE_MACSTEAM=1`, default off). The logic is vmmate-macsteam's (host-tested); this is
//! the controller's side: the environments, vmmate's icons and the command line.
//!
//! - `games`: the games each environment's Windows Steam client has installed (vmmate-macsteam
//!   `store::env_games`), each with its main program, vmmate's icon of it
//!   (`<home>/apps/icons/<env>-steam-<appid>.png` and its `.icns`, made once) and the client's
//!   cached art. The menu-bar app turns them into app records with Mac launchers, and removes
//!   those of games that are gone.
//! - `sync [--add]`: Mac Steam's non-Steam games follow vmmate's store-game launchers
//!   (`macsteam::sync`: only while Mac Steam is closed, with a backup). Without `--add` it changes
//!   nothing until the person has chosen "Add to Mac Steam" once.
//! - `undo`, `status`.
//!
//! Output: one JSON line, `{"ok": ...}` or `{"error": {"kind", "message"}}`.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use vmmate_macsteam::macsteam::{self, Ctx, SystemProbe};
use vmmate_macsteam::steam;
use vmmate_macsteam::store::{self, Game};

pub const CLI_USAGE: &str = "\
USAGE (with VMMATE_STORE_MACSTEAM=1):
  vmmate macsteam games [--home DIR]        the games each environment's Windows Steam has installed
  vmmate macsteam sync [--add] [--home DIR] Mac Steam's non-Steam games follow VMMate's game
                                            launchers (--add: the person chose Add to Mac Steam)
  vmmate macsteam undo [--home DIR]         remove what VMMate added to Mac Steam (its backup back
                                            when Steam has not changed the file since)
  vmmate macsteam status [--home DIR]";

/// Whether the switch is on in this process.
pub fn switch_on() -> bool {
    store::switch_value(
        vmmate_brand::var_os(store::SWITCH)
            .and_then(|v| v.into_string().ok())
            .as_deref(),
    )
}

const MAX_ENVS: usize = 256;

/// The environments' ids and folders (their `<home>/envs/<id>.json`), at most [`MAX_ENVS`].
fn envs(home: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(home.join("envs")) else {
        return vec![];
    };
    let mut out: Vec<(String, PathBuf)> = rd
        .filter_map(Result::ok)
        .take(4 * MAX_ENVS)
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let id = n.strip_suffix(".json")?.to_string();
            let b = steam::read_regular(&e.path(), 1 << 20)?;
            let m: crate::runtime::EnvMeta = serde_json::from_slice(&b).ok()?;
            (m.id == id).then_some((id, m.dir))
        })
        .collect();
    out.sort();
    out.truncate(MAX_ENVS);
    out
}

/// Every environment's installed games: (the environments whose client was read, the games).
/// A game's icon is made once from its program (as an install's are).
pub fn games(home: &Path) -> (Vec<String>, Vec<Game>) {
    let icons = home.join("apps").join("icons");
    let mut scanned = Vec::new();
    let mut all = Vec::new();
    for (env, dir) in envs(home) {
        let mut icon = |id: &str, exe: &str| -> Option<PathBuf> {
            let png = icons.join(format!("{id}.png"));
            if std::fs::symlink_metadata(&png).is_ok_and(|m| m.is_file()) {
                return Some(png);
            }
            let ico = crate::apps::program_ico(&dir, exe)?;
            if !crate::apps::write_icon_png(&ico, &png) {
                return None;
            }
            crate::apps::write_launcher_icns(home, &ico, &png.with_extension("icns"));
            Some(png)
        };
        if let Some(mut g) = store::env_games(&env, &dir, &mut icon) {
            for x in &mut g {
                x.anticheat = x
                    .exe
                    .as_deref()
                    .and_then(|e| crate::apps::anticheat::detect(&dir, e))
                    .map(str::to_string);
            }
            scanned.push(env);
            all.extend(g);
        }
    }
    (scanned, all)
}

/// The folders vmmate makes launchers in: ~/Applications/vmmate, and the data folder's own
/// (dev mode).
fn launcher_dirs(home: &Path, user: &Path) -> Vec<PathBuf> {
    [home, user]
        .iter()
        .map(|h| vmmate_brand::launchers_dir(h))
        .collect()
}

/// Mac Steam's data folder for the data folder `home`: the person's own only for their own
/// vmmate data folder (`~/.vmmate`, whatever `VMMATE_HOME` says); any other (dev, drive or test
/// mode, `--home`) gets a stand-in under it, so it never touches their Steam library.
pub fn steam_root_for(home: &Path, user: &Path) -> PathBuf {
    let real = vmmate_brand::data_root(user);
    let same = home == real
        || matches!(
            (std::fs::canonicalize(home), std::fs::canonicalize(&real)),
            (Ok(a), Ok(b)) if a == b
        );
    if same {
        macsteam::steam_root(user)
    } else {
        home.join("macsteam").join("fake-steam")
    }
}

fn err(kind: &str, message: &str) -> Value {
    json!({"error": {"kind": kind, "message": message}})
}

/// The command's JSON result and exit status ([`cli`] prints it). `user`: the person's home
/// folder; `on`: the switch.
pub fn run(args: &[String], home: &Path, user: Option<&Path>, on: bool) -> (Value, u8) {
    if !on {
        return (
            err(
                "off",
                "store game launchers are off (VMMATE_STORE_MACSTEAM=1 turns them on)",
            ),
            1,
        );
    }
    let sub = args.first().map(String::as_str);
    if sub == Some("games") {
        let (scanned, games) = games(home);
        return (json!({"ok": {"scanned": scanned, "games": games}}), 0);
    }
    let Some(user) = user else {
        return (err("io", "no home folder"), 1);
    };
    let probe = SystemProbe;
    let c = Ctx {
        steam_root: steam_root_for(home, user),
        state_dir: home.join("macsteam"),
        probe: &probe,
        now: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    let result = match sub {
        Some("status") => return (json!({"ok": macsteam::status(&c)}), 0),
        Some("sync") => {
            let explicit = args.iter().any(|a| a == "--add");
            if !explicit && !macsteam::status(&c).can_undo {
                return (json!({"ok": {"skipped": "not added to Mac Steam"}}), 0);
            }
            let (_, found) = games(home);
            let list = home.join("apps/apps.json");
            // no list yet is an empty one; an unreadable or damaged one changes nothing
            let apps = if std::fs::symlink_metadata(&list).is_err() {
                br#"{"apps":[]}"#.to_vec()
            } else {
                steam::read_regular(&list, 4 << 20).unwrap_or_default()
            };
            match store::wanted(&apps, &launcher_dirs(home, user), &found) {
                Some(want) => macsteam::sync(&c, &want, explicit),
                None => return (err("io", "VMMate's app list could not be read"), 1),
            }
        }
        Some("undo") => macsteam::undo(&c),
        _ => return (err("usage", CLI_USAGE), 2),
    };
    match result {
        Ok(r) => (json!({"ok": r}), 0),
        Err(e) => (err(e.kind(), &e.to_string()), 1),
    }
}

/// `vmmate macsteam ...`
pub fn cli(args: &[String]) -> u8 {
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help") | None
    ) {
        println!("{CLI_USAGE}");
        return if args.is_empty() { 2 } else { 0 };
    }
    let home = args
        .iter()
        .position(|a| a == "--home")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(crate::default_home);
    let user = crate::grants::user_home();
    let (v, code) = run(args, &home, user.as_deref(), switch_on());
    println!("{v}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data folder with one environment whose Windows Steam has Spacewar installed, and one
    /// without Steam.
    fn fixture(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("vmm-macsteam-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let env_dir = home.join("envs/s1");
        let steam = env_dir.join("drive_c/Program Files (x86)/Steam");
        std::fs::create_dir_all(steam.join("steamapps/common/Spacewar")).unwrap();
        std::fs::write(steam.join("steam.exe"), b"MZ").unwrap();
        std::fs::write(
            steam.join("steamapps/appmanifest_480.acf"),
            "\"AppState\" { \"appid\" \"480\" \"name\" \"Spacewar\" \"StateFlags\" \"4\" \"installdir\" \"Spacewar\" }",
        )
        .unwrap();
        let meta = json!({"id": "s1", "engine": "e", "base": "b", "dir": env_dir, "created_ms": 1, "helper_sha256": null});
        std::fs::write(home.join("envs/s1.json"), meta.to_string()).unwrap();
        std::fs::create_dir_all(home.join("envs/e2/drive_c")).unwrap();
        let meta = json!({"id": "e2", "engine": "e", "base": "b", "dir": home.join("envs/e2"), "created_ms": 1, "helper_sha256": null});
        std::fs::write(home.join("envs/e2.json"), meta.to_string()).unwrap();
        home
    }

    #[test]
    fn only_the_persons_own_data_folder_reaches_their_mac_steam() {
        let user = fixture("root");
        let own = user.join(".vmmate");
        std::fs::create_dir_all(&own).unwrap();
        assert_eq!(
            steam_root_for(&own, &user),
            user.join("Library/Application Support/Steam")
        );
        // the same folder reached through a symlink
        let link = user.join(".vmmate-link");
        std::os::unix::fs::symlink(".vmmate", &link).unwrap();
        assert_eq!(
            steam_root_for(&link, &user),
            user.join("Library/Application Support/Steam")
        );
        // dev, drive and test homes: a stand-in under the home
        let dev = user.join("dev-home");
        assert_eq!(steam_root_for(&dev, &user), dev.join("macsteam/fake-steam"));
        // `sync --add` from another home never writes the person's shortcuts.vdf
        let real = user.join("Library/Application Support/Steam/userdata/42/config");
        std::fs::create_dir_all(&real).unwrap();
        let (v, _) = run(&["sync".into(), "--add".into()], &dev, Some(&user), true);
        assert_eq!(v["error"]["kind"], "no_mac_steam");
        assert!(!real.join("shortcuts.vdf").exists());
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn games_reads_every_environment() {
        let home = fixture("games");
        let (scanned, games) = games(&home);
        // e2 has no Windows Steam: read, with no games
        assert_eq!(scanned, ["e2", "s1"]);
        assert_eq!(
            games.iter().map(Game::id).collect::<Vec<_>>(),
            ["s1-steam-480"]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn off_unless_switched_on_and_no_sync_before_add() {
        let home = fixture("off");
        let (v, code) = run(&["games".into()], &home, None, false);
        assert_eq!((code, v["error"]["kind"].as_str()), (1, Some("off")));
        let (v, code) = run(&["games".into()], &home, None, true);
        assert_eq!(code, 0);
        assert_eq!(v["ok"]["games"][0]["appid"], 480);
        let (v, code) = run(&["bogus".into()], &home, Some(&home), true);
        assert_eq!((code, v["error"]["kind"].as_str()), (2, Some("usage")));
        let (v, code) = run(&["sync".into()], &home, Some(&home), true);
        assert_eq!(code, 0);
        assert_eq!(v["ok"]["skipped"], "not added to Mac Steam");
        let _ = std::fs::remove_dir_all(&home);
    }
}

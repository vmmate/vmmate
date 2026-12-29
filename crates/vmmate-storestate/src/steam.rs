//! Windows Steam inside an environment: the client's version, whether an account sign-in is remembered
//! (a count and a time, never a name or id), the installed games of every library on drive C, their
//! build and pending-update state, Steam Cloud's per-game sync state and the overlay's files.

use crate::fsx;
use crate::vdf::{self, Value};
use serde_json::{Value as J, json};
use std::path::Path;

pub const ROOT: &str = "Program Files (x86)/Steam";
/// Guest files decide how much work a read does: at most this many libraries, and this many appmanifests or
/// cloud folders in all.
pub const MAX_LIBRARIES: usize = 64;
pub const MAX_ITEMS: usize = 4096;

/// EAppState bits (Steam's appmanifest StateFlags), in bit order.
const STATE_BITS: &[(u64, &str)] = &[
    (1, "Uninstalled"),
    (2, "UpdateRequired"),
    (4, "FullyInstalled"),
    (8, "Encrypted"),
    (16, "Locked"),
    (32, "FilesMissing"),
    (64, "AppRunning"),
    (128, "FilesCorrupt"),
    (256, "UpdateRunning"),
    (512, "UpdatePaused"),
    (1024, "UpdateStarted"),
    (2048, "Uninstalling"),
    (4096, "BackupRunning"),
    (65536, "Reconfiguring"),
    (131072, "Validating"),
    (262144, "AddingFiles"),
    (524288, "Preallocating"),
    (1048576, "Downloading"),
    (2097152, "Staging"),
    (4194304, "Committing"),
    (8388608, "UpdateStopping"),
];

pub fn state_names(flags: u64) -> Vec<&'static str> {
    STATE_BITS
        .iter()
        .filter(|(b, _)| flags & b != 0)
        .map(|(_, n)| *n)
        .collect()
}

fn parse_file(drive_c: &Path, rel: &str) -> Option<Value> {
    vdf::parse(&fsx::read_text(drive_c, rel)?).ok()
}

/// The client's version from its package manifest (written by the bootstrapper's self-update).
pub fn client_version(drive_c: &Path) -> Option<String> {
    let v = parse_file(
        drive_c,
        &format!("{ROOT}/package/steam_client_win32.manifest"),
    )?;
    v.children()
        .iter()
        .find_map(|(_, o)| o.str("version").map(str::to_string))
}

/// Remembered sign-ins: how many accounts loginusers.vdf lists, whether one is MostRecent, and the
/// newest Timestamp (Unix seconds). Account names and SteamIDs are never read into the output.
pub fn signin(drive_c: &Path, since: u64) -> J {
    let Some(v) = parse_file(drive_c, &format!("{ROOT}/config/loginusers.vdf")) else {
        return json!({"state": "none", "accounts": 0});
    };
    let users = v.get("users").map(Value::children).unwrap_or(&[]);
    let n = users
        .iter()
        .filter(|(_, u)| matches!(u, Value::Obj(_)))
        .count();
    let most_recent = users.iter().any(|(_, u)| u.num("MostRecent") == Some(1));
    let newest = users
        .iter()
        .filter_map(|(_, u)| u.num("Timestamp"))
        .max()
        .unwrap_or(0);
    let state = if n == 0 { "none" } else { "remembered" };
    json!({"state": state, "accounts": n, "most_recent": most_recent, "newest_ts": newest,
           "since_start": since > 0 && newest >= since})
}

/// Library roots on drive C (relative to drive_c): Steam's own plus libraryfolders.vdf's.
pub fn libraries(drive_c: &Path) -> Vec<String> {
    let mut out = vec![ROOT.to_string()];
    if let Some(v) = parse_file(drive_c, &format!("{ROOT}/steamapps/libraryfolders.vdf")) {
        for (_, top) in v.children() {
            for (_, e) in top.children() {
                let path = match e {
                    Value::Str(s) => Some(s.as_str()),
                    Value::Obj(_) => e.str("path"),
                };
                if out.len() >= MAX_LIBRARIES {
                    return out;
                }
                if let Some(rel) = path.and_then(fsx::drive_c_rel)
                    && !out.iter().any(|o| o.eq_ignore_ascii_case(&rel))
                {
                    out.push(rel);
                }
            }
        }
    }
    out
}

pub fn games(drive_c: &Path) -> Vec<J> {
    let mut out = Vec::new();
    for lib in libraries(drive_c) {
        let dir = format!("{lib}/steamapps");
        for f in fsx::list(drive_c, &dir, false) {
            let lower = f.to_ascii_lowercase();
            if !(lower.starts_with("appmanifest_") && lower.ends_with(".acf")) {
                continue;
            }
            if out.len() >= MAX_ITEMS {
                return out;
            }
            let Some(v) = parse_file(drive_c, &format!("{dir}/{f}")) else {
                continue;
            };
            let Some(a) = v.get("AppState") else { continue };
            let flags = a.num("StateFlags").unwrap_or(0);
            let build = a.num("buildid").unwrap_or(0);
            let target = a.num("TargetBuildID").unwrap_or(0);
            out.push(json!({
                "id": a.str("appid").unwrap_or(""),
                "name": a.str("name").unwrap_or(""),
                "library": lib,
                "installdir": a.str("installdir").unwrap_or(""),
                "buildid": build,
                "target_buildid": target,
                "state_flags": flags,
                "states": state_names(flags),
                "installed": flags & 4 != 0,
                "update_pending": flags & 2 != 0 || (target != 0 && target != build),
                "bytes_to_download": a.num("BytesToDownload").unwrap_or(0),
                "bytes_downloaded": a.num("BytesDownloaded").unwrap_or(0),
                "size_on_disk": a.num("SizeOnDisk").unwrap_or(0),
                "last_updated": a.num("LastUpdated").unwrap_or(0),
            }));
        }
    }
    out
}

/// Steam Cloud per game, summed over the environment's accounts (no account id in the output):
/// remotecache.vdf's ChangeNumber and file count by syncstate, and the files in remote/.
pub fn cloud(drive_c: &Path) -> Vec<J> {
    let ud = format!("{ROOT}/userdata");
    let mut per: std::collections::BTreeMap<
        String,
        (u64, usize, std::collections::BTreeMap<String, usize>, usize),
    > = Default::default();
    let mut budget = MAX_ITEMS;
    for user in fsx::list(drive_c, &ud, true)
        .into_iter()
        .filter(|u| u.bytes().all(|b| b.is_ascii_digit()))
    {
        for app in fsx::list(drive_c, &format!("{ud}/{user}"), true) {
            if !app.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if budget == 0 {
                break;
            }
            budget -= 1;
            let base = format!("{ud}/{user}/{app}");
            let remote = fsx::list(drive_c, &format!("{base}/remote"), false).len();
            let rc = parse_file(drive_c, &format!("{base}/remotecache.vdf"));
            if rc.is_none() && remote == 0 {
                continue;
            }
            let e = per.entry(app.clone()).or_default();
            e.3 += remote;
            if let Some(rc) = rc {
                for (_, top) in rc.children() {
                    e.0 = e.0.max(top.num("ChangeNumber").unwrap_or(0));
                    for (_, f) in top.children() {
                        if let Some(s) = f.str("syncstate") {
                            e.1 += 1;
                            *e.2.entry(s.to_string()).or_default() += 1;
                        }
                    }
                }
            }
        }
    }
    per.into_iter()
        .map(|(app, (cn, files, ss, remote))| {
            json!({"app": app, "change_number": cn, "files": files, "syncstate": ss, "remote_files": remote})
        })
        .collect()
}

pub fn state(drive_c: &Path, since: u64) -> J {
    let installed = fsx::is_file(drive_c, &format!("{ROOT}/steam.exe"));
    json!({
        "store": "steam",
        "client": {"installed": installed, "version": client_version(drive_c)},
        "signin": signin(drive_c, since),
        "games": games(drive_c),
        "cloud": cloud(drive_c),
        "overlay": {
            "renderer64": fsx::is_file(drive_c, &format!("{ROOT}/GameOverlayRenderer64.dll")),
            "renderer": fsx::is_file(drive_c, &format!("{ROOT}/GameOverlayRenderer.dll")),
            "ui": fsx::is_file(drive_c, &format!("{ROOT}/GameOverlayUI.exe")),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::{put, tmp};

    #[test]
    fn steam_tree() {
        let d = tmp("steam");
        put(&d, &format!("{ROOT}/steam.exe"), b"MZ");
        put(
            &d,
            &format!("{ROOT}/package/steam_client_win32.manifest"),
            b"\"win32\"\n{\n\"version\" \"1731107052\"\n}\n",
        );
        put(&d, &format!("{ROOT}/config/loginusers.vdf"),
            b"\"users\"\n{\n\"7656\"\n{\n\"AccountName\" \"secretname\"\n\"PersonaName\" \"Secret\"\n\"MostRecent\" \"1\"\n\"Timestamp\" \"1762700000\"\n}\n}\n");
        put(&d, &format!("{ROOT}/steamapps/libraryfolders.vdf"),
            b"\"libraryfolders\"\n{\n\"0\" { \"path\" \"C:\\\\Program Files (x86)\\\\Steam\" }\n\"1\" { \"path\" \"C:\\\\Games\\\\Lib\" }\n\"2\" { \"path\" \"D:\\\\Other\" }\n}\n");
        put(&d, &format!("{ROOT}/steamapps/appmanifest_480.acf"),
            b"\"AppState\"\n{\n\"appid\" \"480\"\n\"name\" \"Spacewar\"\n\"StateFlags\" \"4\"\n\"buildid\" \"3538192\"\n\"installdir\" \"Spacewar\"\n}\n");
        put(&d, "Games/Lib/steamapps/appmanifest_1625450.acf",
            b"\"AppState\"\n{\n\"appid\" \"1625450\"\n\"name\" \"Muck\"\n\"StateFlags\" \"1026\"\n\"buildid\" \"1\"\n\"TargetBuildID\" \"2\"\n}\n");
        put(&d, &format!("{ROOT}/userdata/123/480/remotecache.vdf"),
            b"\"480\"\n{\n\"ChangeNumber\" \"7\"\n\"save.dat\" { \"syncstate\" \"1\" }\n\"b.dat\" { \"syncstate\" \"3\" }\n}\n");
        put(
            &d,
            &format!("{ROOT}/userdata/123/480/remote/save.dat"),
            b"x",
        );
        put(&d, &format!("{ROOT}/GameOverlayRenderer64.dll"), b"MZ");
        let s = state(&d, 1762600000);
        let text = s.to_string();
        assert!(
            !text.contains("secretname") && !text.contains("7656") && !text.contains("Secret\""),
            "{text}"
        );
        assert_eq!(s["client"]["version"], "1731107052");
        assert_eq!(s["signin"]["state"], "remembered");
        assert_eq!(s["signin"]["since_start"], true);
        let g = s["games"].as_array().unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0]["installed"], true);
        assert_eq!(g[0]["update_pending"], false);
        assert_eq!(g[1]["update_pending"], true);
        assert_eq!(g[1]["states"], json!(["UpdateRequired", "UpdateStarted"]));
        let c = &s["cloud"][0];
        assert_eq!(c["change_number"], 7);
        assert_eq!(c["files"], 2);
        assert_eq!(c["syncstate"]["3"], 1);
        assert_eq!(c["remote_files"], 1);
        assert_eq!(s["overlay"]["renderer64"], true);
        assert_eq!(s["overlay"]["ui"], false);
    }

    #[test]
    fn empty_environment() {
        let d = tmp("steam-empty");
        let s = state(&d, 0);
        assert_eq!(s["client"]["installed"], false);
        assert_eq!(s["signin"]["state"], "none");
        assert!(s["games"].as_array().unwrap().is_empty());
    }
}

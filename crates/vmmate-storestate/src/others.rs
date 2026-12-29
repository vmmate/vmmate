//! Battle.net, Epic, GOG and EA inside an environment. Their formats are read from the files the
//! clients write (documented in docs/designs/customer-path.md §3); none was checked against a client
//! on the Mac yet, so each reader reports what it found and "unknown" rather than guessing.

use crate::fsx;
use serde_json::{Value as J, json};
use std::path::Path;

fn json_file(drive_c: &Path, rel: &str) -> Option<J> {
    serde_json::from_str(&fsx::read_text(drive_c, rel)?).ok()
}

/// User profile folders under drive_c/users (no symlinked ones: a profile linked to the Mac home is
/// not read).
fn users(drive_c: &Path) -> Vec<String> {
    fsx::list(drive_c, "users", true)
        .into_iter()
        .filter(|u| !u.eq_ignore_ascii_case("Public"))
        .collect()
}

fn s(v: &J, k: &str) -> String {
    match v.get(k) {
        Some(J::String(x)) => x.clone(),
        Some(J::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

// ---------- Epic ----------

pub const EPIC_MANIFESTS: &str = "ProgramData/Epic/EpicGamesLauncher/Data/Manifests";
pub const EPIC_EXE: &str =
    "Program Files (x86)/Epic Games/Launcher/Portal/Binaries/Win64/EpicGamesLauncher.exe";

/// [RememberMe] Enable=True with a non-empty Data= in a user's GameUserSettings.ini: a remembered
/// sign-in. The token itself is only tested for emptiness, never kept or printed.
fn epic_remembered(text: &str) -> bool {
    let mut in_sec = false;
    let (mut enabled, mut data) = (false, false);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_sec = line.eq_ignore_ascii_case("[RememberMe]");
            continue;
        }
        if !in_sec {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case("Enable") {
                enabled = v.trim().eq_ignore_ascii_case("true");
            } else if k.trim().eq_ignore_ascii_case("Data") {
                data = !v.trim().is_empty();
            }
        }
    }
    enabled && data
}

pub fn epic(drive_c: &Path) -> J {
    let mut games = Vec::new();
    for f in fsx::list(drive_c, EPIC_MANIFESTS, false) {
        if !f.to_ascii_lowercase().ends_with(".item") {
            continue;
        }
        let Some(m) = json_file(drive_c, &format!("{EPIC_MANIFESTS}/{f}")) else {
            continue;
        };
        let incomplete = m
            .get("bIsIncompleteInstall")
            .and_then(J::as_bool)
            .unwrap_or(false);
        games.push(json!({
            "id": s(&m, "AppName"), "name": s(&m, "DisplayName"), "catalog": s(&m, "CatalogItemId"),
            "version": s(&m, "AppVersionString"), "installed": !incomplete,
            "install_rel": fsx::drive_c_rel(&s(&m, "InstallLocation")),
        }));
    }
    let mut remembered = false;
    for u in users(drive_c) {
        for sub in ["Windows", "WindowsEditor", "WindowsNoEditor"] {
            let rel = format!(
                "users/{u}/AppData/Local/EpicGamesLauncher/Saved/Config/{sub}/GameUserSettings.ini"
            );
            if fsx::read_text(drive_c, &rel).is_some_and(|t| epic_remembered(&t)) {
                remembered = true;
            }
        }
    }
    json!({
        "store": "epic",
        "client": {"installed": fsx::is_file(drive_c, EPIC_EXE), "version": null},
        "signin": {"state": if remembered { "remembered" } else { "unknown" }},
        "games": games,
    })
}

// ---------- GOG ----------

pub const GOG_EXE: &str = "Program Files (x86)/GOG Galaxy/GalaxyClient.exe";
pub const GOG_GAME_ROOTS: &[&str] = &[
    "Program Files (x86)/GOG Galaxy/Games",
    "GOG Games",
    "Program Files (x86)/GOG Games",
];

pub fn gog(drive_c: &Path) -> J {
    let mut games = Vec::new();
    for root in GOG_GAME_ROOTS {
        for dir in fsx::list(drive_c, root, true) {
            for f in fsx::list(drive_c, &format!("{root}/{dir}"), false) {
                let l = f.to_ascii_lowercase();
                if !(l.starts_with("goggame-") && l.ends_with(".info")) {
                    continue;
                }
                let Some(m) = json_file(drive_c, &format!("{root}/{dir}/{f}")) else {
                    continue;
                };
                games.push(json!({
                    "id": s(&m, "gameId"), "name": s(&m, "name"), "build": s(&m, "buildId"),
                    "version": s(&m, "version"), "installed": true, "install_rel": format!("{root}/{dir}"),
                }));
            }
        }
    }
    json!({
        "store": "gog",
        "client": {"installed": fsx::is_file(drive_c, GOG_EXE), "version": null},
        "signin": {"state": "unknown"},
        "games": games,
    })
}

// ---------- Battle.net ----------

pub const BNET_DIR: &str = "Program Files (x86)/Battle.net";

/// The active row of a .build.info (Blizzard's pipe-separated table; the header names columns as
/// `Name!TYPE:size`): its Version and Product.
pub fn build_info(text: &str) -> Option<(String, String)> {
    let mut lines = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'));
    let head: Vec<String> = lines
        .next()?
        .split('|')
        .map(|h| {
            h.split('!')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .collect();
    let col = |n: &str| head.iter().position(|h| h == n);
    let (vi, pi, ai) = (col("version")?, col("product"), col("active"));
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split('|').collect()).collect();
    let row = rows
        .iter()
        .find(|r| ai.and_then(|a| r.get(a)).is_some_and(|v| v.trim() == "1"))
        .or_else(|| rows.first())?;
    Some((
        row.get(vi)?.trim().to_string(),
        pi.and_then(|p| row.get(p))
            .map(|p| p.trim().to_string())
            .unwrap_or_default(),
    ))
}

pub fn battlenet(drive_c: &Path) -> J {
    let version = fsx::list(drive_c, BNET_DIR, true)
        .into_iter()
        .filter_map(|d| {
            d.strip_prefix("Battle.net.")
                .and_then(|n| n.parse::<u64>().ok())
        })
        .max();
    let installed = fsx::is_file(drive_c, &format!("{BNET_DIR}/Battle.net Launcher.exe"))
        || fsx::is_file(drive_c, &format!("{BNET_DIR}/Battle.net.exe"));
    let mut games = Vec::new();
    for root in ["Program Files (x86)", "Program Files"] {
        for dir in fsx::list(drive_c, root, true) {
            if dir.eq_ignore_ascii_case("Battle.net") {
                continue;
            }
            let Some(t) = fsx::read_text(drive_c, &format!("{root}/{dir}/.build.info")) else {
                continue;
            };
            if let Some((v, p)) = build_info(&t) {
                games.push(
                    json!({"id": p, "name": dir, "version": v, "installed": true,
                                  "install_rel": format!("{root}/{dir}")}),
                );
            }
        }
    }
    let mut remembered = false;
    for u in users(drive_c) {
        if let Some(c) = json_file(
            drive_c,
            &format!("users/{u}/AppData/Roaming/Battle.net/Battle.net.config"),
        ) {
            remembered |= c
                .pointer("/Client/SavedAccountNames")
                .and_then(J::as_str)
                .is_some_and(|x| !x.trim().is_empty());
        }
    }
    json!({
        "store": "battlenet",
        "client": {"installed": installed, "version": version.map(|v| v.to_string())},
        "signin": {"state": if remembered { "remembered" } else { "unknown" }},
        "games": games,
    })
}

// ---------- EA ----------

pub const EA_EXE: &str = "Program Files/Electronic Arts/EA Desktop/EA Desktop/EADesktop.exe";
pub const EA_GAME_ROOTS: &[&str] = &[
    "Program Files/EA Games",
    "Program Files (x86)/EA Games",
    "Program Files/Origin Games",
];

/// `<gameVersion version="1.0.3"/>` (or an element body) and the first `<contentID>` of an
/// installerdata.xml, by plain text search (no XML entity or DTD handling, so nothing to expand).
pub fn installer_data(text: &str) -> (String, String) {
    let version = text
        .find("<gameVersion")
        .map(|i| &text[i..])
        .and_then(|t| {
            let end = t.find('>').unwrap_or(t.len());
            let tag = &t[..end];
            tag.find("version=\"")
                .map(|j| tag[j + 9..].split('"').next().unwrap_or("").to_string())
        })
        .unwrap_or_default();
    let content = text
        .find("<contentID>")
        .map(|i| {
            text[i + 11..]
                .split('<')
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .unwrap_or_default();
    (version, content)
}

pub fn ea(drive_c: &Path) -> J {
    let mut games = Vec::new();
    for root in EA_GAME_ROOTS {
        for dir in fsx::list(drive_c, root, true) {
            let Some(t) = fsx::read_text(
                drive_c,
                &format!("{root}/{dir}/__Installer/installerdata.xml"),
            ) else {
                continue;
            };
            let (v, c) = installer_data(&t);
            games.push(
                json!({"id": c, "name": dir, "version": v, "installed": true,
                              "install_rel": format!("{root}/{dir}")}),
            );
        }
    }
    json!({
        "store": "ea",
        "client": {"installed": fsx::is_file(drive_c, EA_EXE), "version": null},
        "signin": {"state": "unknown"},
        "games": games,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsx::{put, tmp};

    #[test]
    fn epic_manifest_and_remember_me() {
        let d = tmp("epic");
        put(&d, &format!("{EPIC_MANIFESTS}/A1.item"),
            br#"{"AppName":"Fortnite","DisplayName":"Fortnite","AppVersionString":"++Fortnite+Release-1","InstallLocation":"C:\\Program Files\\Epic Games\\Fortnite","bIsIncompleteInstall":false}"#);
        put(&d, &format!("{EPIC_MANIFESTS}/bad.item"), b"{not json");
        put(
            &d,
            "users/me/AppData/Local/EpicGamesLauncher/Saved/Config/Windows/GameUserSettings.ini",
            b"[RememberMe]\nEnable=True\nData=TOKENVALUE\n",
        );
        let s = epic(&d);
        assert_eq!(s["games"][0]["version"], "++Fortnite+Release-1");
        assert_eq!(
            s["games"][0]["install_rel"],
            "Program Files/Epic Games/Fortnite"
        );
        assert_eq!(s["games"].as_array().unwrap().len(), 1);
        assert_eq!(s["signin"]["state"], "remembered");
        assert!(!s.to_string().contains("TOKENVALUE"));
        assert!(!epic_remembered("[RememberMe]\nEnable=True\nData=\n"));
        assert!(!epic_remembered("[Other]\nEnable=True\nData=x\n"));
    }

    #[test]
    fn gog_info() {
        let d = tmp("gog");
        put(
            &d,
            "GOG Games/Beneath/goggame-1207658695.info",
            br#"{"gameId":"1207658695","name":"Beneath a Steel Sky","buildId":"5"}"#,
        );
        let s = gog(&d);
        assert_eq!(s["games"][0]["id"], "1207658695");
        assert_eq!(s["games"][0]["build"], "5");
    }

    #[test]
    fn battlenet_build_info_and_saved_accounts() {
        let bi = "Branch!STRING:0|Active!DEC:1|Build Key!HEX:16|Version!STRING:0|Product!STRING:0\n## seqn = 1\neu|0|aa|1.0|hs\nus|1|bb|31.2.2.212|hs\n";
        assert_eq!(build_info(bi), Some(("31.2.2.212".into(), "hs".into())));
        assert_eq!(build_info("x|y\n"), None);
        assert_eq!(build_info(""), None);
        let d = tmp("bnet");
        put(&d, &format!("{BNET_DIR}/Battle.net Launcher.exe"), b"MZ");
        std::fs::create_dir_all(d.join(BNET_DIR).join("Battle.net.15301")).unwrap();
        std::fs::create_dir_all(d.join(BNET_DIR).join("Battle.net.9999")).unwrap();
        put(
            &d,
            "Program Files (x86)/Hearthstone/.build.info",
            bi.as_bytes(),
        );
        put(
            &d,
            "users/me/AppData/Roaming/Battle.net/Battle.net.config",
            br#"{"Client":{"SavedAccountNames":"someone@example.com"}}"#,
        );
        let s = battlenet(&d);
        assert_eq!(s["client"]["version"], "15301");
        assert_eq!(s["games"][0]["version"], "31.2.2.212");
        assert_eq!(s["signin"]["state"], "remembered");
        assert!(!s.to_string().contains("example.com"));
    }

    #[test]
    fn ea_installer_data() {
        let x = r#"<DiPManifest><buildMetaData><gameVersion version="1.0.3.2"/></buildMetaData><contentIDs><contentID>1234567</contentID></contentIDs></DiPManifest>"#;
        assert_eq!(installer_data(x), ("1.0.3.2".into(), "1234567".into()));
        assert_eq!(
            installer_data("<gameVersion"),
            (String::new(), String::new())
        );
        let d = tmp("ea");
        put(
            &d,
            "Program Files/EA Games/Apex/__Installer/installerdata.xml",
            x.as_bytes(),
        );
        assert_eq!(ea(&d)["games"][0]["version"], "1.0.3.2");
    }
}

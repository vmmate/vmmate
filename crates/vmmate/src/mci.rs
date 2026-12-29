//! vmmate's virtual CD audio device in environments (crates/vmmate-mci, docs/designs/mci-cdaudio.md):
//! `vmmate_mcicda.dll` (x86-64 into system32, i686 into syswow64), named where Wine's winmm looks a
//! device type's driver up (driver.c DRIVER_GetLibName): the value `cdaudio` of
//! `HKLM\Software\Microsoft\Windows NT\CurrentVersion\MCI` first (both registry views), then
//! `C:\windows\system.ini [mci]`. The registry value is what counts: wine.inf never writes that key,
//! while every `wineboot --update` rewrites system.ini's entry to mcicda.dll (UpdateInis). The
//! system.ini entry is kept in step as well. The DLL serves a game's music from TrackNN.ogg/.wav
//! files or a .cue sheet beside it and hands every other open to Wine's own mcicda.dll.
//!
//! Default on; read when an environment is created or reset: `VMMATE_MCICDA=0` keeps Wine's
//! mcicda.dll. Only an entry naming Wine's driver or ours is ever changed: a driver somebody
//! else installed stays.

use crate::error::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const DLL: &str = "vmmate_mcicda.dll";
const WINE_DLL: &str = "mcicda.dll";
const INI: &str = "drive_c/windows/system.ini";
/// The registry key winmm reads a driver from (Wine reads `MCI`, not Windows' `MCI32`), per view,
/// as system.reg spells it (backslashes escaped).
const REG_KEYS: [&str; 2] = [
    "Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\MCI",
    "Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\MCI",
];

/// `text` (system.reg) with the cdaudio value of the MCI key ours (`on`) or gone (only a value of
/// ours is removed; a value naming another driver is kept either way).
pub fn set_reg(text: &str, on: bool) -> String {
    let line = format!("\"cdaudio\"=\"{DLL}\"");
    let mut out = text.to_string();
    for key in REG_KEYS {
        let have = crate::media::has_line(&out, key, &line);
        let other = !have && crate::media::has_value(&out, key, "cdaudio");
        if on && !have && !other {
            out = crate::media::set_value(
                &out,
                key,
                "cdaudio",
                Some(&line),
                crate::media::unix_now(),
            );
        } else if !on && have {
            out = crate::media::set_value(&out, key, "cdaudio", None, crate::media::unix_now());
        }
    }
    out
}

/// Bytes as text one char per byte (system.ini is ANSI: never lossy-decoded and re-encoded).
fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn from_latin1(s: &str) -> Vec<u8> {
    s.chars().map(|c| c as u32 as u8).collect()
}

/// Where the files come from: the DLL built for x86_64-pc-windows-gnu / i686-pc-windows-gnu.
pub struct Sources {
    pub x64: Option<PathBuf>,
    pub x86: Option<PathBuf>,
}

fn var(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

/// `text` (system.ini) with `[mci]`'s cdaudio entry set to `driver`, when the entry is missing
/// or names Wine's driver or ours. None: nothing to change.
pub fn set_cdaudio(text: &str, driver: &str) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<&str> = text.split(eol).collect();
    let section = |l: &str| l.trim().starts_with('[');
    let mci = lines
        .iter()
        .position(|l| l.trim().eq_ignore_ascii_case("[mci]"));
    let new = format!("cdaudio={driver}");
    match mci {
        Some(s) => {
            let end = lines[s + 1..]
                .iter()
                .position(|l| section(l))
                .map_or(lines.len(), |p| s + 1 + p);
            let at = (s + 1..end).find(|&i| {
                let l = lines[i].trim_start();
                !l.starts_with(';')
                    && l.split('=')
                        .next()
                        .is_some_and(|k| k.trim().eq_ignore_ascii_case("cdaudio"))
            });
            match at {
                Some(i) => {
                    let value = lines[i].split_once('=').map_or("", |(_, v)| v.trim());
                    let ours = [WINE_DLL, DLL]
                        .iter()
                        .any(|d| value.eq_ignore_ascii_case(d));
                    if !ours || value.eq_ignore_ascii_case(driver) {
                        return None;
                    }
                    lines[i] = &new;
                }
                None => {
                    // after the section's last entry (before any trailing blank lines)
                    let mut at = end;
                    while at > s + 1 && lines[at - 1].trim().is_empty() {
                        at -= 1;
                    }
                    lines.insert(at, &new);
                }
            }
            Some(lines.join(eol))
        }
        None => {
            let mut out = text.to_string();
            if !out.is_empty() && !out.ends_with(eol) {
                out.push_str(eol);
            }
            out.push_str(&format!("[mci]{eol}{new}{eol}"));
            Some(out)
        }
    }
}

/// Install into the stopped environment `dir` (a win64 prefix). `copy(from, to)` copies a file
/// into the environment.
pub fn install(
    dir: &Path,
    arch: &str,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    if arch != "win64" {
        return Ok(json!({"enabled": false, "reason": "not a win64 environment"}));
    }
    let off = var("MCICDA").is_some_and(|v| v.trim() == "0");
    let have = |p: &Option<PathBuf>| p.as_ref().is_some_and(|p| p.is_file());
    // both views or neither: system.ini names one DLL for 64-bit and 32-bit processes
    let on = !off && have(&src.x64) && have(&src.x86);
    let win = dir.join("drive_c/windows");
    let mut copied = vec![];
    if on {
        for (from, sub) in [(&src.x64, "system32"), (&src.x86, "syswow64")] {
            let (Some(from), true) = (from, win.join(sub).is_dir()) else {
                continue;
            };
            let to = win.join(sub).join(DLL);
            copy(from, &to).map_err(|e| crate::error::Error::io_path("copy mci dll to", &to, e))?;
            copied.push(format!("{sub}\\{DLL}"));
        }
    }
    let on = on && copied.len() == 2;
    let reg = dir.join("system.reg");
    let reg_changed = match crate::services::read_reg(&reg)? {
        Some(text) => {
            let new = set_reg(&text, on);
            if new != text {
                crate::services::write_reg(&reg, &new)?;
            }
            new != text
        }
        None => return Ok(json!({"enabled": false, "reason": "no system.reg"})),
    };
    // system.ini only when it reads cleanly (a missing one is left missing: the registry decides)
    let ini = dir.join(INI);
    let mut changed = false;
    if let Ok(bytes) = crate::guestfs::read_capped(dir, &ini, 1 << 20) {
        let text = latin1(&bytes);
        if let Some(new) = set_cdaudio(&text, if on { DLL } else { WINE_DLL }) {
            crate::guestfs::write_atomic(dir, &ini, &from_latin1(&new), 0o644)?;
            changed = true;
        }
    }
    let reason = if off {
        Some("VMMATE_MCICDA=0")
    } else if !on {
        Some(
            "no vmmate_mcicda.dll build beside the x86-64 and i686 helpers (cargo rustc -p vmmate-mci --crate-type cdylib)",
        )
    } else {
        None
    };
    Ok(
        json!({"enabled": on, "copied": copied, "registry_changed": reg_changed, "system_ini_changed": changed, "reason": reason}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const INI_TEXT: &str = "[mci]\r\nMPEGVideo=mciqtz32.dll\r\ncdaudio=mcicda.dll\r\nsequencer=mciseq.dll\r\n[drivers32]\r\nmsacm.l3acm=l3codeca.acm\r\n";

    #[test]
    fn sets_and_restores() {
        let on = set_cdaudio(INI_TEXT, DLL).unwrap();
        assert_eq!(
            on,
            INI_TEXT.replace("cdaudio=mcicda.dll", "cdaudio=vmmate_mcicda.dll")
        );
        assert_eq!(set_cdaudio(&on, DLL), None);
        assert_eq!(set_cdaudio(&on, WINE_DLL).unwrap(), INI_TEXT);
    }

    #[test]
    fn leaves_other_drivers() {
        let other = INI_TEXT.replace("cdaudio=mcicda.dll", "CDAudio = vendorcd.drv");
        assert_eq!(set_cdaudio(&other, DLL), None);
        // a commented-out entry is not the entry
        let commented = "[mci]\n; cdaudio=x.dll\nwaveaudio=mciwave.dll\n\n[x]\n";
        assert_eq!(
            set_cdaudio(commented, DLL).unwrap(),
            "[mci]\n; cdaudio=x.dll\nwaveaudio=mciwave.dll\ncdaudio=vmmate_mcicda.dll\n\n[x]\n"
        );
    }

    #[test]
    fn registry_value_ours_only() {
        let base = "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\MCI] 1\n\"CDAudio\"=\"vendor.drv\"\n";
        // somebody else's driver stays, in both directions
        let on = set_reg(base, true);
        assert!(on.contains("\"CDAudio\"=\"vendor.drv\""));
        assert_eq!(on.matches("vmmate_mcicda.dll").count(), 1); // only the Wow6432Node view
        assert!(!set_reg(&on, false).contains("vmmate_mcicda.dll"));
        assert!(set_reg(&on, false).contains("vendor.drv"));
        assert_eq!(set_reg(&set_reg(&on, true), true), on);
    }

    #[test]
    fn ansi_round_trip() {
        let t = b"[mci]\r\ncdaudio=mcicda.dll\r\n; caf\xe9\r\n";
        let new = from_latin1(&set_cdaudio(&latin1(t), DLL).unwrap());
        assert_eq!(new, b"[mci]\r\ncdaudio=vmmate_mcicda.dll\r\n; caf\xe9\r\n");
    }

    #[test]
    fn adds_a_section() {
        assert_eq!(
            set_cdaudio("", DLL).unwrap(),
            "[mci]\ncdaudio=vmmate_mcicda.dll\n"
        );
        assert_eq!(
            set_cdaudio("[x]\r\na=b", DLL).unwrap(),
            "[x]\r\na=b\r\n[mci]\r\ncdaudio=vmmate_mcicda.dll\r\n"
        );
    }

    #[test]
    fn install_copies_both_views_and_switches() {
        let d = std::env::temp_dir().join(format!("vmm-mci-{}", crate::env::new_id()));
        let win = d.join("drive_c/windows");
        std::fs::create_dir_all(win.join("system32")).unwrap();
        std::fs::create_dir_all(win.join("syswow64")).unwrap();
        std::fs::write(win.join("system.ini"), INI_TEXT).unwrap();
        std::fs::write(
            d.join("system.reg"),
            "WINE REGISTRY Version 2\n#arch=win64\n",
        )
        .unwrap();
        let (a, b) = (d.join("a.dll"), d.join("b.dll"));
        std::fs::write(&a, b"x64").unwrap();
        std::fs::write(&b, b"x86").unwrap();
        let copy = |f: &Path, t: &Path| std::fs::copy(f, t);
        let r = install(
            &d,
            "win64",
            &Sources {
                x64: Some(a.clone()),
                x86: Some(b.clone()),
            },
            copy,
        )
        .unwrap();
        assert_eq!(r["enabled"], true);
        assert_eq!(
            std::fs::read(win.join("syswow64").join(DLL)).unwrap(),
            b"x86"
        );
        assert!(
            std::fs::read_to_string(win.join("system.ini"))
                .unwrap()
                .contains("cdaudio=vmmate_mcicda.dll")
        );
        let reg = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert_eq!(reg.matches("\"cdaudio\"=\"vmmate_mcicda.dll\"").count(), 2);
        // the key as system.reg spells it: backslashes escaped (a single one would name another key)
        assert!(
            reg.contains("\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\MCI] "),
            "{reg}"
        );
        assert!(
            reg.contains(
                "\n[Software\\\\Wow6432Node\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\MCI] "
            ),
            "{reg}"
        );
        // without the i686 build: Wine's driver again
        let r = install(
            &d,
            "win64",
            &Sources {
                x64: Some(a),
                x86: None,
            },
            copy,
        )
        .unwrap();
        assert_eq!(r["enabled"], false);
        assert_eq!(
            std::fs::read_to_string(win.join("system.ini")).unwrap(),
            INI_TEXT
        );
        assert!(
            !std::fs::read_to_string(d.join("system.reg"))
                .unwrap()
                .contains("cdaudio")
        );
        assert_eq!(
            install(
                &d,
                "win32",
                &Sources {
                    x64: None,
                    x86: None
                },
                copy
            )
            .unwrap()["enabled"],
            false
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}

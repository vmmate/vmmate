//! Kernel-level anti-cheat detection for installed apps (release-v1 R3): games protected by
//! these refuse to run, or get the account banned, under any Windows compatibility layer on a
//! Mac (they need a Windows kernel driver). vmmate installs the app anyway and labels it "not
//! supported" instead of letting a person find out at launch. Policy as CodeWeavers'
//! (docs/compat/targets-consumer.md: CrossOver does not support anti-cheat games either).
//!
//! What is looked at: names only (never contents), in the program's own folder down to
//! [`DEPTH`] levels, the folder above it, and the folders the system-wide anti-cheat services
//! install into. Links are not followed (the environment is guest-writable) and the walk stops
//! after [`MAX_ENTRIES`] names.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

const DEPTH: usize = 3;
const MAX_ENTRIES: usize = 4000;

/// (lowercase file or folder name, anti-cheat it marks).
const MARKERS: &[(&str, &str)] = &[
    ("easyanticheat", "Easy Anti-Cheat"),
    ("easyanticheat_eos", "Easy Anti-Cheat"),
    ("easyanticheat_setup.exe", "Easy Anti-Cheat"),
    ("easyanticheat_eos_setup.exe", "Easy Anti-Cheat"),
    ("start_protected_game.exe", "Easy Anti-Cheat"),
    ("battleye", "BattlEye"),
    ("beservice.exe", "BattlEye"),
    ("beservice_x64.exe", "BattlEye"),
    ("beclient_x64.dll", "BattlEye"),
    ("riot vanguard", "Riot Vanguard"),
    ("vgk.sys", "Riot Vanguard"),
    ("vgc.exe", "Riot Vanguard"),
    ("gameguard", "nProtect GameGuard"),
    ("gamemon.des", "nProtect GameGuard"),
    ("xigncode", "XIGNCODE3"),
    ("x3.xem", "XIGNCODE3"),
    ("pnkbstra.exe", "PunkBuster"),
    ("pnkbstrb.exe", "PunkBuster"),
    ("pbsvc.exe", "PunkBuster"),
    ("anticheatexpert", "Anti-Cheat Expert"),
    ("ace-base.sys", "Anti-Cheat Expert"),
    ("mhyprot2.sys", "mhyprot"),
    ("mhyprot3.sys", "mhyprot"),
    ("faceit ac", "FACEIT"),
    ("faceit.sys", "FACEIT"),
    ("eaanticheat", "EA AntiCheat"),
    ("eaanticheat.gameservicelauncher.exe", "EA AntiCheat"),
    ("denuvo anti-cheat", "Denuvo Anti-Cheat"),
    ("denuvo-anti-cheat.sys", "Denuvo Anti-Cheat"),
    ("equ8", "EQU8"),
    ("ricochet", "RICOCHET"),
];

fn marker(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    MARKERS.iter().find(|(m, _)| *m == n).map(|(_, a)| *a)
}

/// Where system-wide anti-cheat services install, relative to `drive_c`.
const SYSTEM_DIRS: &[(&str, &str)] = &[
    ("Program Files/Riot Vanguard", "Riot Vanguard"),
    ("Program Files/EA/AC", "EA AntiCheat"),
    ("Program Files/EasyAntiCheat", "Easy Anti-Cheat"),
    ("Program Files (x86)/EasyAntiCheat", "Easy Anti-Cheat"),
    ("Program Files/Common Files/BattlEye", "BattlEye"),
    ("Program Files (x86)/Common Files/BattlEye", "BattlEye"),
    ("Program Files/FACEIT AC", "FACEIT"),
    ("Program Files/Denuvo Anti-Cheat", "Denuvo Anti-Cheat"),
];

struct Walk {
    left: usize,
}

impl Walk {
    /// Walk the open directory `fd` (`shown` names it in errors). Every level is opened from its
    /// parent's descriptor with O_NOFOLLOW: a folder a running program swaps for a link after it
    /// was listed is not followed.
    fn dir(
        &mut self,
        fd: &std::os::fd::OwnedFd,
        shown: &Path,
        depth: usize,
    ) -> Option<&'static str> {
        let names = crate::guestfs::list_at_max(fd, shown, self.left).ok()?;
        let mut subdirs = vec![];
        for n in names {
            if self.left == 0 {
                return None;
            }
            self.left -= 1;
            let name = n.to_string_lossy();
            if let Some(a) = marker(&name) {
                return Some(a);
            }
            if depth > 0 {
                subdirs.push(n);
            }
        }
        subdirs.into_iter().find_map(|n| {
            let os = std::ffi::OsStr::from_bytes(n.as_bytes());
            // a link or a file: None (open_sub never follows a link)
            let sub = crate::guestfs::open_sub(fd, os, shown).ok()??;
            self.dir(&sub, &shown.join(os), depth - 1)
        })
    }
}

/// The host path of a `C:\` path under the environment directory, if it stays inside drive_c.
fn host_dir_of(env_dir: &Path, dos_exe: &str) -> Option<PathBuf> {
    let rest = dos_exe
        .strip_prefix("C:\\")
        .or_else(|| dos_exe.strip_prefix("c:\\"))?;
    let comps: Vec<&str> = rest.split('\\').filter(|c| !c.is_empty()).collect();
    if comps
        .iter()
        .any(|c| *c == ".." || *c == "." || c.contains('/'))
        || comps.len() < 2
    {
        return None;
    }
    let mut p = env_dir.join("drive_c");
    for c in &comps[..comps.len() - 1] {
        p.push(c);
    }
    Some(p)
}

/// The anti-cheat an installed program uses, if any (see the module docs).
pub fn detect(env_dir: &Path, dos_exe: &str) -> Option<&'static str> {
    let mut w = Walk { left: MAX_ENTRIES };
    let drive_c = env_dir.join("drive_c");
    if let Some(d) = host_dir_of(env_dir, dos_exe) {
        // no link anywhere between drive_c and the folder
        if crate::env::no_symlinks_in_parents(&drive_c, &d).is_ok()
            && std::fs::symlink_metadata(&d).is_ok_and(|m| m.is_dir())
        {
            if let Ok(fd) = crate::guestfs::open_dir(&drive_c, &d)
                && let Some(a) = w.dir(&fd, &d, DEPTH)
            {
                return Some(a);
            }
            if let Some(up) = d
                .parent()
                .filter(|u| u.starts_with(&drive_c) && *u != drive_c)
                && let Ok(fd) = crate::guestfs::open_dir(&drive_c, up)
                && let Some(a) = w.dir(&fd, up, 0)
            {
                return Some(a);
            }
        }
    }
    SYSTEM_DIRS.iter().find_map(|(rel, name)| {
        let p = drive_c.join(rel);
        (crate::env::no_symlinks_in_parents(&drive_c, &p).is_ok()
            && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()))
        .then_some(*name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("vmm-ac-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(p.join("drive_c")).unwrap();
        p
    }

    #[test]
    fn finds_markers_near_the_program_and_system_wide() {
        let e = tmp("near");
        let game = e.join("drive_c/Program Files/Game");
        std::fs::create_dir_all(game.join("bin/EasyAntiCheat")).unwrap();
        std::fs::write(game.join("bin/game.exe"), b"").unwrap();
        assert_eq!(
            detect(&e, "C:\\Program Files\\Game\\bin\\game.exe"),
            Some("Easy Anti-Cheat")
        );
        // a marker one folder above the program
        let g2 = e.join("drive_c/Games/Shooter/Binaries");
        std::fs::create_dir_all(&g2).unwrap();
        std::fs::write(e.join("drive_c/Games/Shooter/BEService_x64.exe"), b"").unwrap();
        assert_eq!(
            detect(&e, "C:\\Games\\Shooter\\Binaries\\s.exe"),
            Some("BattlEye")
        );
        // nothing
        let clean = tmp("clean");
        std::fs::create_dir_all(clean.join("drive_c/Program Files/Editor")).unwrap();
        assert_eq!(detect(&clean, "C:\\Program Files\\Editor\\ed.exe"), None);
        // system-wide service
        std::fs::create_dir_all(clean.join("drive_c/Program Files/Riot Vanguard")).unwrap();
        assert_eq!(
            detect(&clean, "C:\\Program Files\\Editor\\ed.exe"),
            Some("Riot Vanguard")
        );
        let _ = std::fs::remove_dir_all(&e);
        let _ = std::fs::remove_dir_all(&clean);
    }

    #[test]
    fn links_and_escapes_are_not_followed() {
        let e = tmp("links");
        let outside = tmp("outside");
        std::fs::create_dir_all(outside.join("EasyAntiCheat")).unwrap();
        std::fs::create_dir_all(e.join("drive_c/Program Files")).unwrap();
        std::os::unix::fs::symlink(&outside, e.join("drive_c/Program Files/Game")).unwrap();
        assert_eq!(detect(&e, "C:\\Program Files\\Game\\game.exe"), None);
        assert_eq!(detect(&e, "C:\\..\\..\\x\\game.exe"), None);
        assert_eq!(detect(&e, "D:\\Game\\game.exe"), None);
        let _ = std::fs::remove_dir_all(&e);
        let _ = std::fs::remove_dir_all(&outside);
    }
}

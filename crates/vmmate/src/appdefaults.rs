//! Per-game DLL choices for processes a launcher starts (docs/designs/no-bottles.md §3.6):
//! Wine's own per-exe mechanism, `HKCU\Software\Wine\AppDefaults\<exe>\DllOverrides`, written
//! host-side into the environment's `user.reg` while the environment is stopped (the hive-edit
//! rule of hostid.rs: never into a running wineserver's hives), diffed against what vmmate wrote
//! last (the state file `<home>/apps/profiles/<env>.appdefaults.json`, outside the guest's tree:
//! the Steam designation's scan trusts it), so an unchanged set writes nothing.
//!
//! Only plain ASCII exe names are written (steamlogin's `game_appdefaults` rule, so the Steam
//! designation's registry scan accepts them), never one of Steam's or vmmate's programs, and
//! only allowlisted DLL names with fixed load orders: nothing needs escaping, and a name that
//! would is refused. Two choices for one exe name (two titles sharing it) write nothing for
//! that name (§6 risk 2).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::{Error, Result};

/// exe (lower case) -> [(dll, `WINEDLLOVERRIDES`-style letters)].
pub type Choices = BTreeMap<String, Vec<(String, String)>>;

/// Most programs and DLLs per program written.
pub const MAX_EXES: usize = 2048;
const MAX_DLLS: usize = 32;
/// Library scan bounds (review P1).
pub const SCAN_DEPTH: usize = 4;
pub const SCAN_MAX: usize = 50_000;

/// Programs never given AppDefaults by vmmate: Steam's own and vmmate's (the designation's
/// registry scan counts their keys) and Wine's shell.
const NEVER: &[&str] = &[
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "gameoverlayui.exe",
    "gameoverlayui64.exe",
    "steamerrorreporter.exe",
    "steamerrorreporter64.exe",
    "gldriverquery.exe",
    "gldriverquery64.exe",
    "vulkandriverquery.exe",
    "vulkandriverquery64.exe",
    "x86launcher.exe",
    "x64launcher.exe",
    "helper.exe",
    "explorer.exe",
    "services.exe",
    "wineboot.exe",
];

/// Whether vmmate writes AppDefaults for `exe` (lower case): a plain ASCII `.exe` name.
pub fn writable_exe(exe: &str) -> bool {
    exe.len() > 4
        && exe.len() <= 64
        && exe.ends_with(".exe")
        && exe.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b' ')
        })
        && !NEVER.contains(&exe)
}

fn mode_value(letters: &str) -> Option<&'static str> {
    Some(match letters {
        "n,b" => "native,builtin",
        "b,n" => "builtin,native",
        "n" => "native",
        "b" => "builtin",
        "" => "",
        _ => return None,
    })
}

/// Merge one program's choices into `into`; a second, different set for the same exe name is
/// a conflict: the name is dropped and reported in `conflicts`.
pub fn add(
    into: &mut Choices,
    conflicts: &mut Vec<String>,
    exe: &str,
    dlls: Vec<(String, String)>,
) {
    let exe = exe.to_lowercase();
    if conflicts.contains(&exe) || dlls.is_empty() {
        return;
    }
    let mut dlls = dlls;
    dlls.sort();
    dlls.dedup();
    match into.get(&exe) {
        Some(prev) if *prev != dlls => {
            into.remove(&exe);
            conflicts.push(exe);
        }
        Some(_) => {}
        None => {
            into.insert(exe, dlls);
        }
    }
}

/// The `user.reg` blocks for `choices` (programs and DLLs that cannot be written are skipped
/// and named in the second value).
pub fn reg_text(choices: &Choices, now_s: u64) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut skipped = vec![];
    // FILETIME: 100 ns since 1601
    let ft = (now_s + 11_644_473_600) * 10_000_000;
    for (exe, dlls) in choices.iter().take(MAX_EXES) {
        if !writable_exe(exe) {
            skipped.push(exe.clone());
            continue;
        }
        let lines: Vec<String> = dlls
            .iter()
            .take(MAX_DLLS)
            .filter_map(|(d, m)| {
                let ok = vmmate_compatdb::profile::dll_allowed(d)
                    || vmmate_compatdb::facts::PROXY_DLLS.contains(&d.as_str());
                let v = mode_value(m)?;
                ok.then(|| format!("\"{d}\"=\"{v}\"\n"))
            })
            .collect();
        if lines.is_empty() {
            skipped.push(exe.clone());
            continue;
        }
        out.push_str(&format!(
            "\n[Software\\\\Wine\\\\AppDefaults\\\\{exe}\\\\DllOverrides] {now_s}\n#time={ft:x}\n"
        ));
        for l in lines {
            out.push_str(&l);
        }
    }
    (out, skipped)
}

/// `user.reg` without the values vmmate wrote: `owned` maps a program (lower case) to the DLL
/// names it wrote under `AppDefaults\<exe>\DllOverrides`. Other values of that key (a
/// person's winecfg choices) stay; a key left with none is removed whole (a block runs from its
/// key line to the next blank line or key line).
pub fn strip_blocks(text: &str, owned: &BTreeMap<String, Vec<String>>) -> String {
    let heads: Vec<(String, &Vec<String>)> = owned
        .iter()
        .map(|(e, d)| {
            (
                format!("[software\\\\wine\\\\appdefaults\\\\{e}\\\\dlloverrides]"),
                d,
            )
        })
        .collect();
    let mut out = String::with_capacity(text.len());
    // the block being filtered: its lines and the DLL names to drop
    let mut block: Option<(Vec<&str>, &Vec<String>)> = None;
    let flush = |out: &mut String, block: &mut Option<(Vec<&str>, &Vec<String>)>| {
        if let Some((lines, drop)) = block.take() {
            let kept: Vec<&str> = lines[1..]
                .iter()
                .copied()
                .filter(|l| {
                    let t = l.trim_start().to_ascii_lowercase();
                    !drop.iter().any(|d| t.starts_with(&format!("\"{d}\"=")))
                })
                .collect();
            if kept
                .iter()
                .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            {
                out.push_str(lines[0]);
                for l in kept {
                    out.push_str(l);
                }
            }
        }
    };
    for line in text.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with('[') {
            flush(&mut out, &mut block);
            let l = t.to_ascii_lowercase();
            if let Some((_, d)) = heads.iter().find(|(h, _)| l.starts_with(h.as_str())) {
                block = Some((vec![line], d));
                continue;
            }
        } else if line.trim().is_empty() && block.is_some() {
            flush(&mut out, &mut block);
            continue;
        }
        match &mut block {
            Some((lines, _)) => lines.push(line),
            None => out.push_str(line),
        }
    }
    flush(&mut out, &mut block);
    out
}

/// The programs of `choices` that [`reg_text`] writes a block for.
fn written(choices: &Choices) -> Choices {
    let (_, skipped) = reg_text(choices, 0);
    choices
        .iter()
        .take(MAX_EXES)
        .filter(|(e, _)| !skipped.contains(e))
        .map(|(e, d)| (e.clone(), d.clone()))
        .collect()
}

/// Whether `user.reg` has a block head for each program of `choices` that gets one.
fn blocks_present(env_dir: &Path, choices: &Choices) -> bool {
    let w = written(choices);
    if w.is_empty() {
        return true;
    }
    let Ok(b) = crate::guestfs::read_capped(env_dir, &env_dir.join("user.reg"), 512 << 20) else {
        return false;
    };
    let text = String::from_utf8_lossy(&b).to_ascii_lowercase();
    w.keys().all(|e| {
        text.contains(&format!(
            "[software\\\\wine\\\\appdefaults\\\\{e}\\\\dlloverrides]"
        ))
    })
}

/// Whether program `exe`'s choices `dlls` are in place in a stopped environment's `user.reg`
/// (the state file names them and their block is there). No choices: nothing to be in place.
pub fn in_place(env_dir: &Path, state: &Path, exe: &str, mut dlls: Vec<(String, String)>) -> bool {
    dlls.sort();
    dlls.dedup();
    if dlls.is_empty() {
        return true;
    }
    let mut one = Choices::new();
    one.insert(exe.to_lowercase(), dlls);
    read_state(state).get(&exe.to_lowercase()) == one.values().next()
        && blocks_present(env_dir, &one)
}

/// Whether vmmate has AppDefaults values in this environment (its state file `state`,
/// `profile::appdefaults_state`, names some).
pub fn any_written(state: &Path) -> bool {
    !read_state(state).is_empty()
}

/// The AppDefaults values vmmate wrote into the environment (its state file).
pub fn state_of(state: &Path) -> Choices {
    read_state(state)
}

/// Whether `state` ([`state_of`]) holds `dll` = `value` for `AppDefaults\<exe>\DllOverrides` as
/// `reg_text` writes it (exe and dll lower case, the value compared as written). The Steam
/// designation's scan exempts only these.
pub fn wrote(state: &Choices, exe: &str, dll: &str, value: &str) -> bool {
    let ok = vmmate_compatdb::profile::dll_allowed(dll)
        || vmmate_compatdb::facts::PROXY_DLLS.contains(&dll);
    ok && writable_exe(exe)
        && state.get(exe).is_some_and(|d| {
            d.iter()
                .any(|(n, m)| n == dll && mode_value(m).is_some_and(|v| v == value))
        })
}

/// The state file is the controller's own (under its home, never the guest's tree), read
/// without following a link.
fn read_state(state: &Path) -> Choices {
    crate::profile::read_own(state, 1 << 20)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Whether `write` would write nothing for `choices`: the state file names them and their blocks
/// are in `user.reg` (the state file alone is not proof: a server that saved its own copy of
/// the hive over an earlier write lost the blocks, and they are written again).
pub fn unchanged(env_dir: &Path, state: &Path, choices: &Choices) -> bool {
    read_state(state) == *choices && (choices.is_empty() || blocks_present(env_dir, choices))
}

/// Write `choices` into a stopped environment's `user.reg` and record them in `state`.
/// `running`: the environment's server is up, so nothing is written (`deferred`). Unchanged
/// choices write nothing. The caller holds the state file's lock (`profile::with_record_lock`).
pub fn write(env_dir: &Path, state: &Path, choices: &Choices, running: bool) -> Result<Value> {
    let old = read_state(state);
    if unchanged(env_dir, state, choices) {
        return Ok(json!({"appdefaults": "unchanged", "programs": choices.len()}));
    }
    if running {
        return Ok(json!({"appdefaults": "deferred", "programs": choices.len()}));
    }
    let user = env_dir.join("user.reg");
    let bytes = crate::guestfs::read_capped(env_dir, &user, 512 << 20)
        .map_err(|e| Error::PolicyViolation(format!("user.reg: {e}")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::PolicyViolation("user.reg is not UTF-8".into()))?;
    // the values vmmate wrote before and writes now; the person's own stay
    let mut owned: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (e, d) in old.iter().chain(choices.iter()) {
        let v = owned.entry(e.clone()).or_default();
        for (n, _) in d {
            if !v.contains(n) {
                v.push(n.clone());
            }
        }
    }
    let mut new = strip_blocks(&text, &owned);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (blocks, skipped) = reg_text(choices, now);
    if !new.ends_with('\n') {
        new.push('\n');
    }
    new.push_str(&blocks);
    let tmp = env_dir.join(format!(".user.reg.vmmate-{}", crate::env::new_id()));
    std::fs::write(&tmp, new.as_bytes())
        .and_then(|()| std::fs::rename(&tmp, &user))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::io_path("write", &user, e)
        })?;
    crate::profile::write_own(state, &serde_json::to_vec(choices).unwrap_or_default())?;
    Ok(json!({"appdefaults": "written", "programs": choices.len(), "skipped": skipped}))
}

/// Program files below `root` (host path) whose lower-case name is in `wanted`: depth
/// [`SCAN_DEPTH`], at most [`SCAN_MAX`] entries looked at, no links followed (d_type).
pub fn scan(root: &Path, wanted: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd {
            seen += 1;
            if seen > SCAN_MAX {
                return out;
            }
            let Ok(e) = e else { continue };
            let Ok(t) = e.file_type() else { continue };
            if t.is_symlink() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_lowercase();
            if t.is_dir() && depth + 1 < SCAN_DEPTH {
                stack.push((e.path(), depth + 1));
            } else if t.is_file() && name.ends_with(".exe") && wanted(&name) {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

/// The library roots of a launcher whose program is at `exe_host`: Steam's
/// `steamapps/common` beside it. Other launchers' roots are the store-tier lane's.
pub fn library_roots(exe_host: &Path) -> Vec<PathBuf> {
    let Some(dir) = exe_host.parent() else {
        return vec![];
    };
    // each one by its own lstat: `steamapps` may be a link a program made, and a look at `common`
    // through it would go wherever it leads (a protected folder: macOS asks the person)
    let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let steamapps = dir.join("steamapps");
    let common = steamapps.join("common");
    if real_dir(&steamapps) && real_dir(&common) {
        vec![common]
    } else {
        vec![]
    }
}

/// A Steam game's app id from `steamapps/appmanifest_<id>.acf` whose `installdir` is the
/// game's folder below `steamapps/common` (bounded: 512 manifests of at most 64 KiB).
pub fn steam_appid_for(game_exe_host: &Path) -> Option<u64> {
    let mut p = game_exe_host.parent()?;
    // .../steamapps/common/<installdir>/...
    let installdir = loop {
        let parent = p.parent()?;
        if parent.file_name()?.eq_ignore_ascii_case("common")
            && parent
                .parent()?
                .file_name()?
                .eq_ignore_ascii_case("steamapps")
        {
            break p.file_name()?.to_string_lossy().into_owned();
        }
        p = parent;
    };
    let steamapps = p.parent()?.parent()?;
    let rd = std::fs::read_dir(steamapps).ok()?;
    for e in rd.take(4096).filter_map(std::result::Result::ok) {
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(id) = n
            .strip_prefix("appmanifest_")
            .and_then(|r| r.strip_suffix(".acf"))
            .and_then(|r| r.parse::<u64>().ok())
        else {
            continue;
        };
        let Ok(b) = crate::guestfs::read_capped(steamapps, &e.path(), 64 << 10) else {
            continue;
        };
        let text = String::from_utf8_lossy(&b);
        let found = text.lines().any(|l| {
            let mut q = l.split('"').filter(|s| !s.trim().is_empty());
            q.next()
                .is_some_and(|k| k.eq_ignore_ascii_case("installdir"))
                && q.next()
                    .is_some_and(|v| v.eq_ignore_ascii_case(&installdir))
        });
        if found {
            return Some(id);
        }
    }
    None
}

/// `steam.exe -applaunch <appid>` for a game below `<Steam>\\steamapps\\common\\` of
/// environment `env_dir` (its app id from the Steam manifests, else its steam_appid.txt) when
/// that Steam's `steam.exe` is there: (steam.exe's C:\\ path, app id).
pub fn applaunch(env_dir: &Path, game_dos: &str) -> Option<(String, u64)> {
    let lower = game_dos.to_ascii_lowercase();
    let at = lower.find("\\steamapps\\common\\")?;
    let steam_dos = format!("{}\\steam.exe", &game_dos[..at]);
    let steam_host = crate::engine::dos_to_host(env_dir, &steam_dos).ok()?;
    let game_host = crate::engine::dos_to_host(env_dir, game_dos).ok()?;
    crate::env::no_symlinks_in_parents(env_dir, &steam_host).ok()?;
    crate::env::no_symlinks_in_parents(env_dir, &game_host).ok()?;
    if !std::fs::symlink_metadata(&steam_host).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let id = steam_appid_for(&game_host)
        .or_else(|| vmmate_compatdb::facts::cached(&game_host).and_then(|f| f.steam_appid))?;
    Some((steam_dos, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-appdef-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn c(v: &[(&str, &[(&str, &str)])]) -> Choices {
        v.iter()
            .map(|(e, d)| {
                (
                    e.to_string(),
                    d.iter()
                        .map(|(a, b)| (a.to_string(), b.to_string()))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn reg_text_escaping_and_refusals() {
        let ch = c(&[
            ("game2.exe", &[("dinput8", "n,b"), ("dxgi", "n,b")]),
            ("steam.exe", &[("dinput8", "n,b")]),
            ("we\"ird.exe", &[("dinput8", "n,b")]),
            ("back\\slash.exe", &[("dinput8", "n,b")]),
            ("\u{fc}ber.exe", &[("dinput8", "n,b")]),
            ("g3.exe", &[("ntdll", "n"), ("version", "x")]),
        ]);
        let (t, skipped) = reg_text(&ch, 1_000);
        assert!(
            t.contains("[Software\\\\Wine\\\\AppDefaults\\\\game2.exe\\\\DllOverrides] 1000\n")
        );
        assert!(t.contains("\"dinput8\"=\"native,builtin\"\n\"dxgi\"=\"native,builtin\"\n"));
        assert!(!t.contains("steam.exe") && !t.contains("ird") && !t.contains("slash"));
        assert!(!t.contains("ber.exe") && !t.contains("ntdll") && !t.contains("g3.exe"));
        assert_eq!(skipped.len(), 5);
        // what is written passes the Steam designation's scan
        let d = tmp("scan");
        std::fs::write(d.join("user.reg"), &t).unwrap();
        std::fs::write(d.join("system.reg"), "").unwrap();
        assert!(crate::steamlogin::guest_env_overrides(&d, &|_| true, &ch).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn conflicts_write_nothing_for_the_name() {
        let mut ch = Choices::new();
        let mut conflicts = vec![];
        add(
            &mut ch,
            &mut conflicts,
            "a.exe",
            vec![("dinput8".into(), "n,b".into())],
        );
        add(
            &mut ch,
            &mut conflicts,
            "A.exe",
            vec![("dinput8".into(), "n,b".into())],
        );
        assert_eq!(ch.len(), 1);
        add(
            &mut ch,
            &mut conflicts,
            "a.exe",
            vec![("dinput8".into(), "b".into())],
        );
        assert!(ch.is_empty());
        add(
            &mut ch,
            &mut conflicts,
            "a.exe",
            vec![("dinput8".into(), "n,b".into())],
        );
        assert!(ch.is_empty(), "stays out once in conflict");
        assert_eq!(conflicts, ["a.exe"]);
    }

    #[test]
    fn writes_only_stopped_and_only_changes() {
        let d = tmp("write");
        let base = "WINE REGISTRY Version 2\n;; All keys relative to \\\\User\\\\S-1-5-21\n\n#arch=win64\n\n[Software\\\\Wine] 1\n\"Version\"=\"win10\"\n";
        std::fs::write(d.join("user.reg"), base).unwrap();
        let ch = c(&[("game2.exe", &[("dinput8", "n,b")])]);
        assert_eq!(
            write(&d, &d.join(".state.json"), &ch, true).unwrap()["appdefaults"],
            "deferred"
        );
        assert_eq!(std::fs::read_to_string(d.join("user.reg")).unwrap(), base);
        assert_eq!(
            write(&d, &d.join(".state.json"), &ch, false).unwrap()["appdefaults"],
            "written"
        );
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(t.starts_with(base) && t.contains("AppDefaults\\\\game2.exe"));
        let mtime = std::fs::metadata(d.join("user.reg"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            write(&d, &d.join(".state.json"), &ch, false).unwrap()["appdefaults"],
            "unchanged"
        );
        assert_eq!(
            std::fs::metadata(d.join("user.reg"))
                .unwrap()
                .modified()
                .unwrap(),
            mtime
        );
        // a new set replaces the old blocks; an empty set removes them
        let ch2 = c(&[("other.exe", &[("version", "n,b")])]);
        write(&d, &d.join(".state.json"), &ch2, false).unwrap();
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(!t.contains("game2.exe") && t.contains("other.exe"));
        assert!(t.contains("\"Version\"=\"win10\""), "other keys stay");
        write(&d, &d.join(".state.json"), &Choices::new(), false).unwrap();
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(!t.contains("AppDefaults"));
        // user.reg as a link: refused
        std::fs::remove_file(d.join("user.reg")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", d.join("user.reg")).unwrap();
        assert!(write(&d, &d.join(".state.json"), &ch, false).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_persons_own_values_stay() {
        let d = tmp("own");
        let base = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\AppDefaults\\\\game.exe\\\\DllOverrides] 1\n#time=1\n\"xinput1_3\"=\"native\"\n\"dinput8\"=\"builtin\"\n\n[Software\\\\Wine] 1\n\"Version\"=\"win10\"\n";
        std::fs::write(d.join("user.reg"), base).unwrap();
        let ch = c(&[("game.exe", &[("dinput8", "n,b")])]);
        assert_eq!(
            write(&d, &d.join(".state.json"), &ch, false).unwrap()["appdefaults"],
            "written"
        );
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(t.contains("\"xinput1_3\"=\"native\""), "{t}");
        assert!(!t.contains("\"dinput8\"=\"builtin\""), "{t}");
        assert!(t.contains("\"dinput8\"=\"native,builtin\""), "{t}");
        // cleared: only vmmate's value goes, the person's key stays
        write(&d, &d.join(".state.json"), &Choices::new(), false).unwrap();
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(
            t.contains("\"xinput1_3\"=\"native\"") && !t.contains("dinput8"),
            "{t}"
        );
        assert!(t.contains("\"Version\"=\"win10\""));
        // a program reg_text cannot write never makes every launch rewrite user.reg
        let bad = c(&[("bad\"name.exe", &[("dinput8", "n,b")])]);
        write(&d, &d.join(".state.json"), &bad, false).unwrap();
        assert_eq!(
            write(&d, &d.join(".state.json"), &bad, false).unwrap()["appdefaults"],
            "unchanged"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn library_scan_is_bounded_and_skips_links() {
        let d = tmp("lib");
        let common = d.join("Steam/steamapps/common");
        std::fs::create_dir_all(common.join("Game2/Bin/Win64")).unwrap();
        std::fs::write(common.join("Game2/Bin/Win64/Game2.exe"), b"MZ").unwrap();
        std::fs::write(common.join("Game2/other.exe"), b"MZ").unwrap();
        std::fs::create_dir_all(common.join("Deep/a/b/c/d")).unwrap();
        std::fs::write(common.join("Deep/a/b/c/d/game2.exe"), b"MZ").unwrap();
        std::os::unix::fs::symlink(common.join("Game2"), common.join("Link")).unwrap();
        std::fs::write(d.join("Steam/steam.exe"), b"MZ").unwrap();
        assert_eq!(
            library_roots(&d.join("Steam/steam.exe")),
            vec![common.clone()]
        );
        // `steamapps` as a link: not looked through, `common` is not even stat'ed
        std::fs::create_dir_all(d.join("Other")).unwrap();
        std::os::unix::fs::symlink(d.join("Steam/steamapps"), d.join("Other/steamapps")).unwrap();
        assert!(library_roots(&d.join("Other/steam.exe")).is_empty());
        let found = scan(&common, &|n| n == "game2.exe");
        assert_eq!(found, vec![common.join("Game2/Bin/Win64/Game2.exe")]);
        // the app id from the manifest whose installdir is the game's folder
        std::fs::write(
            d.join("Steam/steamapps/appmanifest_990080.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"990080\"\n\t\"installdir\"\t\t\"Game2\"\n}\n",
        )
        .unwrap();
        assert_eq!(steam_appid_for(&found[0]), Some(990080));
        assert_eq!(
            steam_appid_for(&common.join("Deep/a/b/c/d/game2.exe")),
            None
        );
        // an icon of a Steam game opens it through Steam
        let env = d.join("env");
        std::fs::create_dir_all(env.join("drive_c")).unwrap();
        std::fs::rename(d.join("Steam"), env.join("drive_c/Steam")).unwrap();
        assert_eq!(
            applaunch(
                &env,
                "C:\\Steam\\steamapps\\common\\Game2\\Bin\\Win64\\Game2.exe"
            ),
            Some(("C:\\Steam\\steam.exe".to_string(), 990080))
        );
        assert_eq!(applaunch(&env, "C:\\Games\\Game2.exe"), None);
        let _ = std::fs::remove_dir_all(&d);
    }
}

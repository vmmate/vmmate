//! The input guard (`input_only` of an environment, set by `env_create` or `launch` in the MCP
//! controller; v1 release plan T9, account safety):
//! `only <entries> <input command> <hwnd> ...` runs the input command only when every window
//! from the one that receives the input up to its top-level window belongs to a process whose
//! program is one of `entries` (a file name, or a full Windows path), and none of those
//! processes has the Steam overlay (GameOverlayRenderer) loaded. The helper resolves owners
//! and modules at send time, again right before a hardware click or key goes out; a refusal
//! sends nothing. Shared with the controller (`#[path]`), so both sides agree on the format.
//!
//! Prior art: Windows UIPI (User Interface Privilege Isolation) refuses SendInput/PostMessage
//! across integrity levels, and only a signed UIAccess program may drive higher windows;
//! AutoHotkey scopes `ControlSend`/`WinActivate` with `ahk_exe <name or path>` (the window's
//! owning process image, case-insensitive); Playwright refuses an action on an element whose
//! frame was detached or belongs to another page. Here the boundary is the game's process,
//! matched by image name or full path at the moment of sending, as `ahk_exe` does.

use std::ffi::OsString;

/// Separates the entries in the `only` argument (`|` cannot be in a Windows path).
pub const SEP: char = '|';
/// Every refusal starts with this; the controller reports it as a policy violation.
pub const REFUSED: &str = "input_only refused";
/// Programs the guard never allows, by file name: Steam's own (the client, its web views and
/// store, the overlay's UI, its service and crash reporters) and Windows/Wine programs that
/// open URLs or run other programs (a `steam://` link opens the store).
pub const DENY: [&str; 47] = [
    "steam.exe",
    "steamwebhelper.exe",
    "gameoverlayui.exe",
    "gameoverlayui64.exe",
    "steamservice.exe",
    "steamerrorreporter.exe",
    "steamerrorreporter64.exe",
    "explorer.exe",
    "rundll32.exe",
    "start.exe",
    "winebrowser.exe",
    "cmd.exe",
    "conhost.exe",
    "iexplore.exe",
    "mshta.exe",
    "hh.exe",
    "wscript.exe",
    "cscript.exe",
    "powershell.exe",
    "control.exe",
    "winhlp32.exe",
    "taskmgr.exe",
    "wineconsole.exe",
    "progman.exe",
    "winefile.exe",
    "regedit.exe",
    "reg.exe",
    "msiexec.exe",
    "regsvr32.exe",
    "winecfg.exe",
    "notepad.exe",
    "wmic.exe",
    "schtasks.exe",
    "forfiles.exe",
    "xcopy.exe",
    "attrib.exe",
    "robocopy.exe",
    "certutil.exe",
    "bitsadmin.exe",
    "pwsh.exe",
    "sc.exe",
    "runas.exe",
    "winedbg.exe",
    "wordpad.exe",
    "write.exe",
    "uninstaller.exe",
    "cmstp.exe",
];
/// Where a Steam environment's guard entries must be: a game's own folder in the Steam
/// library (normalised; an agent-chosen name could be any command runner).
pub const STEAM_COMMON: &str = "c:\\program files (x86)\\steam\\steamapps\\common\\";
/// The one Steam client a guarded launch may start (normalised): the Steam environment's own.
pub const STEAM_EXE: &str = "c:\\program files (x86)\\steam\\steam.exe";
/// Steam client flags a guarded launch may pass before `-applaunch <appid>` (the harness's;
/// `-noverifyfiles` and `-norepairfiles` keep the bootstrapper from restoring the overlay DLLs
/// games-v1 renamed, without them in this list every play run was refused).
pub const STEAM_FLAGS: [&str; 6] = [
    "-silent",
    "-cef-disable-gpu",
    "-cef-disable-gpu-compositing",
    "-websocket",
    "-noverifyfiles",
    "-norepairfiles",
];
/// File types a guarded environment never gets through `install` (programs, libraries,
/// scripts, links and installers: one could be planted under an allowed program's name).
pub const NO_INSTALL: [&str; 21] = [
    "exe", "dll", "com", "bat", "cmd", "scr", "pif", "lnk", "url", "msi", "ps1", "vbs", "js",
    "jse", "wsf", "hta", "cpl", "reg", "inf", "ocx", "sys",
];
/// The Steam overlay's in-process DLLs: loaded in a target process, input is refused.
pub const OVERLAY_DLLS: [&str; 2] = ["gameoverlayrenderer.dll", "gameoverlayrenderer64.dll"];
/// `only <names> check <hwnd>`: no request, only the guard's window check (a window read under
/// a Steam guard).
pub const CHECK: &str = "check";
/// The helper commands `only` may wrap.
pub const INPUT_COMMANDS: [&str; 6] = ["click", "type", "set_text", "key", "menu", "close"];

/// Lowercase, `\` separators, no surrounding blanks: how entries and images are compared.
fn norm(s: &str) -> String {
    s.trim().replace('/', "\\").to_lowercase()
}

/// The file name of a Windows path, without the trailing dots and blanks Windows ignores.
fn base(path: &str) -> &str {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .trim_end_matches(['.', ' '])
}

/// Whether a (normalised) entry is a full path rather than a file name.
fn is_path(entry: &str) -> bool {
    entry.contains('\\')
}

/// Entries for the guard, as `env_create` and `launch` take them: program file names
/// (`"tf_win64.exe"`) or full Windows paths (`"C:\\...\\tf_win64.exe"`), at least one, none of
/// them a `DENY` program; normalised, sorted and deduplicated.
pub fn validate(list: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let n = norm(raw);
        let b = base(&n);
        let bad_char = |c: char| matches!(c, '*' | '?' | '"' | '<' | '>' | SEP) || c.is_control();
        let ok = if is_path(&n) {
            let bytes = n.as_bytes();
            bytes.len() > 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && bytes[2] == b'\\'
                && !n[2..].contains(':')
                && !n.chars().any(bad_char)
                && n[3..]
                    .split('\\')
                    .all(|c| !c.is_empty() && c != "." && c != "..")
        } else {
            !n.is_empty() && !n.contains(':') && !n.chars().any(bad_char)
        };
        if !ok || n.len() > 1024 || b.is_empty() {
            return Err(format!(
                "input_only takes program file names (\"tf_win64.exe\") or full Windows paths (\"C:\\\\Games\\\\tf_win64.exe\"): {raw:?}"
            ));
        }
        if DENY.contains(&b) {
            return Err(format!(
                "input_only never allows {b} (Steam's own programs and programs that open links or run others): name the game's program"
            ));
        }
        out.push(n);
    }
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err("input_only needs at least one program, e.g. [\"tf_win64.exe\"]".into());
    }
    Ok(out)
}

/// A Steam environment's entries (`validate`'s, then each a full `.exe` path below a game's folder
/// in `STEAM_COMMON`): bare names and other folders are refused.
pub fn validate_steam(list: &[String]) -> Result<Vec<String>, String> {
    let out = validate(list)?;
    for e in &out {
        let game = e.strip_prefix(STEAM_COMMON).unwrap_or("");
        if !is_path(e) || !e.ends_with(".exe") || !game.contains('\\') {
            return Err(format!(
                "input_only of a Steam environment takes only the game's full .exe path under C:\\Program Files (x86)\\Steam\\steamapps\\common\\<game folder>\\: {e:?}"
            ));
        }
    }
    Ok(out)
}

/// A `steam_appid` as `env_create` takes it: 1 to 10 digits.
pub fn validate_appid(id: &str) -> Result<String, String> {
    if id.is_empty() || id.len() > 10 || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err(format!(
            "steam_appid is the game's Steam app id (digits): {id:?}"
        ));
    }
    Ok(id.to_string())
}

/// A Steam guard's game arguments as `base_guard` takes them (the manifest's, exact): up to 32,
/// each 1 to 256 characters, none a shell metacharacter, control character, link or
/// `-applaunch` (an argument could hand the game a command line).
pub fn validate_args(args: &[String]) -> Result<Vec<String>, String> {
    let bad = |a: &String| {
        let l = a.to_lowercase();
        a.is_empty()
            || a.len() > 256
            || a.chars()
                .any(|c| c.is_control() || matches!(c, '"' | '%' | '^' | '&' | '|' | '<' | '>'))
            || l.contains("://")
            || l.contains("steam:")
            || l == "-applaunch"
    };
    if args.len() > 32 {
        return Err(format!(
            "args: at most 32 game arguments, got {}",
            args.len()
        ));
    }
    if let Some(a) = args.iter().find(|a| bad(a)) {
        return Err(format!(
            "args are the game's own arguments (no quotes, % ^ & | < >, links or -applaunch; 1 to 256 characters): {a:?}"
        ));
    }
    if let Some(a) = args.iter().find(|a| runs_a_program(a)) {
        return Err(format!(
            "args never take a switch that names a program to run or turns a sandbox or debugger on (Chromium, CEF, Electron, NW.js): {a:?}"
        ));
    }
    Ok(args.to_vec())
}

/// Chromium/CEF switches (name after `--`, `-` or `/`, before any `=`) that start another
/// program, drop the sandbox or open a debugger or extension: `--gpu-launcher=cmd` and
/// `--gpu-launcher cmd` alike (the name alone is refused). Suffixes catch the families
/// (`*-launcher`, `*-cmd-prefix`, `*-subprocess-path`, `*-startup-dialog`).
const PROGRAM_SWITCHES: [&str; 17] = [
    "gpu-launcher",
    "renderer-cmd-prefix",
    "utility-cmd-prefix",
    "browser-subprocess-path",
    "no-sandbox",
    "ppapi-plugin-launcher",
    "plugin-launcher",
    "nacl-loader-cmd-prefix",
    "nacl-gdb",
    "remote-debugging-port",
    "remote-debugging-pipe",
    "remote-debugging-address",
    "remote-debugging-socket-name",
    "load-extension",
    "js-flags",
    "disable-gpu-sandbox",
    "inspect",
];

fn runs_a_program(arg: &str) -> bool {
    let l = arg.to_lowercase();
    let name = l
        .trim_start_matches(['-', '/'])
        .split('=')
        .next()
        .unwrap_or("");
    !name.is_empty()
        && (PROGRAM_SWITCHES.contains(&name)
            || name.starts_with("inspect")
            || name.ends_with("-sandbox")
            || [
                "launcher",
                "cmd-prefix",
                "subprocess-path",
                "startup-dialog",
                "debugger",
            ]
            .iter()
            .any(|s| name.ends_with(s)))
}

/// Whether the process image at `image` (its full path) is allowed by `entries`: a path entry
/// matches the whole path, a name entry the file name (case-insensitive).
pub fn allowed(image: &str, entries: &[String]) -> bool {
    let img = norm(image);
    let b = base(&img);
    !b.is_empty()
        && entries
            .iter()
            .any(|e| if is_path(e) { *e == img } else { e == b })
}

/// Whether `launch`/`run` may start `exe` (a C:\ path) with `args` under the guard: an
/// allowed program, or Steam starting a game (`steam.exe ... -applaunch <appid> ...`); never
/// with a `steam://` link among the arguments. `pinned`: a Steam guard's stored game arguments,
/// the only ones an allowed program or the game behind `-applaunch` gets. `harness`:
/// the harness's unguarded controller, which may also run `steam.exe -shutdown`.
pub fn launch_allowed(
    exe: &str,
    args: &[String],
    entries: &[String],
    appid: Option<&str>,
    pinned: Option<&[String]>,
    harness: bool,
) -> Result<(), String> {
    let link = |a: &String| {
        let a = a.to_lowercase().replace(['^', '"'], "");
        a.contains("://") || a.contains("steam:")
    };
    if let Some(a) = args.iter().find(|a| link(a)) {
        return Err(format!(
            "{REFUSED}: a link argument may open the store or a browser ({a:?}); nothing was started"
        ));
    }
    if allowed(exe, entries) {
        return match pinned {
            Some(p) if args != p => Err(format!(
                "{REFUSED}: {exe} starts only with its guard's arguments {p:?}; nothing was started"
            )),
            _ => Ok(()),
        };
    }
    // the Steam client itself: only the environment's own, only its known flags, then
    // -applaunch <the guard's appid>, exactly once (what follows goes to the game)
    if norm(exe) == STEAM_EXE {
        if harness && matches!(args, [a] if a.eq_ignore_ascii_case("-shutdown")) {
            return Ok(());
        }
        let Some(appid) = appid else {
            return Err(format!(
                "{REFUSED}: this environment's guard has no steam_appid, so steam.exe is not started; nothing was started"
            ));
        };
        let flags = args
            .iter()
            .take_while(|a| STEAM_FLAGS.iter().any(|f| a.eq_ignore_ascii_case(f)))
            .count();
        let once = args
            .iter()
            .filter(|a| a.eq_ignore_ascii_case("-applaunch"))
            .count()
            == 1;
        let ours = matches!(&args[flags..], [k, id, rest @ ..] if k.eq_ignore_ascii_case("-applaunch") && id == appid && pinned.is_none_or(|p| rest == p));
        if once && ours {
            return Ok(());
        }
        return Err(format!(
            "{REFUSED}: steam.exe starts only with [-silent ...] -applaunch {appid} {}, once; nothing was started",
            pinned.unwrap_or_default().join(" ")
        ));
    }
    Err(format!(
        "{REFUSED}: {exe} is not one of {} (or C:\\Program Files (x86)\\Steam\\steam.exe [-silent ...] -applaunch <appid>); nothing was started",
        entries.join(", ")
    ))
}

/// Whether `install` may put a file named `name` into a guarded environment: never a program,
/// library, script, link or installer (`NO_INSTALL`), an allowed program's or a `DENY` name.
pub fn install_allowed(name: &str, entries: &[String]) -> Result<(), String> {
    let n = norm(name);
    let b = base(&n);
    let ext = b.rsplit_once('.').map_or("", |(_, e)| e);
    if b.is_empty()
        || NO_INSTALL.contains(&ext)
        || DENY.contains(&b)
        || entries.iter().any(|e| base(e) == b)
    {
        return Err(format!(
            "{REFUSED}: install of {name:?} into an environment under input_only (no programs, libraries, scripts or links); nothing was copied"
        ));
    }
    Ok(())
}

/// Whether `end_session` may ask the hidden windows of programs in `folder`: only the folder
/// of a path entry (the game's own).
pub fn folder_allowed(folder: &str, entries: &[String]) -> bool {
    let f = norm(folder);
    let f = f.trim_end_matches('\\');
    !f.is_empty()
        && entries
            .iter()
            .filter(|e| is_path(e))
            .any(|e| e.rsplit_once('\\').is_some_and(|(dir, _)| dir == f))
}

/// Whether a loaded module (its name) is the program at `image` (its own exe module).
pub fn same_program(module: &str, image: &str) -> bool {
    let m = norm(module);
    let i = norm(image);
    !base(&m).is_empty() && base(&m) == base(&i)
}

/// The guarded helper request: `only <entries> <args...>` (`args` as the controller sends them,
/// `fg` and `sync` prefixes included).
pub fn wrap(entries: &[String], args: Vec<OsString>) -> Vec<OsString> {
    let mut v = Vec::with_capacity(args.len() + 2);
    v.push(OsString::from("only"));
    v.push(entries.join(&SEP.to_string()).into());
    v.extend(args);
    v
}

/// The `only` argument's entries (normalised; empty ones dropped).
pub fn names(arg: &str) -> Vec<String> {
    arg.split(SEP).map(norm).filter(|n| !n.is_empty()).collect()
}

/// The window a wrapped request targets: `[fg] [sync <ms>] <input command> <hwnd> ...`. Any
/// other request, a missing or non-positive window handle (input with no window would go to
/// whichever window is in front), and Steam's overlay chord are refused.
pub fn target(rest: &[&str]) -> Result<i64, String> {
    let mut i = usize::from(rest.first() == Some(&"fg"));
    if rest.get(i) == Some(&"sync") {
        i += 2;
    }
    let cmd = rest.get(i).copied().unwrap_or("");
    if !INPUT_COMMANDS.contains(&cmd) && !(cmd == CHECK && i == 0) {
        return Err(format!("{REFUSED}: not an input command: {cmd:?}"));
    }
    let h = match rest.get(i + 1).and_then(|h| h.parse::<i64>().ok()) {
        Some(h) if h > 0 => h,
        _ => return Err(no_window()),
    };
    if cmd == "key" && rest.get(i + 2).is_some_and(|k| overlay_chord(k)) {
        return Err(format!(
            "{REFUSED}: shift+tab opens the Steam overlay (its store and browser) inside the game; nothing was sent"
        ));
    }
    Ok(h)
}

/// Whether key name `k` is Steam's default overlay chord, shift+tab (in any order or case).
pub fn overlay_chord(k: &str) -> bool {
    let mut parts: Vec<String> = k.split('+').map(|p| p.trim().to_lowercase()).collect();
    parts.sort();
    parts == ["shift", "tab"]
}

/// The refusal for input with no target window.
pub fn no_window() -> String {
    format!(
        "{REFUSED}: no target window (hwnd); with input_only every input names a window of the allowed programs; nothing was sent"
    )
}

/// The refusal for window `hwnd` of process `pid`, whose image is `image`.
pub fn refusal(hwnd: i64, pid: u32, image: &str, entries: &[String]) -> String {
    format!(
        "{REFUSED}: window {hwnd} belongs to {image} (pid {pid}), not to {}; nothing was sent",
        entries.join(", ")
    )
}

/// Whether a loaded module (its name or path) is the Steam overlay's.
pub fn is_overlay(module: &str) -> bool {
    OVERLAY_DLLS.contains(&base(&norm(module)))
}

/// Whether a module path is a 32-bit system module (`C:\windows\syswow64\...`): the proof that a
/// module scan of a 32-bit (WoW64) process saw its 32-bit modules, where a 32-bit
/// GameOverlayRenderer.dll would be.
pub fn is_wow64_module(path: &str) -> bool {
    norm(path).starts_with("c:\\windows\\syswow64\\")
}

/// The refusal for a 32-bit process whose 32-bit module list showed no 32-bit system module.
pub fn wow64_unproven(pid: u32, image: &str) -> String {
    format!(
        "{REFUSED}: {image} (pid {pid}) is 32-bit and its 32-bit module list showed no 32-bit system module, so a 32-bit GameOverlayRenderer cannot be ruled out; nothing was sent"
    )
}

/// The 32-bit module verdict for a WoW64 target scanned from a 64-bit helper: `Ok(Some(name))`
/// when any 32-bit module is the Steam overlay, `Err(refusal)` when the 32-bit list is empty,
/// holds any module handle above 4 GiB (WoW64 modules always load below 4 GiB), lacks the
/// program itself, or shows no 32-bit system module (`ntdll.dll` or `kernel32.dll`) whose
/// handle is absent from the 64-bit list, and `Ok(None)` when clean and proven.
pub fn wow64_modules(
    mods32: &[(usize, String)],
    mods64: &[usize],
    pid: u32,
    image: &str,
) -> Result<Option<String>, String> {
    if let Some((_, name)) = mods32.iter().find(|(_, name)| is_overlay(name)) {
        return Ok(Some(name.clone()));
    }
    if mods32.is_empty() {
        return Err(format!(
            "{REFUSED}: the 32-bit module list of {image} (pid {pid}) is empty, so a 32-bit GameOverlayRenderer cannot be ruled out; nothing was sent"
        ));
    }
    if mods32.iter().any(|(h, _)| *h > u32::MAX as usize) {
        return Err(format!(
            "{REFUSED}: a module handle of the 32-bit module list of {image} (pid {pid}) lies above 4 GiB, so the list is not a 32-bit one; nothing was sent"
        ));
    }
    if !mods32.iter().any(|(_, name)| same_program(name, image)) {
        return Err(format!(
            "{REFUSED}: the 32-bit module list of {image} (pid {pid}) lacks its own program, so a 32-bit GameOverlayRenderer cannot be ruled out; nothing was sent"
        ));
    }
    let proven = mods32.iter().any(|(h, name)| {
        *h != 0 && matches!(base(&norm(name)), "ntdll.dll" | "kernel32.dll") && !mods64.contains(h)
    });
    if !proven {
        return Err(wow64_unproven(pid, image));
    }
    Ok(None)
}

/// The refusal for a target process with the Steam overlay loaded.
pub fn overlay_refusal(hwnd: i64, pid: u32, image: &str, module: &str) -> String {
    format!(
        "{REFUSED}: GameOverlayRenderer is loaded in {image} (pid {pid}, window {hwnd}: {}); the Steam overlay takes input inside the game; nothing was sent",
        base(module)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    const TF2: &str =
        "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Team Fortress 2\\tf_win64.exe";

    #[test]
    fn entries_are_names_or_full_paths_never_denied_programs() {
        assert_eq!(
            validate(&s(&["re4.exe", "HL2.exe", "hl2.exe", " re4.exe "])).unwrap(),
            s(&["hl2.exe", "re4.exe"])
        );
        assert_eq!(validate(&s(&[TF2])).unwrap(), vec![TF2.to_lowercase()]);
        assert_eq!(
            validate(&s(&["c:/Games/x.exe"])).unwrap(),
            s(&["c:\\games\\x.exe"])
        );
        for bad in [
            "",
            " ",
            "a|b.exe",
            "x?.exe",
            "C:x.exe",
            "games\\x.exe",
            "C:\\",
            "C:\\a\\..\\x.exe",
            "C:\\a\\\\x.exe",
            "\\\\server\\x.exe",
        ] {
            assert!(validate(&s(&[bad])).is_err(), "{bad:?}");
        }
        for denied in DENY {
            assert!(validate(&s(&[denied])).is_err(), "{denied}");
            let p = format!("C:\\windows\\{}", denied.to_uppercase());
            assert!(validate(&s(&[&p])).is_err(), "{p}");
        }
        assert!(validate(&[]).is_err());
    }

    #[test]
    fn the_game_is_allowed_other_programs_are_not() {
        let n = validate(&s(&["hl2.exe"])).unwrap();
        assert!(allowed(&TF2.replace("tf_win64.exe", "HL2.EXE"), &n));
        assert!(!allowed("C:\\Program Files (x86)\\Steam\\steam.exe", &n));
        assert!(!allowed(
            "C:\\Program Files (x86)\\Steam\\bin\\cef\\cef.win7x64\\steamwebhelper.exe",
            &n
        ));
        assert!(!allowed("C:\\x\\hl2.exe.bak", &n));
        assert!(
            validate(&s(&["steam.exe."])).is_err()
                && validate(&s(&["C:\\s\\Steam.exe .."])).is_err()
        );
        assert!(!allowed("C:\\x\\", &n));
        assert!(!allowed("", &n));
        let r = refusal(42, 7, "C:\\Steam\\steamwebhelper.exe", &n);
        assert!(
            r.starts_with(REFUSED)
                && r.contains("C:\\Steam\\steamwebhelper.exe (pid 7)")
                && r.contains("not to hl2.exe"),
            "{r}"
        );
    }

    #[test]
    fn a_path_entry_matches_only_that_path() {
        let n = validate(&s(&[TF2])).unwrap();
        assert!(allowed(TF2, &n));
        assert!(allowed(&TF2.to_uppercase(), &n));
        assert!(!allowed("C:\\evil\\tf_win64.exe", &n));
        assert!(!allowed(&format!("{TF2}x"), &n));
    }

    /// A Steam guard pins the game's arguments: the game started directly or behind -applaunch
    /// gets exactly them; only the harness's controller runs steam.exe -shutdown.
    #[test]
    fn a_steam_guard_pins_the_game_arguments_and_lets_only_the_harness_shut_steam_down() {
        let n = validate_steam(&s(&[TF2])).unwrap();
        let a = |v: &[&str]| s(v);
        let steam = "C:\\Program Files (x86)\\Steam\\steam.exe";
        let id = Some("440");
        let pin = a(&["-novid", "+fps_max", "120"]);
        let p = Some(&pin[..]);
        let ok = |exe: &str, args: &[&str], harness: bool| {
            launch_allowed(exe, &a(args), &n, id, p, harness)
        };
        assert!(ok(TF2, &["-novid", "+fps_max", "120"], false).is_ok());
        assert!(
            ok(
                steam,
                &["-silent", "-applaunch", "440", "-novid", "+fps_max", "120"],
                false
            )
            .is_ok()
        );
        for args in [
            &["-novid"][..],
            &[],
            &["-novid", "+fps_max", "120", "+exec", "x"],
            &["+fps_max", "120", "-novid"],
            &["-novid", "+fps_max", "120", "--gpu-launcher=cmd"],
        ] {
            let e = ok(TF2, args, false).unwrap_err();
            assert!(e.contains("its guard's arguments"), "{e}");
        }
        for args in [
            &["-applaunch", "440"][..],
            &["-applaunch", "440", "-novid", "+fps_max", "120", "-x"],
            &["-applaunch", "440", "-novid"],
        ] {
            assert!(ok(steam, args, false).is_err(), "{args:?}");
        }
        assert!(ok(steam, &["-shutdown"], true).is_ok());
        assert!(ok(steam, &["-SHUTDOWN"], true).is_ok());
        assert!(ok(steam, &["-shutdown"], false).is_err());
        assert!(ok(steam, &["-shutdown", "-x"], true).is_err());
        assert!(ok("C:\\x\\steam.exe", &["-shutdown"], true).is_err());
        assert_eq!(validate_args(&pin).unwrap(), pin);
        assert!(validate_args(&[]).unwrap().is_empty());
        for bad in [
            "",
            "a\"b",
            "%c%",
            "a^b",
            "a&b",
            "a|b",
            "<x",
            "x>",
            "steam://store",
            "-APPLAUNCH",
            "a\nb",
        ] {
            assert!(validate_args(&a(&[bad])).is_err(), "{bad:?}");
        }
        assert!(validate_args(&a(&["x".repeat(257).as_str()])).is_err());
        for bad in [
            "--gpu-launcher=C:\\x\\cmd.exe",
            "--gpu-launcher",
            "--GPU-LAUNCHER=x",
            "-gpu-launcher=x",
            "/gpu-launcher=x",
            "--renderer-cmd-prefix=x",
            "--utility-cmd-prefix",
            "--browser-subprocess-path=x",
            "--no-sandbox",
            "--disable-gpu-sandbox",
            "--remote-debugging-port=9222",
            "--load-extension=x",
            "--inspect-brk",
            "--js-flags=--allow-natives-syntax",
            "--some-new-launcher=x",
            "--renderer-startup-dialog",
        ] {
            assert!(validate_args(&a(&[bad])).is_err(), "{bad:?}");
        }
        for good in [
            "-novid",
            "+fps_max",
            "-game",
            "tf",
            "-dxlevel",
            "95",
            "-windowed",
            "-w",
            "1280",
        ] {
            assert!(validate_args(&a(&[good])).is_ok(), "{good:?}");
        }
        assert!(validate_args(&vec!["-x".to_string(); 33]).is_err());
    }

    #[test]
    fn launch_and_run_start_only_the_game_or_steam_applaunch() {
        let n = validate(&s(&[TF2, "hl2.exe"])).unwrap();
        let a = |v: &[&str]| s(v);
        let steam = "C:\\Program Files (x86)\\Steam\\steam.exe";
        let id = Some("440");
        assert!(launch_allowed(TF2, &a(&["-novid"]), &n, id, None, false).is_ok());
        assert!(launch_allowed(TF2, &a(&["-novid"]), &n, None, None, false).is_ok());
        assert!(launch_allowed("C:\\x\\hl2.exe", &[], &n, id, None, false).is_ok());
        assert!(
            launch_allowed(
                steam,
                &a(&["-silent", "-applaunch", "440", "-insecure"]),
                &n,
                id,
                None,
                false
            )
            .is_ok()
        );
        assert!(launch_allowed(steam, &a(&["-APPLAUNCH", "440"]), &n, id, None, false).is_ok());
        let harness = a(&[
            "-silent",
            "-cef-disable-gpu",
            "-cef-disable-gpu-compositing",
            "-websocket",
            "-applaunch",
            "440",
            "-insecure",
        ]);
        assert!(launch_allowed(steam, &harness, &n, id, None, false).is_ok());
        let harness_run = a(&[
            "-silent",
            "-cef-disable-gpu",
            "-cef-disable-gpu-compositing",
            "-websocket",
            "-noverifyfiles",
            "-norepairfiles",
            "-applaunch",
            "440",
            "-insecure",
        ]);
        assert!(launch_allowed(steam, &harness_run, &n, id, None, false).is_ok());
        let after = a(&["-silent", "-applaunch", "440", "-noverifyfiles"]);
        assert!(launch_allowed(steam, &after, &n, id, None, false).is_ok());
        let pinned = a(&["-insecure"]);
        let late = a(&["-silent", "-applaunch", "440", "-norepairfiles"]);
        assert!(launch_allowed(steam, &late, &n, id, Some(pinned.as_slice()), false).is_err());
        let ok_pinned = a(&["-noverifyfiles", "-applaunch", "440", "-insecure"]);
        assert!(launch_allowed(steam, &ok_pinned, &n, id, Some(pinned.as_slice()), false).is_ok());
        let e =
            launch_allowed(steam, &a(&["-applaunch", "440"]), &n, None, None, false).unwrap_err();
        assert!(e.contains("no steam_appid"), "{e}");
        for (exe, args) in [
            (steam, a(&[])),
            ("C:\\x\\steam.exe", a(&["-applaunch", "440"])),
            (steam, a(&["-browser", "-applaunch", "440"])),
            (
                steam,
                a(&["-applaunch", "440", "-insecure", "steam:^/^/store"]),
            ),
            (TF2, a(&["http://example.com"])),
            (steam, a(&["-applaunch"])),
            (steam, a(&["-applaunch", "440x"])),
            (steam, a(&["-applaunch", "730"])),
            (steam, a(&["-applaunch", "0440"])),
            (steam, a(&["-applaunch", "440", "-applaunch", "730"])),
            (steam, a(&["-applaunch", "440", "-APPLAUNCH", "440"])),
            (steam, a(&["-applaunch", "440", "steam://store/440"])),
            (steam, a(&["STEAM://open/bigpicture", "-applaunch", "440"])),
            ("C:\\windows\\explorer.exe", a(&["steam://store/440"])),
            ("C:\\windows\\system32\\cmd.exe", a(&["/c", "start", "x"])),
            ("C:\\evil\\tf_win64.exe", a(&[])),
            (TF2, a(&["+open", "steam://x"])),
        ] {
            let e = launch_allowed(exe, &args, &n, id, None, false).unwrap_err();
            assert!(
                e.starts_with(REFUSED) && e.contains("nothing was started"),
                "{exe} {args:?}: {e}"
            );
        }
    }

    #[test]
    fn steam_entries_are_game_exe_paths_and_appids_digits() {
        let g = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Team Fortress 2\\tf_win64.exe";
        assert_eq!(validate_steam(&s(&[g])).unwrap(), vec![g.to_lowercase()]);
        assert!(
            validate_steam(&s(&[
                "c:/program files (x86)/steam/steamapps/common/TF2/bin/x.EXE"
            ]))
            .is_ok()
        );
        for bad in [
            "tf_win64.exe",
            "taskmgr.exe",
            "C:\\windows\\system32\\taskmgr.exe",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\tf_win64.exe",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\TF2\\..\\..\\..\\steam.exe",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\TF2\\run.bat",
            "C:\\Program Files (x86)\\Steam\\steamapps\\commonx\\TF2\\a.exe",
            "D:\\Program Files (x86)\\Steam\\steamapps\\common\\TF2\\a.exe",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\TF2\\wineconsole.exe",
        ] {
            assert!(validate_steam(&s(&[bad])).is_err(), "{bad}");
        }
        assert_eq!(validate_appid("440"), Ok("440".into()));
        for bad in ["", "44a", "12345678901", "-1", " 440"] {
            assert!(validate_appid(bad).is_err(), "{bad:?}");
        }
        for runner in [
            "taskmgr.exe",
            "wineconsole.exe",
            "progman.exe",
            "winefile.exe",
            "regedit.exe",
            "msiexec.exe",
            "regsvr32.exe",
            "cscript.exe",
            "wscript.exe",
        ] {
            assert!(DENY.contains(&runner), "{runner}");
        }
    }

    #[test]
    fn install_never_brings_a_program_and_end_session_stays_in_the_game_folder() {
        let n = validate(&s(&[TF2, "hl2.exe"])).unwrap();
        for ok in [
            "autoexec.cfg",
            "C:\\x\\video.txt",
            "save.dat",
            "hl2",
            "notes",
        ] {
            assert!(install_allowed(ok, &n).is_ok(), "{ok}");
        }
        for bad in [
            "x.EXE",
            "C:\\x\\a.dll",
            "run.bat",
            "s.lnk",
            "steam.exe",
            "go.url",
            "x.exe.",
            "",
            "C:\\y\\tf_win64.exe",
            "explorer.exe",
        ] {
            let e = install_allowed(bad, &n).unwrap_err();
            assert!(
                e.starts_with(REFUSED) && e.contains("nothing was copied"),
                "{bad}: {e}"
            );
        }
        let game = "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Team Fortress 2";
        assert!(folder_allowed(game, &n) && folder_allowed(&format!("{game}\\"), &n));
        assert!(!folder_allowed("C:\\Program Files (x86)\\Steam", &n));
        assert!(!folder_allowed("C:\\", &n) && !folder_allowed("", &n));
        assert!(!folder_allowed(
            "C:\\x",
            &validate(&s(&["hl2.exe"])).unwrap()
        ));
        assert!(same_program("TF_WIN64.EXE", TF2));
        assert!(!same_program("d3d11.dll", TF2) && !same_program("", ""));
    }

    #[test]
    fn the_target_is_found_through_fg_and_sync() {
        assert_eq!(
            target(&["click", "65538", "center", "center", "left"]),
            Ok(65538)
        );
        assert_eq!(target(&["fg", "key", "12", "w", "500"]), Ok(12));
        assert_eq!(target(&["fg", "sync", "5000", "type", "9", "hi"]), Ok(9));
        assert_eq!(target(&["sync", "5000", "menu", "9", "40001"]), Ok(9));
        assert_eq!(target(&["close", "3"]), Ok(3));
        assert_eq!(target(&["check", "7"]), Ok(7));
        assert!(target(&["check"]).is_err());
        assert!(target(&["check", "0"]).is_err());
        assert!(target(&["fg", "check", "7"]).is_err());
        assert!(target(&["sync", "5000", "check", "7"]).is_err());
        assert_eq!(target(&["fg", "key", "12", "tab"]), Ok(12));
        assert_eq!(target(&["fg", "key", "12", "shift+a"]), Ok(12));
    }

    #[test]
    fn the_overlay_chord_is_refused() {
        for k in ["shift+tab", "Tab+Shift", "SHIFT + TAB"] {
            for r in [
                &["fg", "key", "12", k][..],
                &["fg", "sync", "5000", "key", "12", k, "50"],
                &["key", "12", k],
            ] {
                let e = target(r).unwrap_err();
                assert!(
                    e.starts_with(REFUSED) && e.contains("overlay"),
                    "{r:?}: {e}"
                );
            }
        }
        assert!(!overlay_chord("ctrl+shift+tab") && !overlay_chord("tab"));
    }

    #[test]
    fn a_32_bit_scan_is_proven_by_a_syswow64_module() {
        assert!(is_wow64_module("C:\\windows\\syswow64\\kernel32.dll"));
        assert!(is_wow64_module("c:/Windows/SysWOW64/ntdll.dll"));
        for m in [
            "C:\\windows\\system32\\kernel32.dll",
            "kernel32.dll",
            "C:\\syswow64.dll",
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\G\\syswow64\\x.dll",
            "",
        ] {
            assert!(!is_wow64_module(m), "{m}");
        }
        let r = wow64_unproven(7, TF2);
        assert!(
            r.starts_with(REFUSED) && r.contains("is 32-bit") && r.contains("GameOverlayRenderer"),
            "{r}"
        );
    }

    #[test]
    fn wow64_32bit_list_proves_coverage_and_catches_overlay() {
        let hl2 =
            "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Half-Life 2 Lost Coast\\hl2.exe";
        let mods = |list: &[(usize, &str)]| -> Vec<(usize, String)> {
            list.iter().map(|&(h, n)| (h, n.to_string())).collect()
        };
        let mods64: [usize; 2] = [0x7ff0_0000, 0x7ff1_0000];

        for dll in [
            "GameOverlayRenderer.dll",
            "gameoverlayrenderer.dll",
            "GAMEOVERLAYRENDERER.DLL",
        ] {
            let list = mods(&[
                (0x0040_0000, "hl2.exe"),
                (0x7bc0_0000, "ntdll.dll"),
                (0x7b00_0000, "kernel32.dll"),
                (0x1000_0000, dll),
            ]);
            assert_eq!(
                wow64_modules(&list, &mods64, 42, hl2),
                Ok(Some(dll.to_string())),
                "{dll}"
            );
        }

        for sys in ["ntdll.dll", "NTDLL.DLL", "kernel32.dll", "Kernel32.DLL"] {
            let list = mods(&[(0x0040_0000, "hl2.exe"), (0x7b00_0000, sys)]);
            assert_eq!(wow64_modules(&list, &mods64, 42, hl2), Ok(None), "{sys}");
        }

        let same_as_64 = mods(&[
            (0x0040_0000, "hl2.exe"),
            (mods64[0], "ntdll.dll"),
            (mods64[1], "kernel32.dll"),
        ]);
        let e = wow64_modules(&same_as_64, &mods64, 42, hl2).unwrap_err();
        assert_eq!(e, wow64_unproven(42, hl2));
        assert!(
            e.starts_with(REFUSED) && e.contains("nothing was sent"),
            "{e}"
        );

        let e = wow64_modules(&[], &mods64, 42, hl2).unwrap_err();
        assert!(
            e.starts_with(REFUSED) && e.contains("nothing was sent"),
            "{e}"
        );

        let no_prog = mods(&[(0x7bc0_0000, "ntdll.dll"), (0x7b00_0000, "kernel32.dll")]);
        let e = wow64_modules(&no_prog, &mods64, 42, hl2).unwrap_err();
        assert!(
            e.starts_with(REFUSED) && e.contains("nothing was sent"),
            "{e}"
        );

        let no_sys = mods(&[(0x0040_0000, "hl2.exe"), (0x1000_0000, "tier0.dll")]);
        let e = wow64_modules(&no_sys, &mods64, 42, hl2).unwrap_err();
        assert_eq!(e, wow64_unproven(42, hl2));

        #[cfg(target_pointer_width = "64")]
        {
            let above_4g = mods(&[(0x0040_0000, "hl2.exe"), (0x7ffa_0000_0000, "ntdll.dll")]);
            let e = wow64_modules(&above_4g, &[], 42, hl2).unwrap_err();
            assert!(
                e.starts_with(REFUSED)
                    && e.ends_with("; nothing was sent")
                    && e.contains(hl2)
                    && e.contains("pid 42")
                    && e.contains("above 4 GiB"),
                "{e}"
            );

            let overlay_above_4g = mods(&[
                (0x0040_0000, "hl2.exe"),
                (0x7ffa_0000_0000, "ntdll.dll"),
                (0x7ffb_0000_0000, "GameOverlayRenderer64.dll"),
            ]);
            assert_eq!(
                wow64_modules(&overlay_above_4g, &[], 42, hl2),
                Ok(Some("GameOverlayRenderer64.dll".to_string()))
            );
        }

        let at_4g_limit = mods(&[(0x0040_0000, "hl2.exe"), (0xffff_ffff, "ntdll.dll")]);
        assert_eq!(wow64_modules(&at_4g_limit, &[], 42, hl2), Ok(None));
    }

    #[test]
    fn the_overlay_dll_is_recognised() {
        for m in [
            "GameOverlayRenderer.dll",
            "C:\\Program Files (x86)\\Steam\\GameOverlayRenderer64.dll",
            "c:/steam/gameoverlayrenderer64.DLL",
        ] {
            assert!(is_overlay(m), "{m}");
        }
        for m in [
            "gameoverlayui.exe",
            "d3d11.dll",
            "GameOverlayRenderer64.dll.bak",
            "",
        ] {
            assert!(!is_overlay(m), "{m}");
        }
        let r = overlay_refusal(5, 9, TF2, "C:\\Steam\\GameOverlayRenderer64.dll");
        assert!(
            r.starts_with(REFUSED)
                && r.contains("GameOverlayRenderer is loaded")
                && r.contains("GameOverlayRenderer64.dll"),
            "{r}"
        );
    }

    #[test]
    fn no_window_and_non_input_requests_are_refused() {
        for r in [
            &["click"][..],
            &["key", "0", "w"],
            &["key", "-1", "w"],
            &["fg", "type", "", "x"],
            &["fg", "sync", "5000", "click"],
        ] {
            assert_eq!(target(r), Err(no_window()), "{r:?}");
        }
        for r in [
            &[][..],
            &["windows"],
            &["only", "a.exe", "click", "1"],
            &["fg", "screenshot", "1"],
            &["endsession"],
        ] {
            assert!(target(r).unwrap_err().starts_with(REFUSED), "{r:?}");
        }
    }

    #[test]
    fn wrap_and_names_round_trip() {
        let n = validate(&s(&["hl2.exe", TF2])).unwrap();
        let w = wrap(&n, vec!["fg".into(), "key".into(), "5".into(), "w".into()]);
        assert_eq!(w[0], "only");
        assert_eq!(names(&w[1].to_string_lossy()), n);
        assert_eq!(&w[2..], &["fg", "key", "5", "w"].map(OsString::from));
        assert_eq!(names("|A.exe||"), s(&["a.exe"]));
    }
}

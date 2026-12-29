//! Starter hand-over and background-leftover rules (`VMMATE_STARTER_EXIT`, on unless `=0`).
//!
//! Definitions:
//! - The app runs while the starter or any application process of its environment runs. A starter
//!   that ended normally (any exit code that is not a crash) hands over to what it started.
//!   Processes are found by environment (`run::app_pids_in`), so a new job, `DETACHED_PROCESS` or
//!   a new process group makes no difference.
//! - Successors are split into those from the starter's own program folder (`same_program_folder`)
//!   and `unclear` ones (not crash tools, spare loaders, or registered services, and started no
//!   earlier than the starter). If a starter exits with only `unclear` survivors and no window
//!   appears, `launch` reports `"starter_ended"` (nothing is stopped) and `status` reports
//!   `"background"` at once.
//! - `"background"`: the starter is gone and what is left shows no window. It is a state in
//!   `status` only, is never recorded in the run, and goes back to running when a window shows.
//!   Open never ends a leftover process: when only background processes are left, the next launch
//!   starts the program normally next to them in the same session (`launch_beside`).

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a handed-off run stays `"running"` without a window after one was shown since the
/// hand-over.
pub const AFTER_WINDOW: Duration = Duration::from_secs(5);
/// How long a handed-off run stays `"running"` without a window when a window was only seen before
/// the hand-over (it may have been the starter's splash screen).
pub const AFTER_STARTER: Duration = Duration::from_secs(30);
/// How long a handed-off run stays `"running"` before its first window ever appears (a big game
/// may load for minutes before showing one).
pub const FIRST_WINDOW: Duration = Duration::from_secs(180);

/// Crash reporters and debuggers that never count as surviving application programs.
const CRASH_TOOLS: &[&str] = &[
    "winedbg.exe",
    "werfault.exe",
    "wermgr.exe",
    "crashpad_handler.exe",
    "crashreporter.exe",
    "crashhandler.exe",
    "crashhandler64.exe",
    "unitycrashhandler32.exe",
    "unitycrashhandler64.exe",
];

/// Whether starter-exit handling is enabled (`VMMATE_STARTER_EXIT`; `0` = old behaviour).
pub fn on() -> bool {
    vmmate_switches::STARTER_EXIT.on()
}

/// Whether a 32-bit Windows exit code represents a crash (NTSTATUS exception/error ranges,
/// MSVC C++ `0xE06D7363`, .NET CLR `0xE0434352`). Plain `-1` (`0xFFFFFFFF`), `1`, and Win32
/// HRESULTs (`0x8007xxxx`) are not crashes.
pub fn is_crash(code: i64) -> bool {
    matches!(
        code,
        0x8000_0000..=0x8000_FFFF | 0xC000_0000..=0xCFFF_FFFF | 0xE06D_7363 | 0xE043_4352
    )
}

/// Whether a starter exit outcome may hand over to surviving application processes.
///
/// With the switch on: `Some(c)` that is not a crash, and either `c == 0` or the full NT code
/// is known (`source == "nt"`); an 8-bit Unix status or signal is unknown, so false.
/// With the switch off: `code == Some(0)` only.
pub fn hands_over(out: &crate::ntexit::Outcome) -> bool {
    hands_over_with(out, on())
}

fn hands_over_with(out: &crate::ntexit::Outcome, enabled: bool) -> bool {
    let Some(c) = out.code else {
        return false;
    };
    if !enabled {
        return c == 0;
    }
    !is_crash(c) && (c == 0 || out.source == "nt")
}

/// File name component of a Windows or Unix program path (`C:\App\foo.exe` -> `foo.exe`).
pub fn program_name(argv0: &str) -> Option<&str> {
    let base = argv0
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim();
    (!base.is_empty()).then_some(base)
}

/// Whether `argv0` (a Windows or Unix path) names a known crash handler or debugger.
pub fn is_crash_tool(argv0: &str) -> bool {
    let Some(base) = program_name(argv0) else {
        return false;
    };
    CRASH_TOOLS.iter().any(|t| base.eq_ignore_ascii_case(t))
}

/// Lower-case folder segments below `C:\` of a full `C:\` executable path (`/` = `\`).
/// Returns `None` for non-`C:\` paths, bare file names, paths directly in `C:\`, or invalid parts.
fn dos_folder_parts(path: &str) -> Option<Vec<String>> {
    let t = path.trim().trim_matches('"').trim();
    let norm = t.replace('/', "\\");
    let rest = norm
        .strip_prefix("C:\\")
        .or_else(|| norm.strip_prefix("c:\\"))?;
    let parts: Vec<&str> = rest.split('\\').collect();
    if parts.len() < 2
        || parts
            .iter()
            .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains([':', '\0']))
    {
        return None;
    }
    Some(
        parts[..parts.len() - 1]
            .iter()
            .map(|p| p.to_ascii_lowercase())
            .collect(),
    )
}

/// Whether `argv0` lives in the same program folder tree as `starter_exe`:
/// both must be full `C:\` paths (case-insensitive, `/` = `\`), neither below `C:\windows`;
/// their folders must be equal, one must contain the other, or they must share a folder at least
/// three levels deep; when they differ the common folder must pass [`crate::mcp::app_folder`].
pub fn same_program_folder(starter_exe: &str, argv0: &str) -> bool {
    let (Some(a), Some(b)) = (dos_folder_parts(starter_exe), dos_folder_parts(argv0)) else {
        return false;
    };
    if a[0] == "windows" || b[0] == "windows" {
        return false;
    }
    if a == b {
        return true;
    }
    let n = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    // Folders side by side (Epic's Win32 and Win64) need a deeper common one: a publisher's
    // folder below Program Files holds several programs.
    if n < 3 && n < a.len().min(b.len()) {
        return false;
    }
    let folder = format!("C:\\{}", a[..n].join("\\"));
    crate::mcp::app_folder(&folder).is_ok()
}

/// Normalize a Windows program path (`argv0`) to the lower-case form stored by [`service_images`].
pub fn normalize_program_path(path: &str) -> String {
    let mut s = path.trim().trim_matches('"').trim().replace('/', "\\");
    if let Some(rest) = s.strip_prefix("\\??\\") {
        s = rest.to_string();
    }
    s.to_ascii_lowercase()
}

/// Lower-case program paths of every `ImagePath` value under
/// `System\\<any control set>\\Services\\*` in a Wine `system.reg` text.
pub fn service_images(system_reg: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut in_service = false;
    for line in system_reg.lines() {
        if let Some(rest) = line.strip_prefix('[') {
            in_service = rest
                .split_once(']')
                .is_some_and(|(key, _)| is_service_key(key));
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if !lhs.trim().eq_ignore_ascii_case("\"ImagePath\"") {
            continue;
        }
        let rhs = rhs.trim();
        let val = if rhs
            .as_bytes()
            .get(..7)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"str(2):"))
        {
            &rhs[7..]
        } else {
            rhs
        };
        let Some(raw) = crate::apps::reg_string(val) else {
            continue;
        };
        if let Some(img) = parse_service_image(&raw) {
            out.insert(img);
        }
    }
    out
}

fn is_service_key(key: &str) -> bool {
    let mut parts = key.split("\\\\");
    let (Some(first), Some(cs), Some(svc), Some(name)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    parts.next().is_none()
        && first.eq_ignore_ascii_case("system")
        && !cs.is_empty()
        && svc.eq_ignore_ascii_case("services")
        && !name.is_empty()
}

fn parse_service_image(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let exe_part = if let Some(rest) = s.strip_prefix('"') {
        rest.split_once('"').map_or(rest, |(a, _)| a)
    } else if let Some(end) = find_exe_end(s) {
        &s[..end]
    } else {
        s.split_whitespace().next().unwrap_or("")
    };
    let mut norm = exe_part.trim().replace('/', "\\");
    if let Some(rest) = norm.strip_prefix("\\??\\") {
        norm = rest.to_string();
    }
    let expanded = expand_env_prefix(&norm).to_ascii_lowercase();
    (!expanded.is_empty()).then_some(expanded)
}

fn find_exe_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    for i in 0..=bytes.len() - 4 {
        if bytes[i..i + 4].eq_ignore_ascii_case(b".exe") {
            let end = i + 4;
            if end == bytes.len() || bytes[end].is_ascii_whitespace() {
                return Some(end);
            }
        }
    }
    None
}

fn expand_env_prefix(s: &str) -> String {
    const VARS: [(&str, &str); 4] = [
        ("%systemroot%", "c:\\windows"),
        ("%windir%", "c:\\windows"),
        ("%programfiles%", "c:\\program files"),
        ("%programfiles(x86)%", "c:\\program files (x86)"),
    ];
    for (var, val) in VARS {
        if s.as_bytes()
            .get(..var.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(var.as_bytes()))
        {
            return format!("{val}{}", &s[var.len()..]);
        }
    }
    s.to_string()
}

/// Application processes surviving a starter exit, split into those from the starter's own folder
/// (`shown`) and those that cannot be shown to come from it (`unclear`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Successors {
    pub shown: Vec<i32>,
    pub unclear: Vec<i32>,
}

impl Successors {
    pub fn is_empty(&self) -> bool {
        self.shown.is_empty() && self.unclear.is_empty()
    }

    pub fn all(&self) -> Vec<i32> {
        let mut out = Vec::with_capacity(self.shown.len() + self.unclear.len());
        out.extend_from_slice(&self.shown);
        out.extend_from_slice(&self.unclear);
        out
    }
}

/// Tracks how long a handed-off run has had no visible window.
#[derive(Default, Debug, Clone)]
pub struct Windowless {
    since: Option<Instant>,
    handed_over_at: Option<Instant>,
    shown: bool,
    shown_before: bool,
}

impl Windowless {
    /// Record the starter hand-over at `now`: a window seen before it may have been the starter's
    /// splash, so downgrade `shown` into `shown_before` and restart the windowless clock.
    pub fn handed_over(&mut self, now: Instant) {
        self.shown_before = self.shown;
        self.shown = false;
        self.since = None;
        self.handed_over_at = Some(now);
    }

    /// Time elapsed since [`Self::handed_over`] at `now`, if a hand-over was recorded.
    pub fn since_hand_over(&self, now: Instant) -> Option<Duration> {
        self.handed_over_at
            .map(|t| now.saturating_duration_since(t))
    }

    /// Whether a window has been shown since the hand-over.
    pub fn shown(&self) -> bool {
        self.shown
    }

    /// Whether a window has ever been shown for this run (before or since the hand-over).
    pub fn ever_shown(&self) -> bool {
        self.shown || self.shown_before
    }

    /// Whether a subsequent Open may poll briefly for a windowless leftover when `look` has not
    /// established `"background"` yet: true after a window was shown since the hand-over, or when
    /// a window was only seen before it and at least [`AFTER_STARTER`] has passed since the
    /// hand-over.
    pub fn can_wait_background(&self, now: Instant) -> bool {
        self.shown()
            || (self.ever_shown()
                && self
                    .since_hand_over(now)
                    .is_some_and(|d| d >= AFTER_STARTER))
    }

    /// Record one observation at `now`. Returns `true` once the run counts as `"background"`:
    /// a visible window sets `shown` and clears `since`; without one the clock crosses into
    /// background after [`AFTER_WINDOW`] (from the first windowless look) if a window was shown
    /// since the hand-over, [`AFTER_STARTER`] (from the hand-over itself) if only before it,
    /// else [`FIRST_WINDOW`] (from the first windowless look).
    pub fn look(&mut self, now: Instant, window: bool) -> bool {
        if window {
            self.shown = true;
            self.since = None;
            return false;
        }
        let (since, wait) = if self.shown {
            (*self.since.get_or_insert(now), AFTER_WINDOW)
        } else if self.shown_before {
            (
                self.handed_over_at
                    .unwrap_or_else(|| *self.since.get_or_insert(now)),
                AFTER_STARTER,
            )
        } else {
            (*self.since.get_or_insert(now), FIRST_WINDOW)
        };
        now.saturating_duration_since(since) >= wait
    }
}

/// Running application processes as JSON: `[{"program": argv0, "mac_pid": pid}, ...]`.
pub fn programs(pids: &[i32]) -> Value {
    Value::Array(
        pids.iter()
            .map(|&pid| {
                json!({
                    "program": crate::run::process_argv0(pid).unwrap_or_default(),
                    "mac_pid": pid,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ntexit::Outcome;

    fn outcome(code: Option<i64>, signal: Option<i32>, source: &'static str) -> Outcome {
        Outcome {
            code,
            signal,
            source,
        }
    }

    #[test]
    fn switch_defaults_on_and_zero_disables_both_spellings() {
        let eval = |pairs: &[(&str, &str)]| {
            vmmate_switches::STARTER_EXIT.on_in(|k| {
                pairs
                    .iter()
                    .find(|&&(pk, _)| pk == k)
                    .map(|&(_, v)| v.to_string())
            })
        };
        assert!(eval(&[]));
        assert!(eval(&[("VMMATE_STARTER_EXIT", "1")]));
        assert!(!eval(&[("VMMATE_STARTER_EXIT", "0")]));
    }

    #[test]
    fn crash_codes_distinguish_exceptions_from_ordinary_exits_and_hresults() {
        for crash in [
            0x8000_0000,
            0x8000_0001,
            0x8000_0003,
            0x8000_FFFF,
            0xC000_0000,
            0xC000_0005,
            0xC000_00FD,
            0xCFFF_FFFF,
            0xE06D_7363,
            0xE043_4352,
        ] {
            assert!(is_crash(crash), "{crash:#x} should be a crash");
        }
        for ok in [
            -1,
            0,
            1,
            7,
            3010,
            0x7FFF_FFFF,
            0x8001_0000,
            0x8007_0005,
            0x8007_FFFF,
            0xBFFF_FFFF,
            0xD000_0000,
            0xFFFF_FFFF,
        ] {
            assert!(!is_crash(ok), "{ok:#x} should not be a crash");
        }
    }

    #[test]
    fn hands_over_requires_known_non_crash_when_on_and_zero_when_off() {
        // Switch on: 0 always hands over; full NT non-crash codes hand over; 8-bit, signal and
        // crash codes do not.
        assert!(hands_over_with(&outcome(Some(0), None, "nt"), true));
        assert!(hands_over_with(
            &outcome(Some(0), None, "unix_low_byte"),
            true
        ));
        assert!(hands_over_with(&outcome(Some(7), None, "nt"), true));
        assert!(hands_over_with(&outcome(Some(3010), None, "nt"), true));
        assert!(hands_over_with(
            &outcome(Some(0xFFFF_FFFF), None, "nt"),
            true
        ));
        assert!(hands_over_with(
            &outcome(Some(0x8007_0005), None, "nt"),
            true
        ));
        assert!(!hands_over_with(
            &outcome(Some(7), None, "unix_low_byte"),
            true
        ));
        assert!(!hands_over_with(
            &outcome(Some(0xC000_0005), None, "nt"),
            true
        ));
        assert!(!hands_over_with(
            &outcome(Some(0x8000_0003), None, "nt"),
            true
        ));
        assert!(!hands_over_with(
            &outcome(Some(0xE06D_7363), None, "nt"),
            true
        ));
        assert!(!hands_over_with(
            &outcome(Some(0xE043_4352), None, "nt"),
            true
        ));
        assert!(!hands_over_with(&outcome(None, Some(9), "signal"), true));

        // Switch off: only exit code 0 hands over.
        assert!(hands_over_with(&outcome(Some(0), None, "nt"), false));
        assert!(hands_over_with(
            &outcome(Some(0), None, "unix_low_byte"),
            false
        ));
        assert!(!hands_over_with(&outcome(Some(7), None, "nt"), false));
        assert!(!hands_over_with(&outcome(None, Some(9), "signal"), false));
    }

    #[test]
    fn crash_tools_match_case_insensitively_with_either_separator() {
        for tool in [
            "winedbg.exe",
            "C:\\windows\\system32\\WineDbg.EXE",
            "/opt/wine/werfault.exe",
            "C:\\Windows\\SysWOW64\\WerMgr.exe",
            "C:\\Program Files\\App\\crashpad_handler.exe",
            "C:\\App\\CrashReporter.exe",
            "C:\\App\\CrashHandler.exe",
            "C:\\App\\crashhandler64.exe",
            "C:\\Game\\UnityCrashHandler32.exe",
            "\"C:\\Game\\UnityCrashHandler64.EXE\"",
        ] {
            assert!(is_crash_tool(tool), "{tool:?} should match");
        }
        for app in [
            "",
            "C:\\App\\game.exe",
            "/bin/app.exe",
            "C:\\App\\my_winedbg.exe",
            "C:\\App\\werfault.exe.bak",
            "C:\\App\\crashhandler64.dll",
        ] {
            assert!(!is_crash_tool(app), "{app:?} should not match");
        }
    }

    #[test]
    fn windowless_uses_first_window_then_after_window_and_resets_when_shown() {
        let mut w = Windowless::default();
        let t0 = Instant::now();
        assert!(!w.ever_shown());
        // Before any window: 180 s grace period.
        assert!(!w.look(t0, false));
        assert!(!w.look(t0 + Duration::from_secs(179), false));
        assert!(w.look(t0 + FIRST_WINDOW, false));

        // A window shows: goes back to running and switches to the 5 s window.
        let t1 = t0 + Duration::from_secs(185);
        assert!(!w.look(t1, true));
        assert!(w.ever_shown());
        let t2 = t1 + Duration::from_secs(1);
        assert!(!w.look(t2, false));
        assert!(!w.look(t2 + Duration::from_secs(4), false));
        assert!(w.look(t2 + AFTER_WINDOW, false));

        // A window shows again: back to running, and needs a fresh 5 s without one.
        let t3 = t2 + Duration::from_secs(10);
        assert!(!w.look(t3, true));
        assert!(!w.look(t3 + Duration::from_secs(1), false));
        assert!(!w.look(t3 + Duration::from_secs(5), false));
        assert!(w.look(t3 + Duration::from_secs(6), false));
    }

    #[test]
    fn windowless_handed_over_uses_after_starter_only_when_window_preceded_handoff() {
        let t0 = Instant::now();

        // No window before hand-over: still uses FIRST_WINDOW (180 s) and restarts `since`.
        let mut no_splash = Windowless::default();
        assert!(!no_splash.look(t0, false));
        assert!(!no_splash.look(t0 + Duration::from_secs(100), false));
        no_splash.handed_over(t0 + Duration::from_secs(100));
        assert!(!no_splash.ever_shown());
        let t1 = t0 + Duration::from_secs(120);
        assert!(!no_splash.look(t1, false));
        assert!(!no_splash.look(t1 + Duration::from_secs(179), false));
        assert!(no_splash.look(t1 + FIRST_WINDOW, false));

        // A window before hand-over (e.g. starter splash): clock starts at the hand-over.
        let mut splash = Windowless::default();
        assert!(!splash.look(t0, true));
        assert!(splash.ever_shown());
        let handoff = t0 + Duration::from_secs(2);
        splash.handed_over(handoff);
        assert!(splash.ever_shown());
        assert!(!splash.look(handoff + Duration::from_secs(1), false));
        assert!(!splash.look(handoff + AFTER_WINDOW, false));
        assert!(!splash.look(handoff + Duration::from_secs(29), false));
        assert!(splash.look(handoff + AFTER_STARTER, false));

        // Once the real app shows a window after hand-over, grace drops to AFTER_WINDOW (5 s).
        let t3 = handoff + Duration::from_secs(35);
        assert!(!splash.look(t3, true));
        let t4 = t3 + Duration::from_secs(1);
        assert!(!splash.look(t4, false));
        assert!(!splash.look(t4 + Duration::from_secs(4), false));
        assert!(splash.look(t4 + AFTER_WINDOW, false));
    }

    #[test]
    fn windowless_long_running_starter_uses_handoff_time_not_launch_time() {
        let t0 = Instant::now();
        let mut w = Windowless::default();
        assert!(!w.look(t0, true));
        // Starter ran 10 minutes before handing over.
        let handoff = t0 + Duration::from_secs(600);
        w.handed_over(handoff);

        // 5 s after hand-over: neither background nor `wait`.
        let at_5s = handoff + Duration::from_secs(5);
        assert_eq!(w.since_hand_over(at_5s), Some(Duration::from_secs(5)));
        assert!(!w.look(at_5s, false));
        assert!(!w.can_wait_background(at_5s));

        // 31 s after hand-over: both background and `wait` hold, even on a first look.
        let at_31s = handoff + Duration::from_secs(31);
        assert_eq!(w.since_hand_over(at_31s), Some(Duration::from_secs(31)));
        assert!(w.can_wait_background(at_31s));
        assert!(w.look(at_31s, false));

        let mut fresh = Windowless::default();
        assert!(!fresh.look(t0, true));
        fresh.handed_over(handoff);
        assert!(
            fresh.look(at_31s, false),
            "clock starts at hand-over, not first look"
        );
    }

    #[test]
    fn same_program_folder_matches_equal_or_app_folder_contained_paths() {
        // Equal folders (case-insensitive, / = \), including 1-level folders outside C:\windows.
        assert!(same_program_folder(
            "C:\\starter\\p.exe",
            "c:/STARTER/child.exe"
        ));
        assert!(same_program_folder(
            "C:\\Program Files\\MyApp\\launcher.exe",
            "C:\\Program Files\\MyApp\\app.exe"
        ));
        // Nested inside an app_folder (either direction).
        assert!(same_program_folder(
            "C:\\Program Files\\MyApp\\launcher.exe",
            "C:\\Program Files\\MyApp\\bin\\app.exe"
        ));
        assert!(same_program_folder(
            "C:\\Program Files\\MyApp\\bin\\launcher.exe",
            "C:\\Program Files\\MyApp\\app.exe"
        ));
        // Differing folders where the containing folder fails app_folder (shared roots / too shallow).
        assert!(!same_program_folder(
            "C:\\Program Files\\launcher.exe",
            "C:\\Program Files\\Other\\app.exe"
        ));
        assert!(!same_program_folder(
            "C:\\Program Files\\Common Files\\a.exe",
            "C:\\Program Files\\Common Files\\Sub\\b.exe"
        ));
        assert!(!same_program_folder(
            "C:\\starter\\a.exe",
            "C:\\starter\\sub\\b.exe"
        ));
        // Side by side: only below a common folder of the program's own, not the publisher's.
        assert!(same_program_folder(
            "C:\\Program Files (x86)\\Epic Games\\Launcher\\Portal\\Binaries\\Win32\\a.exe",
            "C:\\Program Files (x86)\\Epic Games\\Launcher\\Portal\\Binaries\\Win64\\a.exe"
        ));
        assert!(!same_program_folder(
            "C:\\Program Files\\Publisher\\One\\a.exe",
            "C:\\Program Files\\Publisher\\Two\\b.exe"
        ));
        assert!(!same_program_folder(
            "C:\\starter\\p.exe",
            "C:\\elsewhere\\p.exe"
        ));
        // Anything below C:\windows is never the same folder.
        assert!(!same_program_folder(
            "C:\\Windows\\System32\\cmd.exe",
            "C:\\Windows\\System32\\conhost.exe"
        ));
        assert!(!same_program_folder(
            "C:\\windows\\explorer.exe",
            "C:\\windows\\explorer.exe"
        ));
        // Bare names, non-C:\ paths, and drive root are false.
        assert!(!same_program_folder("app.exe", "app.exe"));
        assert!(!same_program_folder("C:\\starter\\p.exe", "p.exe"));
        assert!(!same_program_folder("C:\\a.exe", "C:\\b.exe"));
        assert!(!same_program_folder("D:\\App\\a.exe", "D:\\App\\b.exe"));
        assert!(!same_program_folder("/usr/bin/wine", "/usr/bin/wine"));
    }

    #[test]
    fn service_images_parses_all_control_sets_formats_and_env_vars() {
        let reg = "\
WINE REGISTRY Version 2\n\
#arch=win64\n\
\n\
[System\\\\ControlSet001\\\\Services\\\\Eventlog] 1791879825\n\
#time=1\n\
\"ImagePath\"=str(2):\"%SystemRoot%\\\\system32\\\\svchost.exe -k LocalServiceNetworkRestricted\"\n\
\"Start\"=dword:00000002\n\
\n\
[System\\\\ControlSet001\\\\Services\\\\Eventlog\\\\Parameters] 1791879825\n\
\"ImagePath\"=\"C:\\\\ignored\\\\subkey.exe\"\n\
\n\
[System\\\\ControlSet002\\\\Services\\\\Spooler] 1791879825\n\
\"ImagePath\"=str(2):\"%windir%\\\\system32\\\\spoolsv.exe\"\n\
\n\
[System\\\\CurrentControlSet\\\\Services\\\\VendorSvc] 1791879825\n\
\"ImagePath\"=\"\\\"%ProgramFiles%\\\\Vendor\\\\My App\\\\svc.exe\\\" --daemon -p 80\"\n\
\n\
[System\\\\ControlSet001\\\\Services\\\\UnquotedSpaces] 1791879825\n\
\"ImagePath\"=\"%ProgramFiles(x86)%\\\\Vendor\\\\App Helper.exe /run --bg\"\n\
\n\
[System\\\\ControlSet001\\\\Services\\\\NtPath] 1791879825\n\
\"ImagePath\"=\"\\\\??\\\\C:\\\\ProgramData\\\\Agent\\\\agent.exe -s\"\n\
\n\
[Software\\\\Vendor\\\\NotAService] 1791879825\n\
\"ImagePath\"=\"C:\\\\ignored\\\\software.exe\"\n";

        let imgs = service_images(reg);
        assert!(
            imgs.contains("c:\\windows\\system32\\svchost.exe"),
            "{imgs:?}"
        );
        assert!(
            imgs.contains("c:\\windows\\system32\\spoolsv.exe"),
            "{imgs:?}"
        );
        assert!(
            imgs.contains("c:\\program files\\vendor\\my app\\svc.exe"),
            "{imgs:?}"
        );
        assert!(
            imgs.contains("c:\\program files (x86)\\vendor\\app helper.exe"),
            "{imgs:?}"
        );
        assert!(
            imgs.contains("c:\\programdata\\agent\\agent.exe"),
            "{imgs:?}"
        );
        assert!(!imgs.contains("c:\\ignored\\subkey.exe"), "{imgs:?}");
        assert!(!imgs.contains("c:\\ignored\\software.exe"), "{imgs:?}");
    }

    #[test]
    fn programs_formats_pid_and_argv0() {
        assert_eq!(programs(&[]), json!([]));
        let me = std::process::id() as i32;
        let v = programs(&[me]);
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["mac_pid"], me);
        assert!(
            arr[0]["program"].as_str().is_some_and(|s| !s.is_empty()),
            "{v}"
        );
    }
}

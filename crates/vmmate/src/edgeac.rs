//! Microsoft Edge's renderer AppContainer on an engine without AppContainer tokens
//! (docs/designs/ch3-browsers-default.md, part 2), behind `VMMATE_EDGE_NO_APPCONTAINER=1` (default off).
//!
//! Edge launches its renderers in an AppContainer by default (enterprise policy
//! `RendererAppContainerEnabled`; Chrome leaves the feature off). Chromium builds that token with
//! `kernelbase!CreateAppContainerToken` (base/win/access_token.cc `AccessToken::CreateAppContainer`),
//! which no Wine exports (WineHQ 11.21, CrossOver 26.3, this engine), so every renderer launch fails
//! before CreateProcess. The browser window then shows no tab content and no page title ("Untitled -
//! Profile 1 - Microsoft Edge"), on ref1 and on stock WineHQ 11.21 x86_64 alike. With the feature off
//! (`--disable-features=RendererAppContainer`, the switch this module adds) Edge starts its renderers
//! with the rest of Chromium's sandbox policy, as Chrome does, and loads the page (WineHQ 11.21, Linux).
//! The engine-side fix (AppContainer tokens) is the plan in the design document; this is the scoped
//! answer until then.
//!
//! Two parts, both under the switch:
//! - the argument, for every launch of Edge's own program through the controller (runtime.rs
//!   `browser_args`: the file must be a Chromium sandbox broker, `importcheck::chromium_broker`);
//! - Edge's enterprise policy `RendererAppContainerEnabled` = 0 in the environment's HKLM
//!   (system.reg), for an Edge the guest starts itself (a link opened from another program, the
//!   updater, startup boost), which every later launch then hands its URL to. It is written while
//!   the environment is stopped: by its pre-boot (env_create, env_reset), so the launch that
//!   follows can adopt the session, by a run that starts it, and otherwise by a launch that finds it
//!   out of line (`policy_stale`), which then starts cold once. A
//!   marker file makes sure only our value is ever taken back when the switch goes off; a value
//!   somebody else set stays either way.

use std::ffi::OsStr;
use std::path::Path;

use crate::error::Result;

/// The controller's switch: on unless it is exactly `0` (on by default since the all-on build,
/// docs/release/all-on-switches.md).
pub const SWITCH: &str = "VMMATE_EDGE_NO_APPCONTAINER";

/// The Chromium feature Edge's renderer AppContainer hangs on.
pub const FEATURE: &str = "RendererAppContainer";

/// The engine-log line (a `workaround` gap, `gap::analyze`) of a launch that got the switch.
pub const NOTE: &str = "vmmate: workaround renderer-appcontainer disabled: Microsoft Edge (--disable-features=RendererAppContainer added: the engine has no kernelbase CreateAppContainerToken, so Edge's renderers never start; docs/designs/ch3-browsers-default.md)";

/// Whether the switch's value turns the rule on.
pub fn switch_on(v: Option<&OsStr>) -> bool {
    v.is_none_or(|v| v != "0")
}

/// `exe` without surrounding blanks and double quotes (a launcher's quoted path).
pub fn unquoted(exe: &str) -> &str {
    exe.trim().trim_matches('"').trim()
}

/// Whether `exe` (a Windows or host path, quoted or not) names Edge's browser program, by file
/// name in any case. The caller also checks the file is a Chromium broker (runtime.rs
/// `browser_args`).
pub fn is_edge(exe: &str) -> bool {
    unquoted(exe)
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|n| n.eq_ignore_ascii_case("msedge.exe"))
}

/// Edge's machine policy key as system.reg spells it (HKLM, the 64-bit view: Edge is a 64-bit
/// program on x64 and ARM64 alike).
const POLICY_KEY: &str = "Software\\\\Policies\\\\Microsoft\\\\Edge";
const POLICY: &str = "RendererAppContainerEnabled";
const POLICY_LINE: &str = "\"RendererAppContainerEnabled\"=dword:00000000";
/// A file in the environment's directory saying its system.reg may carry our policy value: a
/// launch with the switch off reads system.reg only when it is there.
pub const MARKER_FILE: &str = ".vmmate-edge-policy";

/// `system` (system.reg text) with our policy value on (added only when the key has no value of
/// that name) or off (removed only when it is exactly ours).
pub fn set_policy(system: &str, on: bool) -> String {
    let now = crate::media::unix_now();
    let line = crate::media::value_line(system, POLICY_KEY, POLICY);
    match (on, line) {
        (true, None) => crate::media::set_value(system, POLICY_KEY, POLICY, Some(POLICY_LINE), now),
        (false, Some(l)) if l.trim().eq_ignore_ascii_case(POLICY_LINE) => {
            crate::media::set_value(system, POLICY_KEY, POLICY, None, now)
        }
        _ => system.to_string(),
    }
}

/// Whether [`apply_policy`] left its marker file in `dir` (one `lstat`; a regular file only).
pub fn marked(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(MARKER_FILE)).is_ok_and(|m| m.file_type().is_file())
}

/// Whether our marker file says our value created the policy key.
fn marker_says_key(dir: &Path) -> bool {
    marked(dir)
        && crate::guestfs::read_capped(dir, &dir.join(MARKER_FILE), 16)
            .is_ok_and(|b| b.starts_with(b"key"))
}

/// `system` without the policy key when it holds nothing (no value, no subkey).
fn drop_empty_key(system: &str) -> String {
    let empty = crate::media::section(system, POLICY_KEY).is_some_and(|s| {
        s.iter()
            .all(|l| l.trim().is_empty() || l.starts_with("#time="))
    });
    let sub = format!("[{}\\\\", POLICY_KEY.to_ascii_lowercase());
    let has_sub = system.lines().any(|l| {
        l.as_bytes()
            .get(..sub.len())
            .is_some_and(|h| h.eq_ignore_ascii_case(sub.as_bytes()))
    });
    if empty && !has_sub {
        crate::media::set_key(system, POLICY_KEY, None, crate::media::unix_now())
    } else {
        system.to_string()
    }
}

/// Whether a launch has to start cold to bring the policy in line with the switch: on and the
/// key has no such value yet (one read of system.reg), or off with our marker file there.
pub fn policy_stale(on: bool, dir: &Path) -> bool {
    if !on {
        return marked(dir);
    }
    matches!(
        crate::services::read_reg(&dir.join("system.reg")),
        Ok(Some(t)) if crate::media::value_line(&t, POLICY_KEY, POLICY).is_none()
    )
}

/// Bring the stopped environment `dir`'s policy in line with the switch; whether system.reg
/// changed. The caller makes sure no wineserver runs for `dir` (it would overwrite the hive).
pub fn apply_policy(on: bool, dir: &Path) -> Result<bool> {
    if !on && !marked(dir) {
        return Ok(false);
    }
    let p = dir.join("system.reg");
    let Some(text) = crate::services::read_reg(&p)? else {
        return Ok(false);
    };
    let new = if on {
        // only a key with no such value yet gets ours (a value somebody set stays, and no
        // marker is written for it)
        if crate::media::value_line(&text, POLICY_KEY, POLICY).is_some() {
            return Ok(false);
        }
        // The marker file before the value: a value without it would never be taken back. It
        // says `key` when our value creates the key, so the key goes with it. Descriptor-relative,
        // never through a link the guest planted.
        let created = crate::media::section(&text, POLICY_KEY).is_none() || marker_says_key(dir);
        let mark: &[u8] = if created { b"key\n" } else { b"1\n" };
        crate::guestfs::write_atomic(dir, &dir.join(MARKER_FILE), mark, 0o644)?;
        set_policy(&text, true)
    } else {
        let t = set_policy(&text, false);
        if t != text && marker_says_key(dir) {
            drop_empty_key(&t)
        } else {
            t
        }
    };
    let changed = new != text;
    if changed {
        crate::services::write_reg(&p, &new)?;
    }
    if !on {
        // the entry itself (a planted link is removed, never followed)
        let _ = std::fs::remove_file(dir.join(MARKER_FILE));
    }
    Ok(changed)
}

/// [`apply_policy`] when [`policy_stale`]: the stopped environment `dir`'s policy brought in
/// line with the switch; whether it is in line now. A failed write is logged with its reason.
pub fn ensure_policy(on: bool, dir: &Path) -> bool {
    if !policy_stale(on, dir) {
        return true;
    }
    if let Err(e) = apply_policy(on, dir) {
        eprintln!("vmmate: Edge policy in {}: {e}", dir.display());
        return false;
    }
    !policy_stale(on, dir)
}

/// `args` of an Edge browser launch with [`FEATURE`] disabled, or None when nothing changes: not
/// Edge, a child Edge starts itself (`--type`), an unsandboxed launch (`--no-sandbox`), or a
/// caller that already names the feature in `--enable-features` or `--disable-features`. Chromium
/// keeps the last of a repeated switch, so a caller's last `--disable-features` list gets the feature
/// appended in place; otherwise the switch goes after the caller's arguments, before a `--`.
pub fn args(exe: &str, args: &[String]) -> Option<Vec<String>> {
    if !is_edge(exe) {
        return None;
    }
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut last_disable = None;
    for (i, a) in args[..end].iter().enumerate() {
        let Some((name, value)) = crate::runtime::chromium_switch(a) else {
            continue;
        };
        let is = |n: &str| name.eq_ignore_ascii_case(n);
        if is("type") || is("no-sandbox") {
            return None;
        }
        if (is("enable-features") || is("disable-features"))
            && value.is_some_and(|v| {
                v.split(',').any(|f| {
                    f.trim().trim_start_matches('*').split(['<', ':']).next() == Some(FEATURE)
                })
            })
        {
            return None;
        }
        if is("disable-features") {
            last_disable = Some(i);
        }
    }
    let mut out = args.to_vec();
    match last_disable {
        Some(i) => {
            let a = &mut out[i];
            if a.ends_with('=') || !a.contains('=') {
                if !a.ends_with('=') {
                    a.push('=');
                }
                a.push_str(FEATURE);
            } else {
                a.push(',');
                a.push_str(FEATURE);
            }
        }
        None => out.insert(end, format!("--disable-features={FEATURE}")),
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    const EDGE: &str = r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe";

    #[test]
    fn the_switch_is_on_unless_exactly_0() {
        assert!(!switch_on(Some(OsStr::new("0"))), "the kill switch");
        for s in ["", "1", "true", " 1", "11", " 0"] {
            assert!(switch_on(Some(OsStr::new(s))), "{s:?}");
        }
        assert!(switch_on(None), "on since the all-on build");
    }

    #[test]
    fn only_edges_browser_program_by_file_name() {
        assert!(is_edge(EDGE));
        assert!(is_edge("c:/x/MSEDGE.EXE"));
        assert!(is_edge("msedge.exe"));
        // a launcher's quoted path
        assert!(is_edge(&format!("\"{EDGE}\"")));
        assert!(is_edge(" \"C:\\x\\msedge.exe\" "));
        assert_eq!(unquoted("\"C:\\a b\\x.exe\""), "C:\\a b\\x.exe");
        for e in [
            r"C:\x\chrome.exe",
            r"C:\x\msedgewebview2.exe",
            r"C:\x\msedge_proxy.exe",
            r"C:\msedge.exe\app.exe",
            "",
        ] {
            assert!(!is_edge(e), "{e}");
        }
        assert_eq!(args(r"C:\x\chrome.exe", &v(&["a"])), None);
    }

    #[test]
    fn the_feature_goes_after_the_callers_arguments_before_a_double_dash() {
        let page = "file:///C:/compat/sample.html";
        assert_eq!(
            args(EDGE, &v(&["--no-first-run", page])),
            Some(v(&[
                "--no-first-run",
                page,
                "--disable-features=RendererAppContainer"
            ]))
        );
        assert_eq!(
            args(EDGE, &v(&["a", "--", "--b"])),
            Some(v(&[
                "a",
                "--disable-features=RendererAppContainer",
                "--",
                "--b"
            ]))
        );
        assert_eq!(
            args(EDGE, &[]),
            Some(v(&["--disable-features=RendererAppContainer"]))
        );
    }

    #[test]
    fn a_callers_last_disable_list_gets_the_feature_appended() {
        assert_eq!(
            args(
                EDGE,
                &v(&["--disable-features=A", "x", "/disable-features=B,C"])
            ),
            Some(v(&[
                "--disable-features=A",
                "x",
                "/disable-features=B,C,RendererAppContainer"
            ]))
        );
        assert_eq!(
            args(EDGE, &v(&["--disable-features="])),
            Some(v(&["--disable-features=RendererAppContainer"]))
        );
        assert_eq!(
            args(EDGE, &v(&["--disable-features"])),
            Some(v(&["--disable-features=RendererAppContainer"]))
        );
        // a list after a double dash is not a switch
        assert_eq!(
            args(EDGE, &v(&["--", "--disable-features=A"])),
            Some(v(&[
                "--disable-features=RendererAppContainer",
                "--",
                "--disable-features=A"
            ]))
        );
    }

    #[test]
    fn children_unsandboxed_launches_and_a_callers_own_choice_are_left_alone() {
        for a in [
            &["--type=renderer"][..],
            &["--no-sandbox"],
            &["-NO-SANDBOX"],
            &["--enable-features=RendererAppContainer"],
            &["--enable-features=A,RendererAppContainer<Trial"],
            &["--enable-features=RendererAppContainer:p/v"],
            &["--enable-features=*RendererAppContainer"],
            &["--disable-features=RendererAppContainer"],
            &["--disable-features=A, RendererAppContainer"],
        ] {
            assert_eq!(args(EDGE, &v(a)), None, "{a:?}");
        }
        // a similar name is another feature
        assert!(args(EDGE, &v(&["--enable-features=RendererAppContainerX"])).is_some());
    }

    const SYSTEM: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n[Software\\\\Microsoft\\\\Windows] 1791879820\n#time=1dd5aec2721b144\n\"a\"=\"b\"\n";

    #[test]
    fn the_policy_goes_in_and_out_and_a_foreign_value_stays() {
        let on = set_policy(SYSTEM, true);
        assert!(
            on.contains("[Software\\\\Policies\\\\Microsoft\\\\Edge]"),
            "{on}"
        );
        assert!(on.contains(POLICY_LINE), "{on}");
        assert!(on.contains("\"a\"=\"b\""), "other keys stay");
        assert_eq!(set_policy(&on, true), on, "idempotent");
        let off = set_policy(&on, false);
        assert!(!off.contains(POLICY), "{off}");
        assert_eq!(set_policy(SYSTEM, false), SYSTEM, "nothing to take back");
        // somebody's own value (1, or 0 written another way) stays either way
        for v in ["dword:00000001", "dword:0000000"] {
            let line = format!("\"{POLICY}\"={v}");
            let foreign = crate::media::set_value(SYSTEM, POLICY_KEY, POLICY, Some(&line), 1);
            assert_eq!(set_policy(&foreign, true), foreign, "{v}");
            assert_eq!(set_policy(&foreign, false), foreign, "{v}");
        }
    }

    #[test]
    fn a_stopped_environment_gets_the_policy_and_gives_it_back() {
        let dir = std::env::temp_dir().join(format!("vmmate-edgeac-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let reg = dir.join("system.reg");
        std::fs::write(&reg, SYSTEM).unwrap();
        let read = || std::fs::read_to_string(&reg).unwrap();
        // off and never on: nothing read, nothing stale
        assert!(!policy_stale(false, &dir));
        assert!(!apply_policy(false, &dir).unwrap());
        // on: stale until written, then the marker file and the value
        assert!(policy_stale(true, &dir));
        assert!(apply_policy(true, &dir).unwrap());
        assert!(marked(&dir) && read().contains(POLICY_LINE));
        assert!(!policy_stale(true, &dir));
        assert!(!apply_policy(true, &dir).unwrap());
        // off again: stale (the marker), then ours goes, and so do the key it created and the marker
        assert!(policy_stale(false, &dir));
        assert!(apply_policy(false, &dir).unwrap());
        assert!(!marked(&dir) && !read().contains(POLICY));
        assert!(
            !read().to_ascii_lowercase().contains("policies"),
            "{}",
            read()
        );
        assert!(read().contains("\"a\"=\"b\""), "other keys stay");
        assert!(!policy_stale(false, &dir));
        // a key that was there before (with another value) stays when ours goes
        let other = "\"Other\"=dword:00000001";
        let before = crate::media::set_value(SYSTEM, POLICY_KEY, "Other", Some(other), 1);
        std::fs::write(&reg, &before).unwrap();
        assert!(apply_policy(true, &dir).unwrap());
        assert!(apply_policy(false, &dir).unwrap());
        assert!(read().contains(other) && !read().contains(POLICY) && !marked(&dir));
        // an empty key that was there before stays too
        let empty = crate::media::set_key(SYSTEM, POLICY_KEY, Some(&[]), 1);
        std::fs::write(&reg, &empty).unwrap();
        assert!(apply_policy(true, &dir).unwrap());
        assert!(apply_policy(false, &dir).unwrap());
        assert!(crate::media::section(&read(), POLICY_KEY).is_some() && !marked(&dir));
        // a key we created keeps a subkey somebody added (and so the key itself)
        std::fs::write(&reg, SYSTEM).unwrap();
        assert!(apply_policy(true, &dir).unwrap());
        let sub = format!(
            "{}\n[Software\\\\Policies\\\\Microsoft\\\\Edge\\\\Recommended] 1\n\"x\"=\"y\"\n",
            read()
        );
        std::fs::write(&reg, &sub).unwrap();
        assert!(apply_policy(false, &dir).unwrap());
        assert!(
            crate::media::section(&read(), POLICY_KEY).is_some(),
            "{}",
            read()
        );
        assert!(read().contains("\"x\"=\"y\""));
        // a person's own value: on is not stale and writes nothing, off keeps it
        let line = format!("\"{POLICY}\"=dword:00000001");
        let foreign = crate::media::set_value(SYSTEM, POLICY_KEY, POLICY, Some(&line), 1);
        std::fs::write(&reg, &foreign).unwrap();
        assert!(!policy_stale(true, &dir));
        // on, called directly: no marker and no write for somebody's value
        assert!(!apply_policy(true, &dir).unwrap());
        assert!(!marked(&dir) && read() == foreign);
        std::fs::write(dir.join(MARKER_FILE), b"1\n").unwrap();
        assert!(!apply_policy(false, &dir).unwrap());
        assert!(read().contains(&line) && !marked(&dir));
        // a planted link as the marker is not ours
        std::os::unix::fs::symlink(&reg, dir.join(MARKER_FILE)).unwrap();
        assert!(!marked(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_note_is_a_workaround_line() {
        assert!(NOTE.starts_with("vmmate: workaround "));
        assert!(NOTE.contains(" ("));
    }
}

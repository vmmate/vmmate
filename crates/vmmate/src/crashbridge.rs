//! The crash notice's registry bridge (crashnotice.rs, `VMMATE_CRASH_NOTICE=1`): winedbg's
//! boxes off through the environment's user.reg.
//!
//! Needed only for an engine without the fixed glue: engine patch 0195 now sets winedbg's
//! in-memory `ShowCrashDialog` option from `VMMATE_CRASH_DIALOG` alone (1 when it is "1", else
//! 0; the glue writes no registry value itself) before winedbg's attach, so on an engine built with it the
//! "unable to attach" box obeys the launch's setting and nothing here is needed.
//! Once the reference engine carries it, this file goes in one commit:
//! 1. delete this file and its `pub mod crashbridge;` line in lib.rs;
//! 2. in runtime.rs `launch_held`, delete the three uses: `crashbridge::Want` with
//!    `crashbridge::stale` (and `|| crash_reg_stale` in the adoption test), `crashbridge::apply`,
//!    and `boxes_off` in the launch's result;
//! 3. drop `boxes_off` from the operator's check (cn1check.py) and the "winedbg's boxes off"
//!    section from docs/designs/crash-notice.md.
//!
//! An environment that still has the marker file then keeps a `ShowCrashDialog` 0 with our
//! mark in its registry. That does no harm: at every crash the fixed glue overrides the value it
//! read from the registry with `VMMATE_CRASH_DIALOG`, so a person's launch that asks for the
//! dialog gets it. A click on that dialog's Debug button makes winedbg save its options when the
//! session ends (upstream), which writes `ShowCrashDialog` 1 over our 0: on an engine without the
//! fixed glue, the next armed launch then finds the registry stale, starts cold and writes 0 again.
//!
//! What it costs: with the switch off, one `lstat` of the marker file per launch; an armed
//! launch reads user.reg once (and writes it when the value is missing); a launch that finds
//! the registry stale starts cold once. A marker file the guest plants costs one cold launch
//! (that launch finds the registry clean and removes it).

use std::path::Path;

use crate::error::Result;

/// What a launch needs of the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// An armed launch: the boxes off.
    Off,
    /// A launch that wants winedbg as on main (the switch is off, or a person's launch nobody
    /// watches): the person's own value back.
    Restore,
    /// Anything else (an agent's launch with the switch on): whatever the registry has. No
    /// revert, no cold start: an agent's launch wants no box either.
    Leave,
}

impl Want {
    pub fn of(armed: bool, switch_on: bool, crash_dialog: bool) -> Self {
        if armed {
            Want::Off
        } else if !switch_on || crash_dialog {
            Want::Restore
        } else {
            Want::Leave
        }
    }
}

/// Whether a launch has to start cold for the registry's sake: an armed one in an environment
/// that does not have the boxes off yet, or one that wants them back in an environment that
/// may still have them off (the marker file).
pub fn stale(want: Want, dir: &Path) -> bool {
    match want {
        Want::Off => !is_off(dir),
        Want::Restore => marked(dir),
        Want::Leave => false,
    }
}

/// Before a cold start that [`stale`] asked for, the environment stopped. A failure is logged
/// and the launch goes on (an armed launch's result then says `boxes_off: false`).
pub fn apply(want: Want, dir: &Path) {
    let done = match want {
        Want::Off => ensure_off(dir).map(drop),
        Want::Restore => restore(dir).map(drop),
        Want::Leave => Ok(()),
    };
    if let Err(e) = done {
        eprintln!("vmmate: crash notice registry in {}: {e}", dir.display());
    }
}

/// winedbg's own settings key, as user.reg spells it.
const KEY: &str = "Software\\\\Wine\\\\WineDbg";
const VALUE: &str = "ShowCrashDialog";
const OFF_LINE: &str = "\"ShowCrashDialog\"=dword:00000000";
/// Our mark next to the value: only a value we wrote is ever changed back. Its data is what
/// the value was before (`dword:XXXXXXXX`), or `-` when there was none.
const MARK: &str = "VmmateCrashNotice";
/// A file in the environment's directory saying its user.reg may carry our value: a launch with
/// the switch off reads user.reg only when it is there. A hint, never proof (the registry is).
pub const MARKER_FILE: &str = ".vmmate-crash-notice";

/// A value's data as user.reg writes it after `=`, kept only when it is a plain dword (what
/// winedbg reads); anything else is not remembered.
fn dword_data(line: &str) -> Option<&str> {
    let data = line.split_once('=')?.1.trim();
    let hex = data.strip_prefix("dword:")?;
    (hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(data)
}

/// The previous value our mark remembers (None: there was none).
fn remembered(user: &str) -> Option<String> {
    let line = crate::media::value_line(user, KEY, MARK)?;
    let data = line.split_once('=')?.1.trim();
    let inner = data.strip_prefix('"')?.strip_suffix('"')?;
    dword_data(&format!("x={inner}")).map(|d| format!("\"{VALUE}\"={d}"))
}

/// Whether `user` (user.reg text) has winedbg's boxes off by our hand.
pub fn reg_is_off(user: &str) -> bool {
    crate::media::has_value(user, KEY, MARK)
        && crate::media::value_line(user, KEY, VALUE)
            .is_some_and(|l| l.trim().eq_ignore_ascii_case(OFF_LINE))
}

/// `user` with winedbg's boxes off (`ShowCrashDialog` 0) and our mark, which remembers the value
/// that was there (winedbg writes its default, 1, the first time it runs; a person may have set
/// 0 by hand). A mark already there keeps what it remembers.
pub fn reg_off(user: &str, now: u64) -> String {
    if reg_is_off(user) {
        return user.to_string();
    }
    let t = if crate::media::has_value(user, KEY, MARK) {
        user.to_string()
    } else {
        let before = crate::media::value_line(user, KEY, VALUE);
        let data = before.as_deref().and_then(dword_data).unwrap_or("-");
        let mark = format!("\"{MARK}\"=\"{data}\"");
        crate::media::set_value(user, KEY, MARK, Some(&mark), now)
    };
    crate::media::set_value(&t, KEY, VALUE, Some(OFF_LINE), now)
}

/// `user` without what [`reg_off`] wrote: with our mark there, the value goes back to what the
/// mark remembers (or goes, when there was none) and the mark goes; without it nothing changes.
pub fn reg_restore(user: &str, now: u64) -> String {
    if !crate::media::has_value(user, KEY, MARK) {
        return user.to_string();
    }
    let before = remembered(user);
    let t = crate::media::set_value(user, KEY, VALUE, before.as_deref(), now);
    crate::media::set_value(&t, KEY, MARK, None, now)
}

/// Whether [`ensure_off`] left its marker file in environment `dir` (one `lstat`). Only a
/// regular file is ours: a link or a directory somebody planted there is not.
pub fn marked(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(MARKER_FILE)).is_ok_and(|m| m.file_type().is_file())
}

/// Whether the environment `dir`'s user.reg on disk has the boxes off.
pub fn is_off(dir: &Path) -> bool {
    matches!(crate::services::read_reg(&dir.join("user.reg")), Ok(Some(t)) if reg_is_off(&t))
}

/// Turn winedbg's boxes off in the stopped environment `dir`; whether user.reg changed. The
/// caller makes sure no wineserver runs for `dir` (it would overwrite the hive).
pub fn ensure_off(dir: &Path) -> Result<bool> {
    let p = dir.join("user.reg");
    let Some(text) = crate::services::read_reg(&p)? else {
        return Ok(false);
    };
    // The marker file first: a value in user.reg without it would never be changed back.
    // Descriptor-relative, never through a link the guest planted; when it cannot be written
    // the registry is left alone.
    if !marked(dir) {
        crate::guestfs::write_atomic(dir, &dir.join(MARKER_FILE), b"1\n", 0o644)?;
    }
    let new = reg_off(&text, crate::media::unix_now());
    let changed = new != text;
    if changed {
        crate::services::write_reg(&p, &new)?;
    }
    Ok(changed)
}

/// Put a stopped environment's registry back as it was before [`ensure_off`]; whether user.reg
/// changed. Nothing is read when the marker file is not there. The marker file goes only at a
/// launch that finds the registry already clean: a revert that a wineserver still shutting down
/// overwrote is tried again by the next launch.
pub fn restore(dir: &Path) -> Result<bool> {
    let marker = dir.join(MARKER_FILE);
    if !marked(dir) {
        return Ok(false);
    }
    let p = dir.join("user.reg");
    if let Some(text) = crate::services::read_reg(&p)? {
        let new = reg_restore(&text, crate::media::unix_now());
        if new != text {
            crate::services::write_reg(&p, &new)?;
            return Ok(true);
        }
    }
    // clean: the entry itself (a planted link is removed, never followed)
    let _ = std::fs::remove_file(&marker);
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("vmm-crashbridge-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    const USER: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\"mscoree\"=\"\"\n";

    fn with_value(data: &str) -> String {
        format!(
            "{USER}\n[Software\\\\Wine\\\\WineDbg] 5\n#time=1\n\"BreakOnFirstChance\"=dword:00000000\n\"ShowCrashDialog\"={data}\n"
        )
    }

    fn value(user: &str) -> Option<String> {
        crate::media::value_line(user, KEY, VALUE)
    }

    #[test]
    fn what_a_launch_wants_of_the_registry() {
        assert_eq!(Want::of(true, true, true), Want::Off);
        // the switch off: the old dialog, whoever launches
        assert_eq!(Want::of(false, false, true), Want::Restore);
        assert_eq!(Want::of(false, false, false), Want::Restore);
        // the switch on: a person's launch nobody watches gets winedbg back; an agent's launch
        // pays no revert and no cold start
        assert_eq!(Want::of(false, true, true), Want::Restore);
        assert_eq!(Want::of(false, true, false), Want::Leave);
        let d = dir("want");
        assert!(!stale(Want::Leave, &d));
        assert!(stale(Want::Off, &d), "no user.reg: not off");
        assert!(!stale(Want::Restore, &d), "no marker file");
        apply(Want::Leave, &d);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_registry_value_goes_in_once_and_the_persons_own_comes_back() {
        // no value before: it goes again
        assert!(!reg_is_off(USER));
        let off = reg_off(USER, 1);
        assert!(off.contains("[Software\\\\Wine\\\\WineDbg]"), "{off}");
        assert!(off.contains(OFF_LINE), "{off}");
        assert!(off.contains("\"VmmateCrashNotice\"=\"-\""), "{off}");
        assert!(off.contains("\"mscoree\"=\"\""), "other keys stay");
        assert!(reg_is_off(&off));
        assert_eq!(reg_off(&off, 2), off, "idempotent");
        let back = reg_restore(&off, 3);
        assert_eq!(back.matches("ShowCrashDialog").count(), 0, "{back}");
        assert!(!back.contains(MARK));
        // winedbg's own default (1), written at its first run: replaced, and back on revert;
        // its other values stay
        let wine = with_value("dword:00000001");
        assert!(!reg_is_off(&wine));
        let off = reg_off(&wine, 1);
        assert!(reg_is_off(&off), "{off}");
        assert!(
            off.contains("\"VmmateCrashNotice\"=\"dword:00000001\""),
            "{off}"
        );
        assert!(off.contains("\"BreakOnFirstChance\"=dword:00000000"));
        assert_eq!(off.matches("[Software\\\\Wine\\\\WineDbg]").count(), 1);
        let back = reg_restore(&off, 2);
        assert_eq!(
            value(&back).as_deref(),
            Some("\"ShowCrashDialog\"=dword:00000001")
        );
        assert!(!back.contains(MARK));
        // a 0 the person set by hand (CLAUDE.md's repro rule): still 0 after the revert
        let theirs = with_value("dword:00000000");
        assert!(!reg_is_off(&theirs), "no mark");
        assert_eq!(reg_restore(&theirs, 1), theirs, "not ours: untouched");
        let off = reg_off(&theirs, 1);
        assert!(reg_is_off(&off));
        let back = reg_restore(&off, 2);
        assert_eq!(
            value(&back).as_deref(),
            Some("\"ShowCrashDialog\"=dword:00000000")
        );
        assert!(!back.contains(MARK));
        // winedbg rewrote the value under our mark: the mark keeps what it first remembered
        let rewritten = off.replace(OFF_LINE, "\"ShowCrashDialog\"=dword:00000001");
        assert!(!reg_is_off(&rewritten));
        let again = reg_off(&rewritten, 3);
        assert!(
            again.contains("\"VmmateCrashNotice\"=\"dword:00000000\""),
            "{again}"
        );
        // a value that is no plain dword is not remembered: the revert takes ours out
        let odd = with_value("hex:01,02");
        let back = reg_restore(&reg_off(&odd, 1), 2);
        assert_eq!(value(&back), None, "{back}");
        // a mark whose data is garbage (planted) remembers nothing
        let planted = format!(
            "{}\"VmmateCrashNotice\"=\"dword:1\\\"x\"\n",
            with_value("dword:00000000")
        );
        assert_eq!(value(&reg_restore(&planted, 1)), None);
    }

    #[test]
    fn an_environments_user_reg_is_switched_and_put_back() {
        let d = dir("reg");
        assert!(!ensure_off(&d).unwrap(), "no user.reg: nothing to do");
        std::fs::write(d.join("user.reg"), USER).unwrap();
        assert!(!is_off(&d));
        assert!(
            !restore(&d).unwrap(),
            "no marker file: user.reg is not read"
        );
        assert!(ensure_off(&d).unwrap());
        assert!(is_off(&d));
        assert!(d.join(MARKER_FILE).is_file());
        assert!(!ensure_off(&d).unwrap(), "idempotent");
        // the revert keeps the marker file: the next launch that wants winedbg back starts cold
        // once more, finds the registry clean, and only then removes it
        assert!(restore(&d).unwrap());
        assert!(!is_off(&d));
        assert!(marked(&d), "kept until a launch finds the registry clean");
        assert!(stale(Want::Restore, &d));
        assert!(!restore(&d).unwrap());
        assert!(!marked(&d));
        assert!(!stale(Want::Restore, &d));
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert_eq!(t.matches("ShowCrashDialog").count(), 0, "{t}");
        // a revert that a wineserver still shutting down wrote over: tried again
        assert!(ensure_off(&d).unwrap());
        let off = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(restore(&d).unwrap());
        std::fs::write(d.join("user.reg"), &off).unwrap();
        assert!(stale(Want::Restore, &d));
        assert!(restore(&d).unwrap());
        assert!(!restore(&d).unwrap());
        assert!(!marked(&d));
        // a marker file the guest planted costs one cold launch
        std::fs::write(d.join(MARKER_FILE), b"x").unwrap();
        assert!(stale(Want::Restore, &d));
        assert!(!restore(&d).unwrap());
        assert!(!stale(Want::Restore, &d));
        // a directory planted under the marker's name is not our marker: the registry is left
        // alone (nothing of ours could be changed back), and no launch is held cold for it
        std::fs::create_dir(d.join(MARKER_FILE)).unwrap();
        std::fs::write(d.join(MARKER_FILE).join("x"), b"x").unwrap();
        assert!(!marked(&d));
        assert!(ensure_off(&d).is_err());
        assert!(!is_off(&d));
        assert!(!restore(&d).unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }
}

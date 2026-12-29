//! Display modes never switch the Mac's real mode (docs/designs/display-modes.md).
//!
//! winemagic (headless and the presented desktop) reports one host mode, so win32u emulates
//! every mode change itself. Wine's winemac.drv (`VMMATE_DESKTOP_DISPLAY=winemac`) would
//! capture every display and call `CGDisplaySetDisplayMode`: win32u's `EmulateModeset` option
//! (`HKCU\Software\Wine\X11 Driver`, read by win32u for every driver) makes it record the mode
//! instead and never call the driver. Every environment gets it, written while the
//! environment is stopped; a value somebody else set stays.

use crate::error::Result;
use std::path::Path;

/// The key as user.reg spells it (backslashes doubled).
const KEY: &str = "Software\\\\Wine\\\\X11 Driver";
const LINE: &str = "\"EmulateModeset\"=\"Y\"";

/// `user` (user.reg text) with `EmulateModeset` on, unless the key already has a value of that
/// name (ours or one somebody set: left as it is).
pub fn set_emulate_modeset(user: &str) -> String {
    if crate::media::has_value(user, KEY, "EmulateModeset") {
        return user.to_string();
    }
    crate::media::set_value(
        user,
        KEY,
        "EmulateModeset",
        Some(LINE),
        crate::media::unix_now(),
    )
}

/// Writes it into the stopped environment `dir`'s user.reg; whether the file changed. The
/// caller makes sure no wineserver runs for `dir` (it would overwrite the hive).
pub fn ensure(dir: &Path) -> Result<bool> {
    let p = dir.join("user.reg");
    let Some(text) = crate::services::read_reg(&p)? else {
        return Ok(false);
    };
    let new = set_emulate_modeset(&text);
    if new == text {
        return Ok(false);
    }
    crate::services::write_reg(&p, &new)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\"mscoree\"=\"\"\n";

    #[test]
    fn emulate_modeset_added_once_and_a_foreign_value_kept() {
        let on = set_emulate_modeset(USER);
        assert!(on.contains("[Software\\\\Wine\\\\X11 Driver]"), "{on}");
        assert!(on.contains(LINE), "{on}");
        assert!(on.contains("\"mscoree\"=\"\""), "other keys stay");
        assert_eq!(set_emulate_modeset(&on), on, "idempotent");
        // somebody chose N: kept
        let n = crate::media::set_value(
            USER,
            KEY,
            "EmulateModeset",
            Some("\"EmulateModeset\"=\"N\""),
            1,
        );
        assert_eq!(set_emulate_modeset(&n), n);
        // an existing X11 Driver key with other values gains the value
        let other =
            crate::media::set_value(USER, KEY, "GrabPointer", Some("\"GrabPointer\"=\"Y\""), 1);
        let both = set_emulate_modeset(&other);
        assert!(
            both.contains(LINE) && both.contains("\"GrabPointer\"=\"Y\""),
            "{both}"
        );
        assert_eq!(
            both.matches("[Software\\\\Wine\\\\X11 Driver]").count(),
            1,
            "{both}"
        );
    }

    #[test]
    fn ensure_writes_a_stopped_environment_once() {
        let d = std::env::temp_dir().join(format!("vmm-dispmodes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(!ensure(&d).unwrap(), "no user.reg: nothing to do");
        std::fs::write(d.join("user.reg"), USER).unwrap();
        assert!(ensure(&d).unwrap());
        assert!(!ensure(&d).unwrap(), "already there");
        let t = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(t.contains(LINE), "{t}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

//! vmmate's CoreMessaging in environments (crates/vmmate-coremsg): the DispatcherQueue family
//! that Wine's coremessaging stubs out (Paint.NET 5 stopped on `Windows.System.DispatcherQueue`,
//! REGDB_E_CLASSNOTREG).
//!
//! Installed into a stopped win64 environment when it is created or reset:
//! - system32\coremessaging.dll: the x86-64 build (`vmmate_coremessaging.dll` beside the x86-64
//!   helper). x64 processes load it; on a native arm64 engine an aarch64 process skips the
//!   x86-64 image and gets Wine's builtin (the loader's machine fallback, engine arm64 patches);
//! - system32\coremessaging_wine.dll: Wine's own coremessaging, which every export the Rust
//!   DLL does not implement forwards to, and which DllGetActivationFactory hands other classes;
//! - HKCU\Software\Wine\DllOverrides `coremessaging=native,builtin` (Wine would otherwise load
//!   its builtin over the system32 file);
//! - the WinRT class `Windows.System.DispatcherQueue` (DllPath coremessaging.dll; Wine registers
//!   only `...DispatcherQueueController`).
//!
//! Default on; `VMMATE_COREMSG=0` puts Wine's DLL back. Only an override
//! or class entry of ours is ever changed: one somebody else set stays.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The x86-64 build's file name beside the helper.
pub const DLL: &str = "vmmate_coremessaging.dll";
const SYS: &str = "drive_c/windows/system32";
const TARGET: &str = "coremessaging.dll";
const WINE_COPY: &str = "coremessaging_wine.dll";
const OVERRIDES: &str = "Software\\\\Wine\\\\DllOverrides";
const OVERRIDE_LINE: &str = "\"coremessaging\"=\"native,builtin\"";
const CLASS_KEY: &str = "Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.System.DispatcherQueue";
const CLASS_LINE: &str = "\"DllPath\"=\"C:\\\\windows\\\\system32\\\\coremessaging.dll\"";
/// Wine's builtin PE images carry this in their DOS stub (offset 0x40).
const WINE_MARK: &[u8] = b"Wine builtin DLL";

fn var(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

/// Whether the file is a Wine builtin image (not ours, not some other native DLL).
fn is_wine_builtin(p: &Path) -> bool {
    use std::io::Read;
    let mut b = [0u8; 0x40 + 16];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok_and(|()| &b[0x40..] == WINE_MARK)
}

/// `user` (user.reg text) with our DLL override on or off (a value somebody else set stays).
pub fn set_override(user: &str, on: bool) -> String {
    let m = crate::media::has_line(user, OVERRIDES, OVERRIDE_LINE);
    let other = !m && crate::media::has_value(user, OVERRIDES, "coremessaging");
    let now = crate::media::unix_now();
    if on && !m && !other {
        crate::media::set_value(user, OVERRIDES, "coremessaging", Some(OVERRIDE_LINE), now)
    } else if !on && m {
        crate::media::set_value(user, OVERRIDES, "coremessaging", None, now)
    } else {
        user.to_string()
    }
}

/// `system` (system.reg text) with the `Windows.System.DispatcherQueue` class on or off.
pub fn set_class(system: &str, on: bool) -> String {
    let m = crate::media::has_line(system, CLASS_KEY, CLASS_LINE);
    let other = !m && crate::media::has_value(system, CLASS_KEY, "DllPath");
    let now = crate::media::unix_now();
    if on && !m && !other {
        crate::media::set_value(system, CLASS_KEY, "DllPath", Some(CLASS_LINE), now)
    } else if !on && m {
        crate::media::set_value(system, CLASS_KEY, "DllPath", None, now)
    } else {
        system.to_string()
    }
}

/// Where the files come from.
pub struct Sources {
    /// The x86-64 build of vmmate-coremsg.
    pub x64: Option<PathBuf>,
    /// Wine's 64-bit coremessaging.dll of the engine (lib/wine/<pe64 dir>).
    pub wine: Option<PathBuf>,
}

/// Install into (or, switched off, remove from) the stopped environment `dir`.
pub fn install(
    dir: &Path,
    arch: &str,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    if arch != "win64" {
        return Ok(json!({"enabled": false, "reason": "not a win64 environment"}));
    }
    let off = var("COREMSG").is_some_and(|v| v.trim() == "0");
    let sys = dir.join(SYS);
    if !sys.is_dir() {
        return Ok(json!({"enabled": false, "reason": "no system32"}));
    }
    let target = sys.join(TARGET);
    let wine_copy = sys.join(WINE_COPY);
    // Wine's DLL: the engine's (fresh after an engine update), else the environment's own
    // system32 file while it is still Wine's.
    let wine = src
        .wine
        .clone()
        .filter(|p| p.is_file())
        .or_else(|| is_wine_builtin(&target).then(|| target.clone()));
    let ours = src.x64.as_ref().filter(|p| p.is_file());
    let on = !off && ours.is_some() && (wine.is_some() || wine_copy.is_file());
    let mut copied = vec![];
    if let (true, Some(from)) = (on, ours) {
        if let Some(w) = wine.filter(|w| *w != wine_copy) {
            copy(&w, &wine_copy)
                .map_err(|e| Error::io_path("copy coremessaging to", &wine_copy, e))?;
            copied.push(WINE_COPY);
        }
        copy(from, &target).map_err(|e| Error::io_path("copy coremessaging to", &target, e))?;
        copied.push(TARGET);
    } else if wine_copy.is_file() && !is_wine_builtin(&target) {
        // switched off (or the build is gone): Wine's DLL back in its place
        let w = src
            .wine
            .clone()
            .filter(|p| p.is_file())
            .unwrap_or(wine_copy.clone());
        copy(&w, &target).map_err(|e| Error::io_path("copy coremessaging to", &target, e))?;
        let _ = std::fs::remove_file(&wine_copy);
        copied.push("restored");
    }
    let mut changed = vec![];
    for (name, f) in [
        ("user.reg", set_override as fn(&str, bool) -> String),
        ("system.reg", set_class),
    ] {
        let p = dir.join(name);
        if let Some(text) = crate::services::read_reg(&p)? {
            let new = f(&text, on);
            if new != text {
                crate::services::write_reg(&p, &new)?;
                changed.push(name);
            }
        }
    }
    let reason = if off {
        Some("VMMATE_COREMSG=0")
    } else if !on {
        Some(
            "no vmmate_coremessaging.dll beside the x86-64 helper (cargo rustc -p vmmate-coremsg --crate-type cdylib), or no Wine coremessaging",
        )
    } else {
        None
    };
    Ok(json!({"enabled": on, "copied": copied, "registry_changed": changed, "reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\DllOverrides] 1791879820\n#time=1dd5aec2721b144\n\"mscoree\"=\"\"\n\n[Software\\\\Wine\\\\Fonts] 1\n";
    const SYSTEM: &str = "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.System.DispatcherQueueController] 1793258858\n#time=1dd6776f985be3c\n\"DllPath\"=\"C:\\\\windows\\\\system32\\\\coremessaging.dll\"\n";

    #[test]
    fn override_on_off_and_foreign_kept() {
        let on = set_override(USER, true);
        assert!(on.contains("\"coremessaging\"=\"native,builtin\""), "{on}");
        assert!(on.contains("\"mscoree\"=\"\""));
        assert_eq!(set_override(&on, true), on, "idempotent");
        let off = set_override(&on, false);
        assert!(!off.contains("coremessaging"), "{off}");
        // somebody else's override stays either way
        let foreign = set_value_raw(USER, "\"coremessaging\"=\"builtin\"");
        assert_eq!(set_override(&foreign, true), foreign);
        assert_eq!(set_override(&foreign, false), foreign);
    }

    fn set_value_raw(text: &str, line: &str) -> String {
        crate::media::set_value(text, OVERRIDES, "coremessaging", Some(line), 1)
    }

    #[test]
    fn dispatcher_queue_class_registered_and_removed() {
        let on = set_class(SYSTEM, true);
        assert!(
            on.contains("[Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.System.DispatcherQueue]"),
            "{on}"
        );
        assert_eq!(
            on.matches(CLASS_LINE).count(),
            2,
            "ours and the controller's"
        );
        assert_eq!(set_class(&on, true), on);
        let off = set_class(&on, false);
        assert_eq!(off.matches(CLASS_LINE).count(), 1, "the controller's stays");
    }

    fn env(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-coremsg-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(SYS)).unwrap();
        std::fs::write(d.join("user.reg"), USER).unwrap();
        std::fs::write(d.join("system.reg"), SYSTEM).unwrap();
        d
    }

    fn wine_image() -> Vec<u8> {
        let mut b = vec![0u8; 0x40];
        b[0] = b'M';
        b[1] = b'Z';
        b.extend_from_slice(WINE_MARK);
        b.extend_from_slice(b"rest");
        b
    }

    #[test]
    fn install_then_switch_off_restores_wine() {
        let d = env("inst");
        let src_dir = d.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let ours = src_dir.join(DLL);
        std::fs::write(&ours, b"MZ-ours").unwrap();
        let sys = d.join(SYS);
        std::fs::write(sys.join(TARGET), wine_image()).unwrap();
        let src = Sources {
            x64: Some(ours.clone()),
            wine: None,
        };
        let cp = |f: &Path, t: &Path| std::fs::copy(f, t);
        let v = install(&d, "win64", &src, cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), b"MZ-ours");
        assert_eq!(std::fs::read(sys.join(WINE_COPY)).unwrap(), wine_image());
        let user = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(user.contains(OVERRIDE_LINE));
        // again (env reset): the saved Wine copy is kept, ours re-copied
        let v = install(&d, "win64", &src, cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(std::fs::read(sys.join(WINE_COPY)).unwrap(), wine_image());
        // the build gone: Wine's back
        let none = Sources {
            x64: None,
            wine: None,
        };
        let v = install(&d, "win64", &none, cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), wine_image());
        assert!(!sys.join(WINE_COPY).exists());
        let user = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(!user.contains("coremessaging"));
        let system = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert_eq!(system.matches(CLASS_LINE).count(), 1);
        assert_eq!(
            install(&d, "win32", &src, cp).unwrap()["enabled"],
            false,
            "win64 only"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}

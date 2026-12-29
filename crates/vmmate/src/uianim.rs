//! vmmate's Windows Animation Manager in environments (crates/vmmate-uianimation): the v1
//! UIAnimationManager, timer and transition library that Wine's uianimation stubs out
//! (Paint.NET 5.1 stops at start-up on CreateSmoothStopTransition's E_NOTIMPL).
//!
//! Installed into a stopped win64 environment when it is created or reset:
//! - system32\uianimation.dll: the x86-64 build (`vmmate_uianimation.dll` beside the x86-64
//!   helper). x64 processes load it; on a native arm64 engine an aarch64 process skips the
//!   x86-64 image and gets Wine's builtin (the loader's machine fallback, engine arm64 patches);
//! - system32\uianimation_wine.dll: Wine's own uianimation, which the exports the Rust DLL does
//!   not implement forward to, and which DllGetClassObject hands other class ids;
//! - HKCU\Software\Wine\DllOverrides `uianimation=native,builtin` (Wine would otherwise load
//!   its builtin over the system32 file).
//!
//! No registry classes: Wine registers the four v1 CLSIDs with InprocServer32 uianimation.dll
//! (dlls/uianimation/uianimation_reg.idl), which now loads this DLL.
//!
//! Default on; `VMMATE_UIANIM=0` puts Wine's DLL back. Only an override
//! of ours is ever changed: one somebody else set stays.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The x86-64 build's file name beside the helper.
pub const DLL: &str = "vmmate_uianimation.dll";
const SYS: &str = "drive_c/windows/system32";
const TARGET: &str = "uianimation.dll";
const WINE_COPY: &str = "uianimation_wine.dll";
const OVERRIDES: &str = "Software\\\\Wine\\\\DllOverrides";
const OVERRIDE_LINE: &str = "\"uianimation\"=\"native,builtin\"";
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
    let other = !m && crate::media::has_value(user, OVERRIDES, "uianimation");
    let now = crate::media::unix_now();
    if on && !m && !other {
        crate::media::set_value(user, OVERRIDES, "uianimation", Some(OVERRIDE_LINE), now)
    } else if !on && m {
        crate::media::set_value(user, OVERRIDES, "uianimation", None, now)
    } else {
        user.to_string()
    }
}

/// Where the files come from.
pub struct Sources {
    /// The x86-64 build of vmmate-uianimation.
    pub x64: Option<PathBuf>,
    /// Wine's 64-bit uianimation.dll of the engine (lib/wine/<pe64 dir>).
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
    let off = var("UIANIM").is_some_and(|v| v.trim() == "0");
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
                .map_err(|e| Error::io_path("copy uianimation to", &wine_copy, e))?;
            copied.push(WINE_COPY);
        }
        copy(from, &target).map_err(|e| Error::io_path("copy uianimation to", &target, e))?;
        copied.push(TARGET);
    } else if wine_copy.is_file() && !is_wine_builtin(&target) {
        // switched off (or the build is gone): Wine's DLL back in its place
        let w = src
            .wine
            .clone()
            .filter(|p| p.is_file())
            .unwrap_or(wine_copy.clone());
        copy(&w, &target).map_err(|e| Error::io_path("copy uianimation to", &target, e))?;
        let _ = std::fs::remove_file(&wine_copy);
        copied.push("restored");
    }
    let mut changed = vec![];
    let p = dir.join("user.reg");
    if let Some(text) = crate::services::read_reg(&p)? {
        let new = set_override(&text, on);
        if new != text {
            crate::services::write_reg(&p, &new)?;
            changed.push("user.reg");
        }
    }
    // an x64 registration through the DLL before its DllRegisterServer fixed it up named
    // uianimation_wine.dll: back on uianimation.dll, on or off
    if crate::rustmods::repair_env_class_servers(dir, "uianimation")? {
        changed.push("system.reg");
    }
    let reason = if off {
        Some("VMMATE_UIANIM=0")
    } else if !on {
        Some(
            "no vmmate_uianimation.dll beside the x86-64 helper (cargo rustc -p vmmate-uianimation --crate-type cdylib), or no Wine uianimation",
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

    #[test]
    fn uianim_override_on_off_and_foreign_kept() {
        let on = set_override(USER, true);
        assert!(on.contains("\"uianimation\"=\"native,builtin\""), "{on}");
        assert!(on.contains("\"mscoree\"=\"\""));
        assert_eq!(set_override(&on, true), on, "idempotent");
        let off = set_override(&on, false);
        assert!(!off.contains("uianimation"), "{off}");
        // somebody else's override stays either way
        let foreign = crate::media::set_value(
            USER,
            OVERRIDES,
            "uianimation",
            Some("\"uianimation\"=\"builtin\""),
            1,
        );
        assert_eq!(set_override(&foreign, true), foreign);
        assert_eq!(set_override(&foreign, false), foreign);
    }

    fn env(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-uianim-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(SYS)).unwrap();
        std::fs::write(d.join("user.reg"), USER).unwrap();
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
    fn uianim_install_then_switch_off_restores_wine() {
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
        assert!(!user.contains("uianimation"));
        assert_eq!(
            install(&d, "win32", &src, cp).unwrap()["enabled"],
            false,
            "win64 only"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}

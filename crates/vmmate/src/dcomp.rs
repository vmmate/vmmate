//! vmmate's composition in environments (crates/vmmate-dcomp): Windows.UI.Composition's
//! CompositorController and Compositor, which Wine's dcomp stubs out (Paint.NET 5 exited with
//! CLASS_E_CLASSNOTAVAILABLE on `Windows.UI.Composition.Core.CompositorController`;
//! docs/designs/composition.md).
//!
//! Default on (Paint.NET 5 fails at start without it), a flip of the shared arm
//! (crate::rustmods::Rollout::Flip):
//! `VMMATE_DCOMP=0` or `VMMATE_FLIPS=0` in the controller's environment
//! turns it off, `VMMATE_DCOMP=1` forces it on. Installed into a stopped win64 environment when it
//! is created or reset:
//! - system32\dcomp.dll: the x86-64 build (`vmmate_dcomp.dll` beside the x86-64 helper). x64
//!   processes load it; an aarch64 process skips the x86-64 image and gets Wine's builtin;
//! - system32\dcomp_wine.dll: Wine's own dcomp, which every export the Rust DLL does not
//!   implement forwards to, and which DllGetActivationFactory hands other classes;
//! - HKCU\Software\Wine\DllOverrides `dcomp=native,builtin`;
//! - the WinRT classes `Windows.UI.Composition.Core.CompositorController` and
//!   `Windows.UI.Composition.Compositor` (DllPath dcomp.dll).
//!
//! The swap chains it shows come from Wine's dxgi with lane patch 0005
//! (CreateSwapChainForComposition); on an engine without it, apps get the old E_NOTIMPL there.
//! Switched off, Wine's DLL goes back and only entries of ours are removed.

use crate::error::{Error, Result};
use crate::rustmods::{Arm, Rollout};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The x86-64 build's file name beside the helper.
pub const DLL: &str = "vmmate_dcomp.dll";
const SYS: &str = "drive_c/windows/system32";
const TARGET: &str = "dcomp.dll";
const WINE_COPY: &str = "dcomp_wine.dll";
const OVERRIDES: &str = "Software\\\\Wine\\\\DllOverrides";
const OVERRIDE_LINE: &str = "\"dcomp\"=\"native,builtin\"";
const CLASS_KEYS: [&str; 2] = [
    "Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.UI.Composition.Core.CompositorController",
    "Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.UI.Composition.Compositor",
];
const CLASS_LINE: &str = "\"DllPath\"=\"C:\\\\windows\\\\system32\\\\dcomp.dll\"";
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
    let other = !m && crate::media::has_value(user, OVERRIDES, "dcomp");
    let now = crate::media::unix_now();
    if on && !m && !other {
        crate::media::set_value(user, OVERRIDES, "dcomp", Some(OVERRIDE_LINE), now)
    } else if !on && m {
        crate::media::set_value(user, OVERRIDES, "dcomp", None, now)
    } else {
        user.to_string()
    }
}

/// `system` (system.reg text) with the two composition classes on or off.
pub fn set_classes(system: &str, on: bool) -> String {
    let now = crate::media::unix_now();
    let mut text = system.to_string();
    for key in CLASS_KEYS {
        let m = crate::media::has_line(&text, key, CLASS_LINE);
        let other = !m && crate::media::has_value(&text, key, "DllPath");
        if on && !m && !other {
            text = crate::media::set_value(&text, key, "DllPath", Some(CLASS_LINE), now);
        } else if !on && m {
            text = crate::media::set_value(&text, key, "DllPath", None, now);
        }
    }
    text
}

/// Where the files come from.
pub struct Sources {
    /// The x86-64 build of vmmate-dcomp.
    pub x64: Option<PathBuf>,
    /// Wine's 64-bit dcomp.dll of the engine (lib/wine/<pe64 dir>).
    pub wine: Option<PathBuf>,
}

/// The default while `VMMATE_DCOMP` is neither `1` nor `0`: flipped on.
pub const ROLLOUT: Rollout = Rollout::Flip;

/// Whether the controller's switches ask for it (`VMMATE_DCOMP`, else the flip arm).
pub fn wanted() -> bool {
    let v = var("DCOMP");
    if let Some(t) = v.as_deref().map(str::trim)
        && !matches!(t, "" | "0" | "1")
    {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| {
            eprintln!("vmmate: unknown VMMATE_DCOMP={t:?} (known: 0, 1): the default");
        });
    }
    wanted_by(v.as_deref(), Arm::current())
}

/// [`wanted`] for the switch's value and the flip arm: `1` on, `0` off, else [`ROLLOUT`].
fn wanted_by(switch: Option<&str>, arm: Arm) -> bool {
    match switch.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => ROLLOUT.on_in(arm),
    }
}

/// Install into (or, not wanted, remove from) the stopped environment `dir`.
pub fn install(
    dir: &Path,
    arch: &str,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    install_as(dir, arch, src, wanted(), copy)
}

fn install_as(
    dir: &Path,
    arch: &str,
    src: &Sources,
    want: bool,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    if arch != "win64" {
        return Ok(json!({"enabled": false, "reason": "not a win64 environment"}));
    }
    let sys = dir.join(SYS);
    if !sys.is_dir() {
        return Ok(json!({"enabled": false, "reason": "no system32"}));
    }
    let target = sys.join(TARGET);
    let wine_copy = sys.join(WINE_COPY);
    // files inside the environment are the guest's: used as a source only when they are regular
    // files (never through a link)
    let regular = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
    let engine_wine = src.wine.clone().filter(|p| p.is_file());
    let wine = engine_wine
        .clone()
        .or_else(|| (regular(&target) && is_wine_builtin(&target)).then(|| target.clone()));
    let ours = src.x64.as_ref().filter(|p| p.is_file());
    let mut on = want && ours.is_some() && (wine.is_some() || regular(&wine_copy));
    let mut copied = vec![];
    let mut failed = None;
    if let (true, Some(from)) = (on, ours) {
        let mut step = || -> std::io::Result<()> {
            if let Some(w) = wine.as_ref().filter(|w| **w != wine_copy) {
                copy(w, &wine_copy)?;
                copied.push(WINE_COPY);
            }
            copy(from, &target)?;
            copied.push(TARGET);
            Ok(())
        };
        if let Err(e) = step() {
            // a half-written install leaves the environment as if the switch were off
            failed = Some(format!("install failed, switched off: {e}"));
            on = false;
            copied.clear();
        }
    }
    let wine_copy_left = regular(&wine_copy);
    if !on
        && (wine_copy_left || failed.is_some())
        && !(regular(&target) && is_wine_builtin(&target))
    {
        let w = engine_wine
            .clone()
            .or_else(|| wine_copy_left.then(|| wine_copy.clone()));
        if let Some(w) = w {
            copy(&w, &target).map_err(|e| Error::io_path("copy dcomp to", &target, e))?;
            copied.push("restored");
        }
    }
    if !on && wine_copy_left {
        let _ = std::fs::remove_file(&wine_copy);
    }
    let mut changed = vec![];
    for (name, f) in [
        ("user.reg", set_override as fn(&str, bool) -> String),
        ("system.reg", set_classes),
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
    let reason = if let Some(f) = &failed {
        Some(f.as_str())
    } else if !want {
        Some(if var("DCOMP").is_some_and(|v| v.trim() == "0") {
            "VMMATE_DCOMP=0"
        } else {
            "VMMATE_FLIPS=0"
        })
    } else if !on {
        Some(
            "no vmmate_dcomp.dll beside the x86-64 helper (cargo rustc -p vmmate-dcomp --crate-type cdylib), or no Wine dcomp",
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
    fn default_on_kill_switch_and_flip_arm() {
        assert!(wanted_by(None, Arm::Default), "on by default");
        assert!(wanted_by(Some(""), Arm::Default));
        assert!(
            wanted_by(Some("yes"), Arm::Default),
            "an unknown word keeps the default"
        );
        assert!(
            !wanted_by(Some("0"), Arm::Default),
            "VMMATE_DCOMP=0 is the kill switch"
        );
        assert!(!wanted_by(Some(" 0 "), Arm::Next));
        assert!(!wanted_by(None, Arm::Off), "VMMATE_FLIPS=0 undoes the flip");
        assert!(
            !wanted_by(None, Arm::of(Some("typo"))),
            "an unknown arm fails safe"
        );
        assert!(
            wanted_by(Some("1"), Arm::Off),
            "the component's own =1 wins"
        );
        assert!(wanted_by(None, Arm::Next));
        assert_eq!(ROLLOUT, Rollout::Flip);
    }

    #[test]
    fn override_and_classes_on_off_foreign_kept() {
        let on = set_override(USER, true);
        assert!(on.contains(OVERRIDE_LINE), "{on}");
        assert_eq!(set_override(&on, true), on, "idempotent");
        assert!(!set_override(&on, false).contains("\"dcomp\""));
        let foreign =
            crate::media::set_value(USER, OVERRIDES, "dcomp", Some("\"dcomp\"=\"builtin\""), 1);
        assert_eq!(set_override(&foreign, true), foreign);
        let on = set_classes(SYSTEM, true);
        assert_eq!(on.matches(CLASS_LINE).count(), 2, "{on}");
        assert!(on.contains("Windows.UI.Composition.Core.CompositorController]"));
        assert!(on.contains("coremessaging.dll"), "other classes stay");
        assert_eq!(set_classes(&on, true), on);
        let off = set_classes(&on, false);
        assert_eq!(off.matches(CLASS_LINE).count(), 0, "{off}");
        assert!(off.contains("coremessaging.dll"));
    }

    fn env(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-dcomp-{name}-{}", std::process::id()));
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
    fn failed_install_leaves_the_environment_switched_off() {
        let d = env("fail");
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
        // the copy of ours writes half a file, then fails
        let half = |f: &Path, t: &Path| {
            if f.ends_with(DLL) {
                std::fs::write(t, b"MZ-o")?;
                return Err(std::io::Error::other("disk full"));
            }
            std::fs::copy(f, t)
        };
        let v = install_as(&d, "win64", &src, true, half).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert!(v["reason"].as_str().unwrap().contains("disk full"), "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), wine_image());
        assert!(!sys.join(WINE_COPY).exists());
        let user = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(!user.contains("\"dcomp\""));
        let system = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert_eq!(system.matches(CLASS_LINE).count(), 0);
        // a link planted as dcomp_wine.dll is never a copy source
        std::fs::write(sys.join(TARGET), b"MZ-ours").unwrap();
        std::os::unix::fs::symlink(&ours, sys.join(WINE_COPY)).unwrap();
        let cp = |f: &Path, t: &Path| std::fs::copy(f, t);
        let v = install_as(&d, "win64", &src, false, cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert!(v["copied"].as_array().unwrap().is_empty(), "{v}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn opt_in_install_then_off_restores_wine() {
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
        // not wanted: nothing changes
        let v = install_as(&d, "win64", &src, false, cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), wine_image());
        // wanted
        let v = install_as(&d, "win64", &src, true, cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), b"MZ-ours");
        assert_eq!(std::fs::read(sys.join(WINE_COPY)).unwrap(), wine_image());
        let system = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert_eq!(system.matches(CLASS_LINE).count(), 2);
        // off again: Wine's back, our entries gone
        let v = install_as(&d, "win64", &src, false, cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(std::fs::read(sys.join(TARGET)).unwrap(), wine_image());
        assert!(!sys.join(WINE_COPY).exists());
        let user = std::fs::read_to_string(d.join("user.reg")).unwrap();
        assert!(!user.contains("\"dcomp\""));
        let system = std::fs::read_to_string(d.join("system.reg")).unwrap();
        assert_eq!(system.matches(CLASS_LINE).count(), 0);
        assert_eq!(
            install_as(&d, "win32", &src, true, cp).unwrap()["enabled"],
            false
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}

//! Glue over vmmate-winclasses (docs/specs/controller-winrt-classes.md): vmmate's FrameworkInputPane
//! COM class (crates/vmmate-inputpane, `VMMATE_INPUTPANE`, on unless `0`) and SpeechSynthesizer
//! runtime class (crates/vmmate-speech, `VMMATE_SPEECH`, on unless `0` since the all-on build) in a
//! stopped environment when it is created or reset, and again at each cold start (runtime.rs
//! `refresh_registry_edits`, CF1R L5), so a switch flip or a prefix update reaches existing
//! environments.
//! The files are comcompat's module sets (system32 serves the 64-bit view, syswow64 the 32-bit one,
//! WRC-6); the registry rules are the crate's (WRC-7, WRC-8, WRC-11). `VMMATE_INPUTPANE` is on by
//! default and exactly `0` turns it off (since engine patch 0227 Avalonia's IsTypePresent
//! probe finds Windows.UI.ViewManagement.InputPane, asks for FrameworkInputPane on every window, and
//! without the class ImageGlass 10 never shows one). `VMMATE_SPEECH` stays opt-in.
//!
//! WRC-9: a view that goes off has `system.reg` written back before its files go, and a view that
//! goes on is registered only once its file is in place. WRC-10: env_reset rebuilds through here,
//! so a reset after a prefix update makes the class ours again. `system.reg` is parsed once per
//! build and written only when its text changes.

use crate::comcompat::{Module, Sources};
use crate::error::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use vmmate_winclasses::{Class, Doc, State, View};

const CLASSES: [(Module, Class); 2] = [
    (
        Module {
            name: "vmmate_inputpane",
            switch: "INPUTPANE",
            default_on: true,
        },
        Class::InputPane,
    ),
    (
        Module {
            name: "vmmate_speech",
            switch: "SPEECH",
            default_on: true,
        },
        Class::Speech,
    ),
];

/// The environment's `system.reg`: parsed once, and the text last written (or read).
struct Reg {
    path: PathBuf,
    doc: Doc,
    disk: String,
}

impl Reg {
    /// None when the file is missing or not UTF-8 (nothing is registered then).
    fn read(dir: &Path) -> Result<Option<Reg>> {
        let path = dir.join("system.reg");
        Ok(crate::services::read_reg(&path)?.map(|disk| Reg {
            doc: Doc::new(&disk),
            path,
            disk,
        }))
    }

    /// Write the text when it changed; whether it did.
    fn save(&mut self) -> Result<bool> {
        let text = self.doc.text();
        if text == self.disk {
            return Ok(false);
        }
        crate::services::write_reg(&self.path, &text)?;
        self.disk = text;
        Ok(true)
    }
}

/// Install and register, or (not wanted) unregister and remove, in the stopped environment `dir`.
pub fn install(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let mut reg = Reg::read(dir)?;
    let mut out = json!({});
    for (m, class) in &CLASSES {
        let want = crate::comcompat::wanted(m);
        out[m.name] = install_as(
            dir,
            arch,
            native_arm64,
            src,
            m,
            *class,
            want,
            &mut reg,
            &copy,
        )?;
    }
    Ok(out)
}

#[allow(
    clippy::too_many_arguments,
    reason = "comcompat::install_as's arguments plus the class and the parsed system.reg"
)]
fn install_as(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    m: &Module,
    class: Class,
    want: bool,
    reg: &mut Option<Reg>,
    copy: &impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let fits = arch == "win64" && native_arm64;
    let views = [
        (View::Bits64, "system32", &src.a64),
        (View::Bits32, "syswow64", &src.x86),
    ];
    let planned = |sub: &str, from: &Option<PathBuf>| {
        want && fits
            && from.as_ref().is_some_and(|d| {
                crate::comcompat::siblings(m.name, sub)
                    .iter()
                    .all(|s| d.join(s).is_file())
            })
    };
    let stamp = crate::media::unix_now();
    let mut changed = false;

    if let Some(r) = reg.as_mut() {
        for (view, sub, from) in views {
            if !planned(sub, from) {
                r.doc.apply(class, view, false, stamp);
            }
        }
        changed |= r.save()?;
    }

    let mut v = crate::comcompat::install_as(dir, arch, native_arm64, src, m, want, copy)?;

    let mut states = [State::Wine, State::Wine];
    for ((view, sub, from), state) in views.into_iter().zip(states.iter_mut()) {
        let on = planned(sub, from)
            && placed(dir, sub, m.name).unwrap_or_else(|why| {
                eprintln!(
                    "vmmate: {} not registered for {sub} in {}: {why}",
                    m.name,
                    dir.display()
                );
                if v["refused"][sub].is_null() {
                    v["refused"][sub] = json!(why);
                }
                false
            });
        if let Some(r) = reg.as_mut() {
            *state = r.doc.apply(class, view, on, stamp);
        }
    }
    if let Some(r) = reg.as_mut() {
        changed |= r.save()?;
    }
    let [bits64, bits32] = states;
    v["views"] = json!({"64": bits64.name(), "32": bits32.name()});
    v["registry_changed"] = json!(changed);
    let (enabled, why) = vmmate_winclasses::report(want, bits64, bits32);
    v["enabled"] = json!(enabled);
    if let Some(why) = why {
        v["reason"] = json!(why);
    } else if reg.is_none() && want && fits {
        v["reason"] = json!("no readable system.reg to register the class in");
    }
    Ok(v)
}

/// Whether the view's file (the module's front `<name>.dll`) is a regular file in `sub`; an error
/// (the reason) when `sub` is not a directory, or a link on the way: never followed (L3).
fn placed(dir: &Path, sub: &str, name: &str) -> std::result::Result<bool, String> {
    let d = dir.join("drive_c/windows").join(sub);
    match crate::guestfs::stat_at(dir, &d) {
        Ok(Some(st)) if st.st_mode & libc::S_IFMT == libc::S_IFDIR => {}
        Ok(None) => return Ok(false),
        Ok(Some(_)) => return Err("not a directory".to_string()),
        Err(e) => return Err(e.to_string()),
    }
    match crate::guestfs::stat_at(dir, &d.join(format!("{name}.dll"))) {
        Ok(st) => Ok(st.is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFREG)),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINE: &str = "WINE REGISTRY Version 2\n;; All keys relative to \\\\Machine\n\n#arch=win64\n\n[Software\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.Media.SpeechSynthesis.SpeechSynthesizer] 1793258858\n#time=1dd6776f985be3c\n\"DllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n\n[Software\\\\Wow6432Node\\\\Microsoft\\\\WindowsRuntime\\\\ActivatableClassId\\\\Windows.Media.SpeechSynthesis.SpeechSynthesizer] 1793258858\n#time=1dd6776f985be3c\n\"DllPath\"=\"C:\\\\windows\\\\system32\\\\windows.media.speech.dll\"\n";

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-winclasses-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn env(root: &Path) -> PathBuf {
        let d = root.join("env");
        for sub in ["system32", "syswow64"] {
            std::fs::create_dir_all(d.join("drive_c/windows").join(sub)).unwrap();
        }
        std::fs::write(d.join("system.reg"), WINE).unwrap();
        d
    }

    /// The helpers' directories with every sibling of both modules for `subs`.
    fn sources(root: &Path, subs: &[&str]) -> Sources {
        let (a64, x86) = (root.join("a64"), root.join("x86"));
        for (d, sub) in [(&a64, "system32"), (&x86, "syswow64")] {
            std::fs::create_dir_all(d).unwrap();
            if subs.contains(&sub) {
                for (m, _) in &CLASSES {
                    for s in crate::comcompat::siblings(m.name, sub) {
                        std::fs::write(d.join(&s), s.as_bytes()).unwrap();
                    }
                }
            }
        }
        Sources {
            a64: Some(a64),
            x86: Some(x86),
        }
    }

    fn reg(d: &Path) -> String {
        std::fs::read_to_string(d.join("system.reg")).unwrap()
    }

    fn cp(f: &Path, t: &Path) -> std::io::Result<u64> {
        std::fs::copy(f, t)
    }

    /// WRC-9, on: while a file is copied, no registration names our DLL yet.
    fn cp_checked(d: &Path) -> impl Fn(&Path, &Path) -> std::io::Result<u64> + '_ {
        move |f, t| {
            assert!(
                !reg(d).contains("vmmate_"),
                "registered before {}",
                t.display()
            );
            std::fs::copy(f, t)
        }
    }

    fn speech() -> &'static Module {
        &CLASSES[1].0
    }

    /// One class through install's path: system.reg read once, then install_as.
    fn speech_as(
        d: &Path,
        native: bool,
        src: &Sources,
        want: bool,
        copy: &impl Fn(&Path, &Path) -> std::io::Result<u64>,
    ) -> Value {
        let mut reg = Reg::read(d).unwrap();
        install_as(
            d,
            "win64",
            native,
            src,
            speech(),
            Class::Speech,
            want,
            &mut reg,
            copy,
        )
        .unwrap()
    }

    #[test]
    fn speech_is_on_by_default_with_zero_the_kill_switch() {
        assert!(speech().default_on, "on since the all-on build");
        assert!(crate::comcompat::switch_on(None, speech().default_on));
        assert!(!crate::comcompat::switch_on(Some("0"), speech().default_on));
    }

    #[test]
    fn on_registers_after_the_files_and_off_gives_the_text_back() {
        let root = tmp("onoff");
        let d = env(&root);
        let src = sources(&root, &["system32", "syswow64"]);
        let v = speech_as(&d, true, &src, true, &cp_checked(&d));
        assert_eq!(v["enabled"], json!(true), "{v}");
        assert_eq!(v["views"], json!({"64": "ours", "32": "ours"}));
        assert!(
            d.join("drive_c/windows/system32/vmmate_speech.dll")
                .is_file()
        );
        assert!(reg(&d).contains("vmmate_speech.dll"));

        let v = speech_as(&d, true, &src, false, &cp);
        assert_eq!(v["enabled"], json!(false), "{v}");
        assert_eq!(v["views"], json!({"64": "wine", "32": "wine"}));
        assert!(
            !d.join("drive_c/windows/system32/vmmate_speech.dll")
                .exists()
        );
        assert_eq!(reg(&d), WINE);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_view_with_its_file_is_registered() {
        let root = tmp("views");
        let d = env(&root);
        let src = sources(&root, &["syswow64"]);
        let v = speech_as(&d, true, &src, true, &cp_checked(&d));
        assert_eq!(v["views"], json!({"64": "wine", "32": "ours"}), "{v}");
        assert_eq!(v["enabled"], json!(false));
        assert_eq!(v["reason"], json!("only the 32-bit file is in place"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reset_after_a_prefix_update_makes_it_ours_again() {
        let root = tmp("reset");
        let d = env(&root);
        let src = sources(&root, &["system32", "syswow64"]);
        speech_as(&d, true, &src, true, &cp);
        std::fs::write(d.join("system.reg"), WINE).unwrap();
        let v = speech_as(&d, true, &src, true, &cp);
        assert_eq!(v["views"], json!({"64": "ours", "32": "ours"}), "{v}");
        assert_eq!(v["registry_changed"], json!(true));
        let v = speech_as(&d, true, &src, true, &cp);
        assert_eq!(
            v["registry_changed"],
            json!(false),
            "unchanged text is not written"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn not_a_native_win64_environment_stays_wine() {
        let root = tmp("fits");
        let d = env(&root);
        let src = sources(&root, &["system32", "syswow64"]);
        let v = speech_as(&d, false, &src, true, &cp);
        assert_eq!(v["enabled"], json!(false), "{v}");
        assert_eq!(reg(&d), WINE);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// FrameworkInputPane is on unless the switch is exactly `0` (trimmed). Unset, the class
    /// is registered in both views of a fresh environment. (The speech class's default is pinned by
    /// speech_is_on_by_default_with_zero_the_kill_switch since the all-on build.)
    #[test]
    fn inputpane_is_on_by_default_and_exactly_0_turns_it_off() {
        let (pane, class) = &CLASSES[0];
        assert_eq!((pane.name, pane.switch), ("vmmate_inputpane", "INPUTPANE"));
        assert!(pane.default_on);
        let on = |v| crate::comcompat::switch_on(v, pane.default_on);
        for v in [
            None,
            Some("1"),
            Some(""),
            Some("yes"),
            Some("00"),
            Some("off"),
        ] {
            assert!(on(v), "{v:?}");
        }
        for v in [Some("0"), Some(" 0\n")] {
            assert!(!on(v), "{v:?}");
        }

        let root = tmp("paneon");
        let d = env(&root);
        let src = sources(&root, &["system32", "syswow64"]);
        let pane_as = |want: bool, copy: &dyn Fn(&Path, &Path) -> std::io::Result<u64>| {
            let mut r = Reg::read(&d).unwrap();
            install_as(&d, "win64", true, &src, pane, *class, want, &mut r, &copy).unwrap()
        };
        let v = pane_as(on(None), &cp_checked(&d));
        assert_eq!(v["enabled"], json!(true), "{v}");
        assert_eq!(v["views"], json!({"64": "ours", "32": "ours"}));
        assert!(reg(&d).contains("vmmate_inputpane.dll"));

        let v = pane_as(on(Some("0")), &cp);
        assert_eq!(v["views"], json!({"64": "wine", "32": "wine"}), "{v}");
        assert!(
            !d.join("drive_c/windows/system32/vmmate_inputpane.dll")
                .exists()
        );
        assert_eq!(reg(&d), WINE);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_linked_syswow64_is_skipped_and_never_followed() {
        let root = tmp("link");
        let d = env(&root);
        let src = sources(&root, &["system32", "syswow64"]);
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("vmmate_speech.dll"), b"planted").unwrap();
        let wow = d.join("drive_c/windows/syswow64");
        std::fs::remove_dir_all(&wow).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &wow).unwrap();
        let v = speech_as(&d, true, &src, true, &cp);
        assert_eq!(v["views"], json!({"64": "ours", "32": "wine"}), "{v}");
        assert_eq!(v["enabled"], json!(true));
        assert!(v["refused"]["syswow64"].is_string(), "{v}");
        assert_eq!(
            std::fs::read(elsewhere.join("vmmate_speech.dll")).unwrap(),
            b"planted"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}

//! vmmate's COM install fixes in environments (docs/designs/com-install-compat.md):
//! `vmmate_marta.dll` (crates/vmmate-marta, SetSecurityInfo's key reopen for advapi32, engine glue
//! patch 0265, `VMMATE_MARTA=1`), `vmmate_ndrtl.dll` (crates/vmmate-ndrtl, typelib string rules
//! for rpcrt4, glue patch 0266, `VMMATE_NDRTL=1`), `vmmate_cosec.dll` (crates/vmmate-cosec,
//! IClientSecurity on COM proxies for combase, glue patch 0267, `VMMATE_COSEC=1`) and
//! `vmmate_msiref.dll` (crates/vmmate-msiref, msi RemoveFiles' guard for a file another product
//! still owns, glue patch 0268, `VMMATE_MSIREF=1`, docs/designs/msi-refcount.md). Wine has
//! none of these modules: the glue loads each with `LOAD_LIBRARY_SEARCH_SYSTEM32` only while its
//! switch is `1` in the process, so the DLLs alone change nothing (crates/vmmate-ndrtl/glue/README.md,
//! crates/vmmate-cosec/glue/README.md). `vmmate_faudio.dll` (crates/vmmate-faudio, OPT-PLAT-RT item 7,
//! docs/designs/faudio-native-i386.md) is the same kind of module for i386 FAudio's mixing kernels
//! (engine patch arm64ec/0082, `VMMATE_FAUDIO_NATIVE`, on by default since 27 Nov, `=0` its kill switch).
//!
//! A module is installed into a stopped win64 environment of a native arm64 engine when it is created
//! or reset with its switch on (`VMMATE_<switch>` or `VMMATE_<switch>` in the controller's
//! environment, [`wanted`]), and taken out again (only our files) when it is created or reset with it
//! off. MARTA, NDRTL and COSEC are on by default (docs/designs/ch3-browsers-default.md:
//! Chrome's and Edge's enterprise MSIs need them), `=0` is each one's kill switch, and the controller
//! passes each one's value into every engine process as `VMMATE_<switch>=1|0` (policy.rs child_env),
//! because the glue runs only with `1` in the process; MSIREF joined them in the all-on build
//! (docs/release/all-on-switches.md). A module is a set built by `scripts/build-module.py <module>`
//! (no Wine fallback) whose files sit beside the helpers (scripts/package.sh `WIN_A64`, `WIN_X86`):
//! - system32: the ARM64X front `<module>.dll` (sibling `<module>_arm64x.dll`), forwarding its aarch64
//!   view to `<module>_arm64.dll` (native aarch64 processes: msiexec, rpcss) and its ARM64EC view to
//!   `<module>_ec.dll` (x64 processes);
//! - syswow64: the i386 front `<module>.dll` (sibling `<module>_i386.dll`) and `<module>_x86.dll`
//!   (32-bit processes: Google Updater).
//!
//! Each directory is installed whole or not at all: the front goes in last and out first, so an
//! interrupted copy leaves no front the glue could load.

use crate::error::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// One module: its file name stem (the glue's LoadLibrary name without `.dll`) and its switch
/// after `VMMATE_`.
pub struct Module {
    pub name: &'static str,
    pub switch: &'static str,
    /// On while the switch is neither `1` nor `0`; otherwise opt-in with `1`.
    pub default_on: bool,
}

pub const MODULES: [Module; 5] = [
    Module {
        name: "vmmate_marta",
        switch: "MARTA",
        default_on: true,
    },
    Module {
        name: "vmmate_ndrtl",
        switch: "NDRTL",
        default_on: true,
    },
    Module {
        name: "vmmate_msiref",
        switch: "MSIREF",
        default_on: true,
    },
    Module {
        name: "vmmate_cosec",
        switch: "COSEC",
        default_on: true,
    },
    // OPT-PLAT-RT item 7: i386 FAudio's kernels (engine patch arm64ec/0082, docs/designs/faudio-native-i386.md),
    // on by default (correct means default on)
    Module {
        name: "vmmate_faudio",
        switch: "FAUDIO_NATIVE",
        default_on: true,
    },
];

/// Where the files come from: the directories of the aarch64 and i686 helpers.
pub struct Sources {
    pub a64: Option<PathBuf>,
    pub x86: Option<PathBuf>,
}

/// A system directory's files of `m`: (sibling name beside the helper, name in the environment),
/// the front last.
fn files(m: &str, sub: &str) -> Vec<(String, String)> {
    let own = |s: &str| (format!("{m}_{s}.dll"), format!("{m}_{s}.dll"));
    let (impls, front): (&[&str], &str) = if sub == "system32" {
        (&["arm64", "ec"], "arm64x")
    } else {
        (&["x86"], "i386")
    };
    let mut v: Vec<_> = impls.iter().map(|s| own(s)).collect();
    v.push((format!("{m}_{front}.dll"), format!("{m}.dll")));
    v
}

/// The names of `m`'s siblings beside the helper of `sub` (scripts/package.sh's lists).
pub fn siblings(m: &str, sub: &str) -> Vec<String> {
    files(m, sub).into_iter().map(|(s, _)| s).collect()
}

fn var(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

/// Whether the switch asks for the module (read when an environment is made or reset, and for every
/// engine process's `VMMATE_<switch>`): `1` on, `0` off, anything else the module's default.
pub fn wanted(m: &Module) -> bool {
    switch_on(var(m.switch).as_deref(), m.default_on)
}

/// A switch value against a module's default: `1` on, `0` off (both trimmed), else `default_on`.
pub fn switch_on(v: Option<&str>, default_on: bool) -> bool {
    match v.map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => default_on,
    }
}

/// The switches of the default-on modules: the controller passes each into every engine process as
/// `VMMATE_<switch>=1|0` (policy.rs child_env).
pub fn process_switches() -> impl Iterator<Item = &'static str> {
    MODULES.iter().filter(|m| m.default_on).map(|m| m.switch)
}

/// Install into (or, not wanted, remove from) the stopped environment `dir`.
pub fn install(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    copy: impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let mut out = json!({});
    for m in &MODULES {
        out[m.name] = install_as(dir, arch, native_arm64, src, m, wanted(m), &copy)?;
    }
    Ok(out)
}

pub(crate) fn install_as(
    dir: &Path,
    arch: &str,
    native_arm64: bool,
    src: &Sources,
    m: &Module,
    want: bool,
    copy: &impl Fn(&Path, &Path) -> std::io::Result<u64>,
) -> Result<Value> {
    let fits = arch == "win64" && native_arm64;
    let mut v = json!({"enabled": false});
    for (sub, from) in [("system32", &src.a64), ("syswow64", &src.x86)] {
        let target = dir.join("drive_c/windows").join(sub);
        // a missing directory, or one that is a link or not a directory, is never touched
        let Some(st) = crate::guestfs::stat_at(dir, &target)? else {
            continue;
        };
        if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
            if want && fits {
                v["refused"][sub] = json!("not a directory");
            }
            continue;
        }
        let fd = crate::guestfs::open_dir(dir, &target)?;
        let names = files(m.name, sub);
        let list: Vec<(PathBuf, &String)> = names
            .iter()
            .filter_map(|(s, t)| Some((from.as_ref()?.join(s), t)))
            .collect();
        let complete = list.len() == names.len() && list.iter().all(|(p, _)| p.is_file());
        if want && fits && complete {
            for (p, t) in &list {
                let to = target.join(t);
                copy(p, &to).map_err(|e| crate::error::Error::io_path("copy to", &to, e))?;
            }
            v[sub] = json!(names.iter().map(|(_, t)| t).collect::<Vec<_>>());
            v["enabled"] = json!(true);
        } else {
            let mut removed = vec![];
            for (_, t) in names.iter().rev() {
                let to = target.join(t);
                if crate::guestfs::stat_at(dir, &to)?.is_some() {
                    crate::guestfs::unlink_in(&fd, t, &to)?;
                    removed.push(t.clone());
                }
            }
            if !removed.is_empty() {
                v["removed"][sub] = json!(removed);
            }
            if want && fits {
                v["missing"][sub] = json!(
                    names
                        .iter()
                        .map(|(s, _)| s)
                        .filter(|s| from.as_ref().is_none_or(|d| !d.join(s).is_file()))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    if v["enabled"] == json!(false) {
        v["reason"] = json!(if !want && m.default_on {
            format!("kill switch: VMMATE_{}=0", m.switch)
        } else if !want {
            format!("opt-in: VMMATE_{}=1", m.switch)
        } else if !fits {
            "not a win64 environment of a native arm64 engine".to_string()
        } else {
            format!(
                "no {} build beside the aarch64 / i686 helpers (scripts/build-module.py {} --beside-helpers)",
                m.name, m.name
            )
        });
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-comcompat-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    fn env(root: &Path) -> PathBuf {
        let d = root.join("env");
        for sub in ["system32", "syswow64"] {
            std::fs::create_dir_all(d.join("drive_c/windows").join(sub)).unwrap();
        }
        d
    }

    /// The helpers' directories with every sibling of both modules (bytes: the sibling's name).
    fn sources(root: &Path) -> Sources {
        let (a64, x86) = (root.join("a64"), root.join("x86"));
        for (d, sub) in [(&a64, "system32"), (&x86, "syswow64")] {
            std::fs::create_dir_all(d).unwrap();
            for m in &MODULES {
                for s in siblings(m.name, sub) {
                    std::fs::write(d.join(&s), s.as_bytes()).unwrap();
                }
            }
        }
        Sources {
            a64: Some(a64),
            x86: Some(x86),
        }
    }

    fn cp(f: &Path, t: &Path) -> std::io::Result<u64> {
        std::fs::copy(f, t)
    }

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn sibling_names_match_build_module() {
        assert_eq!(
            siblings("vmmate_marta", "system32"),
            [
                "vmmate_marta_arm64.dll",
                "vmmate_marta_ec.dll",
                "vmmate_marta_arm64x.dll"
            ]
        );
        assert_eq!(
            siblings("vmmate_ndrtl", "syswow64"),
            ["vmmate_ndrtl_x86.dll", "vmmate_ndrtl_i386.dll"]
        );
        assert_eq!(
            siblings("vmmate_msiref", "system32"),
            [
                "vmmate_msiref_arm64.dll",
                "vmmate_msiref_ec.dll",
                "vmmate_msiref_arm64x.dll"
            ]
        );
        assert_eq!(
            siblings("vmmate_cosec", "system32"),
            [
                "vmmate_cosec_arm64.dll",
                "vmmate_cosec_ec.dll",
                "vmmate_cosec_arm64x.dll"
            ]
        );
        assert_eq!(
            siblings("vmmate_cosec", "syswow64"),
            ["vmmate_cosec_x86.dll", "vmmate_cosec_i386.dll"]
        );
    }

    #[test]
    fn marta_ndrtl_msiref_cosec_are_on_unless_zero() {
        let default_on = |n: &str| MODULES.iter().find(|m| m.name == n).unwrap().default_on;
        assert!(default_on("vmmate_marta"));
        assert!(default_on("vmmate_ndrtl"));
        assert!(default_on("vmmate_cosec"));
        assert!(default_on("vmmate_msiref"), "on since the all-on build");
        assert!(default_on("vmmate_faudio"), "on since 27 Nov");
        assert_eq!(
            process_switches().collect::<Vec<_>>(),
            ["MARTA", "NDRTL", "MSIREF", "COSEC", "FAUDIO_NATIVE"]
        );
        // default on: unset, empty or any other value is on; 0 (trimmed) is the kill switch
        for v in [
            None,
            Some(""),
            Some("1"),
            Some(" 1 "),
            Some("yes"),
            Some("2"),
        ] {
            assert!(switch_on(v, true), "{v:?}");
        }
        for v in [Some("0"), Some(" 0"), Some("0\n")] {
            assert!(!switch_on(v, true), "{v:?}");
        }
        // opt-in (the winclasses' INPUTPANE): only 1 (trimmed), as before
        for v in [Some("1"), Some(" 1")] {
            assert!(switch_on(v, false), "{v:?}");
        }
        for v in [None, Some(""), Some("0"), Some("yes"), Some("2")] {
            assert!(!switch_on(v, false), "{v:?}");
        }
    }

    #[test]
    fn a_default_on_module_installs_with_its_switch_unset_and_leaves_with_zero() {
        let root = tmp("defon");
        let d = env(&root);
        let src = sources(&root);
        let s32 = d.join("drive_c/windows/system32");
        for m in MODULES.iter().filter(|m| m.default_on) {
            let v = install_as(
                &d,
                "win64",
                true,
                &src,
                m,
                switch_on(None, m.default_on),
                &cp,
            )
            .unwrap();
            assert_eq!(v["enabled"], true, "{}: {v}", m.name);
            assert!(s32.join(format!("{}.dll", m.name)).is_file(), "{}", m.name);
            let v = install_as(
                &d,
                "win64",
                true,
                &src,
                m,
                switch_on(Some("0"), m.default_on),
                &cp,
            )
            .unwrap();
            assert_eq!(v["enabled"], false, "{}: {v}", m.name);
            assert_eq!(v["reason"], format!("kill switch: VMMATE_{}=0", m.switch));
        }
        assert!(
            names(&s32).is_empty(),
            "the kill switch takes ours out again"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cosec_follows_its_own_switch_into_both_system_directories() {
        let root = tmp("cosec");
        let d = env(&root);
        let src = sources(&root);
        let (s32, wow) = (
            d.join("drive_c/windows/system32"),
            d.join("drive_c/windows/syswow64"),
        );
        std::fs::write(s32.join("combase.dll"), b"wine").unwrap();
        std::fs::write(wow.join("combase.dll"), b"wine").unwrap();
        let m = MODULES.iter().find(|m| m.name == "vmmate_cosec").unwrap();
        assert_eq!((m.name, m.switch), ("vmmate_cosec", "COSEC"));
        // the kill switch (VMMATE_COSEC=0): nothing changes
        let v = install_as(&d, "win64", true, &src, m, false, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(v["reason"], "kill switch: VMMATE_COSEC=0");
        assert_eq!(names(&s32), ["combase.dll"]);
        assert_eq!(names(&wow), ["combase.dll"]);
        // on: the fronts under the glue's name, the 32-bit one for MicrosoftEdgeUpdate.exe
        let v = install_as(&d, "win64", true, &src, m, true, &cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(
            names(&s32),
            [
                "combase.dll",
                "vmmate_cosec.dll",
                "vmmate_cosec_arm64.dll",
                "vmmate_cosec_ec.dll"
            ]
        );
        assert_eq!(
            std::fs::read(s32.join("vmmate_cosec.dll")).unwrap(),
            b"vmmate_cosec_arm64x.dll"
        );
        assert_eq!(
            names(&wow),
            ["combase.dll", "vmmate_cosec.dll", "vmmate_cosec_x86.dll"]
        );
        assert_eq!(
            std::fs::read(wow.join("vmmate_cosec.dll")).unwrap(),
            b"vmmate_cosec_i386.dll"
        );
        // the CO1 modules keep their own switches
        for other in &MODULES[..2] {
            install_as(&d, "win64", true, &src, other, false, &cp).unwrap();
        }
        assert!(s32.join("vmmate_cosec.dll").is_file());
        // reset without the switch: only our files go, fronts first
        let v = install_as(&d, "win64", true, &src, m, false, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(
            v["removed"]["system32"][0], "vmmate_cosec.dll",
            "front first: {v}"
        );
        assert_eq!(
            v["removed"]["syswow64"][0], "vmmate_cosec.dll",
            "front first: {v}"
        );
        assert_eq!(names(&s32), ["combase.dll"]);
        assert_eq!(names(&wow), ["combase.dll"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn msiref_follows_its_own_switch() {
        let root = tmp("msiref");
        let d = env(&root);
        let src = sources(&root);
        let m = MODULES.iter().find(|m| m.name == "vmmate_msiref").unwrap();
        let v = install_as(&d, "win64", true, &src, m, false, &cp).unwrap();
        assert_eq!(v["reason"], "kill switch: VMMATE_MSIREF=0");
        let v = install_as(&d, "win64", true, &src, m, true, &cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(
            names(&d.join("drive_c/windows/system32")),
            [
                "vmmate_msiref.dll",
                "vmmate_msiref_arm64.dll",
                "vmmate_msiref_ec.dll"
            ]
        );
        assert_eq!(
            names(&d.join("drive_c/windows/syswow64")),
            ["vmmate_msiref.dll", "vmmate_msiref_x86.dll"]
        );
        install_as(&d, "win64", true, &src, m, false, &cp).unwrap();
        assert!(names(&d.join("drive_c/windows/system32")).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn opt_in_installs_fronts_under_the_glue_names_then_off_removes_ours() {
        let root = tmp("inst");
        let d = env(&root);
        let src = sources(&root);
        let (s32, wow) = (
            d.join("drive_c/windows/system32"),
            d.join("drive_c/windows/syswow64"),
        );
        std::fs::write(s32.join("advapi32.dll"), b"wine").unwrap();
        // the kill switch (VMMATE_MARTA=0): nothing changes
        let v = install_as(&d, "win64", true, &src, &MODULES[0], false, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(v["reason"], "kill switch: VMMATE_MARTA=0");
        assert_eq!(names(&s32), ["advapi32.dll"]);
        assert!(names(&wow).is_empty());
        // on
        let v = install_as(&d, "win64", true, &src, &MODULES[0], true, &cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert_eq!(
            names(&s32),
            [
                "advapi32.dll",
                "vmmate_marta.dll",
                "vmmate_marta_arm64.dll",
                "vmmate_marta_ec.dll"
            ]
        );
        assert_eq!(
            std::fs::read(s32.join("vmmate_marta.dll")).unwrap(),
            b"vmmate_marta_arm64x.dll"
        );
        assert_eq!(names(&wow), ["vmmate_marta.dll", "vmmate_marta_x86.dll"]);
        assert_eq!(
            std::fs::read(wow.join("vmmate_marta.dll")).unwrap(),
            b"vmmate_marta_i386.dll"
        );
        // the other module follows its own switch
        let v = install_as(&d, "win64", true, &src, &MODULES[1], false, &cp).unwrap();
        assert_eq!(v["reason"], "kill switch: VMMATE_NDRTL=0");
        assert!(!s32.join("vmmate_ndrtl.dll").exists());
        // off again: only our files go
        let v = install_as(&d, "win64", true, &src, &MODULES[0], false, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert_eq!(
            v["removed"]["system32"][0], "vmmate_marta.dll",
            "front first: {v}"
        );
        assert_eq!(names(&s32), ["advapi32.dll"]);
        assert!(names(&wow).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn incomplete_build_or_wrong_engine_installs_nothing() {
        let root = tmp("partial");
        let d = env(&root);
        let src = sources(&root);
        let s32 = d.join("drive_c/windows/system32");
        let m = &MODULES[1];
        for (arch, native) in [("win64", false), ("win32", true)] {
            let v = install_as(&d, arch, native, &src, m, true, &cp).unwrap();
            assert_eq!(v["enabled"], false, "{v}");
            assert_eq!(
                v["reason"],
                "not a win64 environment of a native arm64 engine"
            );
            assert!(names(&s32).is_empty());
        }
        // a stale install of ours goes when the system32 build is incomplete; syswow64 still installs
        install_as(&d, "win64", true, &src, m, true, &cp).unwrap();
        std::fs::remove_file(src.a64.as_ref().unwrap().join("vmmate_ndrtl_ec.dll")).unwrap();
        let v = install_as(&d, "win64", true, &src, m, true, &cp).unwrap();
        assert_eq!(v["enabled"], true, "{v}");
        assert!(names(&s32).is_empty(), "{v}");
        assert_eq!(v["missing"]["system32"], json!(["vmmate_ndrtl_ec.dll"]));
        assert_eq!(v["syswow64"][1], "vmmate_ndrtl.dll");
        let none = Sources {
            a64: None,
            x86: None,
        };
        let v = install_as(&d, "win64", true, &none, m, true, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        assert!(v["reason"].as_str().unwrap().contains("--beside-helpers"));
        assert!(names(&d.join("drive_c/windows/syswow64")).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_linked_system_directory_is_left_alone() {
        let root = tmp("link");
        let d = root.join("env");
        std::fs::create_dir_all(d.join("drive_c/windows")).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, d.join("drive_c/windows/system32")).unwrap();
        let src = sources(&root);
        std::fs::write(outside.join("vmmate_marta.dll"), b"not ours to remove").unwrap();
        let v = install_as(&d, "win64", true, &src, &MODULES[0], false, &cp).unwrap();
        assert_eq!(v["enabled"], false, "{v}");
        let v = install_as(&d, "win64", true, &src, &MODULES[0], true, &cp).unwrap();
        assert_eq!(v["refused"]["system32"], "not a directory", "{v}");
        assert_eq!(names(&outside), ["vmmate_marta.dll"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

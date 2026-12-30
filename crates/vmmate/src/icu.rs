//! Windows-named ICU libraries (`icuuc.dll`, `icuin.dll`, `icu.dll`) for 64-bit prefixes.
//!
//! Copies the official ICU 78.3 Windows DLLs and VMMate's Windows-named forwarders from the
//! ICU store into `drive_c/windows/system32` without replacing any existing files or following
//! symlinks.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Files installed in write order: ICU's own libraries first, Windows-named forwarders last,
/// so an interrupted copy is completed on the next run.
pub const SET: [&str; 6] = [
    "icudt78.dll",
    "icuuc78.dll",
    "icuin78.dll",
    "icuuc.dll",
    "icuin.dll",
    "icu.dll",
];

/// The three Windows-named forwarder DLLs (last three entries of [`SET`]).
const FORWARDERS: [&str; 3] = ["icuuc.dll", "icuin.dll", "icu.dll"];

/// Environment switch selecting a store directory or disabling ICU (`0` or `off`).
pub const SWITCH: &str = "VMMATE_ICU";

/// Store directory below vmmate's home (`scripts/fetch-icu.py` populates it).
pub const HOME_STORE: &str = "icu/78.3";

/// Locate a complete ICU store from `VMMATE_ICU`, the app bundle (`Contents/Resources/icu`),
/// or `<home>/icu/78.3`.
pub fn store(home: &Path) -> Option<PathBuf> {
    let switch = std::env::var_os(SWITCH);
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::canonicalize(e).ok())
        .and_then(|e| e.parent().map(|d| d.join("../Resources/icu")));
    store_from(switch.as_deref(), bundled, home)
}

fn store_from(switch: Option<&OsStr>, bundled: Option<PathBuf>, home: &Path) -> Option<PathBuf> {
    let has_all = |dir: &Path| SET.iter().all(|f| dir.join(f).is_file());
    if let Some(v) = switch {
        if let Some(s) = v.to_str() {
            let trimmed = s.trim();
            if trimmed == "0" || trimmed.eq_ignore_ascii_case("off") {
                return None;
            }
            if !trimmed.is_empty() {
                let p = PathBuf::from(v);
                return has_all(&p).then_some(p);
            }
        } else if !v.is_empty() {
            let p = PathBuf::from(v);
            return has_all(&p).then_some(p);
        }
    }
    bundled
        .into_iter()
        .chain(std::iter::once(home.join(HOME_STORE)))
        .find(|p| has_all(p))
}

/// Ensure the six ICU DLLs exist in a 64-bit prefix's `drive_c/windows/system32`.
/// Existing entries are never replaced. Never fails; errors are reported in the returned JSON.
pub fn apply(prefix: &Path, store: Option<&Path>) -> Value {
    let Some(store) = store else {
        return json!({"skipped": "no ICU store (scripts/fetch-icu.py)"});
    };
    if crate::runtime::prefix_arch(prefix) != "win64" {
        return json!({"skipped": "not a 64-bit prefix"});
    }
    let sys32 = prefix.join("drive_c/windows/system32");
    let mut forwarder_present = [false; FORWARDERS.len()];
    for (i, name) in FORWARDERS.iter().enumerate() {
        match crate::guestfs::stat_at(prefix, &sys32.join(name)) {
            Ok(Some(_)) => forwarder_present[i] = true,
            Ok(None) => {}
            Err(e) => return json!({"skipped": e.to_string()}),
        }
    }
    if forwarder_present.iter().all(|&p| p) {
        return json!({"present": true});
    }
    let fwd_start = SET.len() - FORWARDERS.len();
    let mut copied = 0usize;
    for (i, name) in SET.iter().enumerate() {
        let dest = sys32.join(name);
        let present = if i >= fwd_start {
            forwarder_present[i - fwd_start]
        } else {
            match crate::guestfs::stat_at(prefix, &dest) {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(e) => return json!({"copied": copied, "failed": e.to_string()}),
            }
        };
        if present {
            continue;
        }
        if let Err(e) = crate::guestfs::copy_into(prefix, &store.join(name), &dest, 0o644) {
            return json!({"copied": copied, "failed": e.to_string()});
        }
        copied += 1;
    }
    json!({"copied": copied})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn tmp(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("vmm-icu-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&r).unwrap();
        std::fs::canonicalize(&r).unwrap()
    }

    fn fill_store(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        for name in SET {
            std::fs::write(dir.join(name), format!("store:{name}")).unwrap();
        }
    }

    fn make_prefix(dir: &Path, arch: &str, with_sys32: bool) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("system.reg"),
            format!("WINE REGISTRY Version 2\n#arch={arch}\n"),
        )
        .unwrap();
        if with_sys32 {
            std::fs::create_dir_all(dir.join("drive_c/windows/system32")).unwrap();
        }
    }

    #[test]
    fn empty_win64_prefix_gets_six_files_and_second_apply_is_present() {
        let base = tmp("empty");
        let (prefix, store_dir) = (base.join("p"), base.join("s"));
        make_prefix(&prefix, "win64", true);
        fill_store(&store_dir);

        let r = apply(&prefix, Some(&store_dir));
        assert_eq!(r["copied"].as_u64(), Some(6), "{r}");
        assert!(r.get("failed").is_none(), "{r}");
        let sys32 = prefix.join("drive_c/windows/system32");
        for name in SET {
            let p = sys32.join(name);
            assert_eq!(
                std::fs::read(&p).unwrap(),
                format!("store:{name}").as_bytes()
            );
            assert_eq!(
                std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        // Mutate store bytes; a second apply sees all forwarders present and copies nothing.
        std::fs::write(store_dir.join("icu.dll"), b"changed").unwrap();
        let r = apply(&prefix, Some(&store_dir));
        assert_eq!(r["present"].as_bool(), Some(true), "{r}");
        assert!(r.get("copied").is_none(), "{r}");
        assert_eq!(
            std::fs::read(sys32.join("icu.dll")).unwrap(),
            b"store:icu.dll"
        );

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn existing_icuuc_is_kept_and_other_five_copied() {
        let base = tmp("keep");
        let (prefix, store_dir) = (base.join("p"), base.join("s"));
        make_prefix(&prefix, "win64", true);
        fill_store(&store_dir);
        let sys32 = prefix.join("drive_c/windows/system32");
        std::fs::write(sys32.join("icuuc.dll"), b"custom-icuuc").unwrap();

        let r = apply(&prefix, Some(&store_dir));
        assert_eq!(r["copied"].as_u64(), Some(5), "{r}");
        assert!(r.get("failed").is_none(), "{r}");
        assert_eq!(
            std::fs::read(sys32.join("icuuc.dll")).unwrap(),
            b"custom-icuuc"
        );
        for name in SET {
            if name != "icuuc.dll" {
                assert_eq!(
                    std::fs::read(sys32.join(name)).unwrap(),
                    format!("store:{name}").as_bytes()
                );
            }
        }

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn interrupted_copy_completes_only_the_three_forwarders() {
        let base = tmp("interrupted");
        let (prefix, store_dir) = (base.join("p"), base.join("s"));
        make_prefix(&prefix, "win64", true);
        fill_store(&store_dir);
        let sys32 = prefix.join("drive_c/windows/system32");
        for name in &SET[..3] {
            std::fs::write(sys32.join(name), format!("prior:{name}")).unwrap();
        }

        let r = apply(&prefix, Some(&store_dir));
        assert_eq!(r["copied"].as_u64(), Some(3), "{r}");
        assert!(r.get("failed").is_none(), "{r}");
        for name in &SET[..3] {
            assert_eq!(
                std::fs::read(sys32.join(name)).unwrap(),
                format!("prior:{name}").as_bytes()
            );
        }
        for name in FORWARDERS {
            assert_eq!(
                std::fs::read(sys32.join(name)).unwrap(),
                format!("store:{name}").as_bytes()
            );
        }

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn directory_entry_is_left_alone_and_missing_system32_stops_with_failed() {
        let base = tmp("stop");
        let store_dir = base.join("s");
        fill_store(&store_dir);

        // A directory at icudt78.dll's name counts as present and is untouched.
        let p_dir = base.join("p-dir");
        make_prefix(&p_dir, "win64", true);
        let icudt_dir = p_dir.join("drive_c/windows/system32/icudt78.dll");
        std::fs::create_dir(&icudt_dir).unwrap();
        let r = apply(&p_dir, Some(&store_dir));
        assert_eq!(r["copied"].as_u64(), Some(5), "{r}");
        assert!(r.get("failed").is_none(), "{r}");
        assert!(icudt_dir.is_dir());

        // Missing drive_c/windows/system32 is not created; copy stops with failed and copied 0.
        let p_miss = base.join("p-miss");
        make_prefix(&p_miss, "win64", false);
        let r = apply(&p_miss, Some(&store_dir));
        assert_eq!(r["copied"].as_u64(), Some(0), "{r}");
        assert!(r["failed"].is_string(), "{r}");
        assert!(!p_miss.join("drive_c/windows/system32").exists());

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn symlinked_system32_writes_nothing_outside_prefix() {
        let base = tmp("symlink");
        let (prefix, store_dir, outside) = (base.join("p"), base.join("s"), base.join("outside"));
        make_prefix(&prefix, "win64", false);
        fill_store(&store_dir);
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(prefix.join("drive_c/windows")).unwrap();
        std::os::unix::fs::symlink(&outside, prefix.join("drive_c/windows/system32")).unwrap();

        let r = apply(&prefix, Some(&store_dir));
        assert!(r["skipped"].is_string(), "{r}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn win32_prefix_and_missing_store_are_skipped() {
        let base = tmp("win32");
        let (prefix, store_dir) = (base.join("p"), base.join("s"));
        make_prefix(&prefix, "win32", true);
        fill_store(&store_dir);

        let r = apply(&prefix, Some(&store_dir));
        assert_eq!(r["skipped"].as_str(), Some("not a 64-bit prefix"), "{r}");
        assert_eq!(
            std::fs::read_dir(prefix.join("drive_c/windows/system32"))
                .unwrap()
                .count(),
            0
        );

        let r = apply(&prefix, None);
        assert!(r["skipped"].is_string(), "{r}");

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn store_from_honors_switch_bundled_and_home_precedence() {
        let base = tmp("store");
        let home = base.join("home");
        let home_store = home.join(HOME_STORE);
        let bundled = base.join("bundled");
        let custom = base.join("custom");
        let partial = base.join("partial");
        fill_store(&home_store);
        fill_store(&bundled);
        fill_store(&custom);
        std::fs::create_dir_all(&partial).unwrap();
        for name in &SET[..5] {
            std::fs::write(partial.join(name), b"x").unwrap();
        }

        // "0" and "Off" (any case, trimmed) disable even with full bundled and home stores.
        assert_eq!(
            store_from(Some(OsStr::new("0")), Some(bundled.clone()), &home),
            None
        );
        assert_eq!(
            store_from(Some(OsStr::new(" Off ")), Some(bundled.clone()), &home),
            None
        );

        // Explicit path wins over bundled and is used alone (None when incomplete).
        assert_eq!(
            store_from(Some(custom.as_os_str()), Some(bundled.clone()), &home),
            Some(custom.clone())
        );
        assert_eq!(
            store_from(Some(partial.as_os_str()), Some(bundled.clone()), &home),
            None
        );

        // Unset or empty: bundled before home; incomplete bundled falls back to home.
        assert_eq!(
            store_from(None, Some(bundled.clone()), &home),
            Some(bundled.clone())
        );
        assert_eq!(
            store_from(Some(OsStr::new("  ")), Some(bundled.clone()), &home),
            Some(bundled.clone())
        );
        assert_eq!(
            store_from(None, Some(partial.clone()), &home),
            Some(home_store.clone())
        );
        assert_eq!(store_from(None, None, &home), Some(home_store));

        std::fs::remove_dir_all(&base).unwrap();
    }
}

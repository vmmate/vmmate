use super::*;
use std::ffi::OsString;

#[test]
fn product_var_prefix_matching() {
    assert!(is_product_var("VMMATE_X86_TSO", "X86_"));
    assert!(is_product_var("VMMATE_X86_STATS", "X86_"));
    assert!(!is_product_var("VMMATE_GPU", "X86_"));
    assert!(!is_product_var("HOME", "X86_"));
    assert!(!is_product_var("VMM_PKG_OUT", "PKG_"));
}

/// A fresh temp folder standing in for the user's home.
struct TempHome(PathBuf);
impl TempHome {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "vmmate-brand-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        // Real path (macOS /var -> /private/var), as canonicalize returns.
        TempHome(std::fs::canonicalize(&p).unwrap())
    }
}
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn home_resolution() {
    let h = TempHome::new("resolve");
    let home = h.0.join(".vmmate");
    // A new install: ~/.vmmate.
    assert_eq!(data_root(&h.0), home);
    assert_eq!(resolve_home(None, &h.0), home);
    // An override always wins.
    assert_eq!(
        resolve_home(Some("/x/y".into()), &h.0),
        PathBuf::from("/x/y")
    );
    // Symlinks at ~/.vmmate or in the override are resolved to their real path.
    let target = h.0.join("real-data");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &home).unwrap();
    assert_eq!(data_root(&h.0), target);
    assert_eq!(resolve_home(Some(home.clone()), &h.0), target);
    // A link higher up, and a folder that isn't there yet.
    std::fs::create_dir(target.join("cache")).unwrap();
    for sub in ["cache", "cache/new/home"] {
        assert_eq!(resolve_home(Some(home.join(sub)), &h.0), target.join(sub));
    }
}

#[test]
fn a_release_build_refuses_a_development_account() {
    let h = TempHome::new("devacct");
    let home = h.0.join(".vmmate");
    assert!(!refuses_for(&h.0, true));
    std::fs::create_dir(&home).unwrap();
    assert!(!refuses_for(&h.0, true));
    std::fs::create_dir(home.join("work")).unwrap();
    assert!(is_development_home(&home));
    assert!(refuses_for(&h.0, true));
    assert!(!refuses_for(&h.0, false));
    std::fs::remove_dir(home.join("work")).unwrap();
    std::fs::create_dir_all(home.join("engines/wine-arm64x-wow-ref1")).unwrap();
    assert!(is_development_home(&home));
    assert!(refuses_for(&h.0, true));
    // Also refuses when ~/.vmmate is a symlink pointing to a development folder.
    let real_dev = h.0.join("dev-store");
    std::fs::rename(&home, &real_dev).unwrap();
    std::os::unix::fs::symlink(&real_dev, &home).unwrap();
    assert!(refuses_for(&h.0, true));
    assert!(!refuses_for(&h.0, false));
    std::fs::remove_dir_all(real_dev.join("engines")).unwrap();
    assert!(!refuses_for(&h.0, true));
}

#[test]
fn no_build_starts_beside_unlinked_development_data() {
    let h = TempHome::new("unlinked");
    let home = h.0.join(".vmmate");
    assert_eq!(release_refusal(&h.0), None);
    let data = h.0.join(".older");
    std::fs::create_dir_all(data.join("bases")).unwrap();
    assert_eq!(unlinked_home(&h.0), None);
    std::fs::create_dir_all(data.join("engines/wine-arm64x-wow-ref1")).unwrap();
    // No link, a link to nothing, and a separate folder: refused, and nothing is created.
    assert_eq!(release_refusal(&h.0), Some(UNLINKED_HOME));
    assert!(std::fs::symlink_metadata(&home).is_err());
    std::os::unix::fs::symlink(".gone", &home).unwrap();
    assert_eq!(release_refusal(&h.0), Some(UNLINKED_HOME));
    std::fs::remove_file(&home).unwrap();
    std::fs::create_dir(&home).unwrap();
    assert_eq!(release_refusal(&h.0), Some(UNLINKED_HOME));
    std::fs::remove_dir(&home).unwrap();
    // Linked: both names are the same data.
    std::os::unix::fs::symlink(".older", &home).unwrap();
    assert_eq!(unlinked_home(&h.0), None);
    assert_eq!(data_root(&h.0), data);
    assert!(refuses_for(&h.0, true));
}

#[test]
fn var_os_in_reads_given_lookup() {
    let table = |pairs: Vec<(String, &'static str)>| {
        move |n: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| OsString::from(v))
        }
    };
    let one = Some(OsString::from("1"));
    for name in [
        "VMMATE_GPU_PASS_TIMES",
        "VMMATE_GPU_STATS",
        "VMMATE_BOUNDARY_STATS",
        "VMMATE_GPU_PASSES",
    ] {
        assert_eq!(var_os_in(name, table(vec![(name.into(), "1")])), one);
    }
    let other = table(vec![("VMMATE_WINEPREFIX".into(), "x")]);
    assert_eq!(var_os_in("WINEPREFIX", other), None);
}

#[test]
fn var_reads_the_process_environment() {
    let name = "VMMATE_BRANDTEST_PT2_SWITCH";
    // SAFETY: name no other test reads or writes; this test is its only user.
    unsafe {
        std::env::remove_var(name);
        std::env::set_var(name, "1");
    }
    assert_eq!(var(name).as_deref(), Ok("1"));
    // SAFETY: as above.
    unsafe { std::env::set_var(name, "2") };
    assert_eq!(var(name).as_deref(), Ok("2"));
    // SAFETY: as above.
    unsafe { std::env::remove_var(name) };
    assert_eq!(var(name), Err(std::env::VarError::NotPresent));
}

#[test]
fn same_launchers_dir_takes_both_spellings_of_one_folder() {
    let same = |a: &str, b: &str| same_launchers_dir(Path::new(a), Path::new(b));
    assert!(same("/U/p/Applications/vmmate", "/U/p/Applications/VMMate"));
    assert!(same("/U/p/Applications/VMMate", "/U/p/Applications/vmmate"));
    assert!(same("/U/p/Applications/vmmate", "/U/p/Applications/vmmate"));
    assert!(!same(
        "/U/p/Applications/vmmate",
        "/U/q/Applications/VMMate"
    ));
    assert!(!same(
        "/U/p/Applications/VMMATE",
        "/U/p/Applications/VMMate"
    ));
    assert!(!same("/U/p/Applications/Other", "/U/p/Applications/VMMate"));
}

#[test]
fn launchers_dir_preserves_existing_lowercase_otherwise_uses_display_name() {
    let h = TempHome::new("launchers");
    let apps = h.0.join("Applications");
    // No ~/Applications folder yet -> VMMate.
    assert_eq!(launchers_dir(&h.0), apps.join("VMMate"));
    // Empty ~/Applications -> VMMate.
    std::fs::create_dir(&apps).unwrap();
    assert_eq!(launchers_dir(&h.0), apps.join("VMMate"));
    // Existing lowercase vmmate -> vmmate.
    std::fs::create_dir(apps.join("vmmate")).unwrap();
    assert_eq!(launchers_dir(&h.0), apps.join("vmmate"));
    // Existing VMMate (exact case) -> VMMate.
    std::fs::remove_dir(apps.join("vmmate")).unwrap();
    std::fs::create_dir(apps.join("VMMate")).unwrap();
    assert_eq!(launchers_dir(&h.0), apps.join("VMMate"));
}

#[test]
fn asking_for_the_home_never_creates_it() {
    let h = TempHome::new("nocreate");
    let home = h.0.join(HOME_DIR);
    assert_eq!(resolve_home(None, &h.0), home);
    assert!(!home.exists());
    // A link whose folder is gone (a disk that is not connected): no empty home appears.
    std::os::unix::fs::symlink("gone", &home).unwrap();
    assert_eq!(resolve_home(None, &h.0), home);
    assert!(std::fs::create_dir_all(home.join("bases")).is_err());
    assert!(!h.0.join("gone").exists());
}

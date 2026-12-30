use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct T(PathBuf);
impl T {
    fn new(tag: &str) -> T {
        let p = std::env::temp_dir().join(format!(
            "fscopy-folder-{tag}-{}-{}",
            std::process::id(),
            crate::nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        T(std::fs::canonicalize(p).unwrap())
    }
}
impl Drop for T {
    fn drop(&mut self) {
        let _ = crate::remove_tree(&self.0);
    }
}

fn never() -> bool {
    false
}

#[test]
fn too_wide_checks_every_category() {
    let t = T::new("wide");
    let user = t.0.join("Home");
    let vm_box = t.0.join("Box");
    let vm = vm_box.join(".vmmate");
    let vm_sub = vm.join("envs/e1");
    let app_ok = user.join("Games/MyApp");
    let dl_app = user.join("Downloads/MyApp");
    let lib_app = user.join("Library/Application Support/SomeApp");
    let icloud = user.join("Library/Mobile Documents/com~apple~CloudDocs");
    let icloud_dl = icloud.join("Downloads");
    let icloud_app = icloud.join("MyApp");
    let icloud_desk_app = icloud.join("Desktop/MyApp");
    let cs_root = user.join("Library/CloudStorage/Dropbox");
    let cs_docs = cs_root.join("Documents");
    let cs_app = cs_root.join("MyApp");
    let cs_docs_app = cs_docs.join("MyApp");

    for d in [
        &user,
        &vm_sub,
        &app_ok,
        &dl_app,
        &lib_app,
        &icloud_dl,
        &icloud_app,
        &icloud_desk_app,
        &cs_docs,
        &cs_app,
        &cs_docs_app,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    for sub in [
        "Desktop",
        "Documents",
        "Downloads",
        "Movies",
        "Music",
        "Pictures",
        "Public",
        "Applications",
        "Library",
    ] {
        std::fs::create_dir_all(user.join(sub)).unwrap();
    }

    let vms = vec![vm.clone()];

    // System roots that exist on Unix hosts.
    assert!(too_wide(Path::new("/"), &user, &vms));
    for sys in ["/usr", "/bin", "/etc"] {
        if let Ok(c) = std::fs::canonicalize(sys) {
            assert!(too_wide(&c, &user, &vms), "{sys}");
        }
    }
    #[cfg(target_vendor = "apple")]
    for sys in [
        "/System",
        "/System/Library",
        "/Library/Fonts",
        "/usr/local",
        "/private/etc/ssh",
        "/private/var/db",
        "/Applications",
        "/Users",
        "/private/tmp",
    ] {
        if let Ok(c) = std::fs::canonicalize(sys) {
            assert!(too_wide(&c, &user, &vms), "{sys}");
        }
    }

    // Another account's folders, and a home whose spelling doesn't match.
    #[cfg(target_vendor = "apple")]
    if let Ok(shared) = std::fs::canonicalize("/Users/Shared") {
        assert!(too_wide(&shared, &user, &vms));
        let me = PathBuf::from("/Users").join("nobody-here");
        for e in std::fs::read_dir("/Users").unwrap().flatten() {
            if e.file_name() != "Shared" && e.path().is_dir() {
                assert!(too_wide(&e.path(), &me, &vms), "{:?}", e.path());
            }
        }
    }

    // User home and a folder above user home.
    assert!(too_wide(&user, &user, &vms));
    assert!(too_wide(&t.0, &user, &vms));

    // Named folders directly under user home (including upper/lower case of user).
    let user_upper = PathBuf::from(user.to_string_lossy().to_ascii_uppercase());
    for sub in [
        "Desktop",
        "Documents",
        "Downloads",
        "Movies",
        "Music",
        "Pictures",
        "Public",
        "Applications",
        "Library",
    ] {
        let p = user.join(sub);
        assert!(too_wide(&p, &user, &vms), "{sub}");
        assert!(too_wide(&p, &user_upper, &vms), "{sub} vs upper user");
    }

    // Library rules: Library/Application Support refused, cloud roots and their Desktop/Documents/
    // Downloads refused, folders below cloud roots allowed.
    assert!(too_wide(&lib_app, &user, &vms));
    assert!(too_wide(&icloud, &user, &vms));
    assert!(too_wide(&icloud_dl, &user, &vms));
    assert!(!too_wide(&icloud_app, &user, &vms));
    assert!(!too_wide(&icloud_desk_app, &user, &vms));
    assert!(too_wide(&cs_root, &user, &vms));
    assert!(too_wide(&cs_docs, &user, &vms));
    assert!(!too_wide(&cs_app, &user, &vms));
    assert!(!too_wide(&cs_docs_app, &user, &vms));

    // VMMate data home in both directions: equal, inside, and containing.
    assert!(too_wide(&vm, &user, &vms));
    assert!(too_wide(&vm_sub, &user, &vms));
    assert!(too_wide(&vm_box, &user, &vms));

    // Allowed folders: a normal program folder and a folder below Downloads.
    assert!(!too_wide(&app_ok, &user, &vms));
    assert!(!too_wide(&dl_app, &user, &vms));

    // Missing path (cannot be stat'ed) is refused.
    assert!(too_wide(&user.join("DoesNotExist"), &user, &vms));
}

#[test]
fn links_and_fifo_are_skipped_and_never_followed() {
    let t = T::new("links");
    let outside = t.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret.txt"), b"secret").unwrap();

    let app = t.0.join("MyApp");
    std::fs::create_dir_all(app.join("data")).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ app").unwrap();
    std::fs::write(app.join("data/cfg.ini"), b"k=v").unwrap();
    // Silent skips must not appear in `skipped` or file count.
    std::fs::write(app.join(".DS_Store"), b"ds").unwrap();
    std::fs::write(app.join("._app.exe"), b"rf").unwrap();
    std::fs::write(app.join("Icon\r"), b"ic").unwrap();

    // Symlink to outside file, symlink to inside file, symlink to outside folder, and FIFO.
    std::os::unix::fs::symlink(outside.join("secret.txt"), app.join("out.lnk")).unwrap();
    std::os::unix::fs::symlink(app.join("data/cfg.ini"), app.join("in.lnk")).unwrap();
    std::os::unix::fs::symlink(&outside, app.join("dir_link")).unwrap();
    let fifo = app.join("pipe");
    let cfifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: cfifo is NUL-terminated.
    let rc = unsafe { libc::mkfifo(cfifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0);

    let got = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();
    assert!(got.needs);
    assert_eq!(got.files, 2);
    assert_eq!(got.bytes, 9);
    assert_eq!(got.skipped_n, 4);
    assert_eq!(got.skipped, vec!["dir_link", "in.lnk", "out.lnk", "pipe"]);

    let dst = t.0.join("copied");
    assert!(copy_folder(&app, &dst, &got, &LIMITS, 0, &never).unwrap());
    assert!(dst.join("app.exe").is_file());
    assert!(dst.join("data/cfg.ini").is_file());
    for absent in [
        "out.lnk",
        "in.lnk",
        "dir_link",
        "pipe",
        ".DS_Store",
        "._app.exe",
        "Icon\r",
    ] {
        assert!(
            std::fs::symlink_metadata(dst.join(absent)).is_err(),
            "{absent}"
        );
    }
}

#[test]
fn limits_refuse_too_many_files_too_large_and_too_deep() {
    let t = T::new("limits");
    let app = t.0.join("App");
    std::fs::create_dir_all(app.join("a/b/c")).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("a/1.dat"), b"12345").unwrap();
    std::fs::write(app.join("a/b/c/2.dat"), b"67890").unwrap();

    let lim_files = Limits {
        files: 2,
        bytes: 1024,
        depth: 10,
    };
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &lim_files, &never),
        Err(Refusal::TooManyFiles)
    );

    let lim_bytes = Limits {
        files: 10,
        bytes: 10,
        depth: 10,
    };
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &lim_bytes, &never),
        Err(Refusal::TooLarge)
    );

    let lim_depth = Limits {
        files: 10,
        bytes: 1024,
        depth: 2,
    };
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &lim_depth, &never),
        Err(Refusal::TooDeep)
    );

    // three files and three folders
    let ok_lim = Limits {
        files: 6,
        bytes: 12,
        depth: 3,
    };
    let got = look(&app, OsStr::new("app.exe"), &ok_lim, &never)
        .unwrap()
        .unwrap();
    assert_eq!((got.files, got.folders), (3, 3));
    assert_eq!(got.bytes, 12);
    let one_less = Limits { files: 5, ..ok_lim };
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &one_less, &never),
        Err(Refusal::TooManyFiles)
    );
}

#[test]
fn needs_false_for_readme_or_unrelated_exes_and_does_not_walk() {
    let t = T::new("needs");

    // Readme-only folder.
    let ro = t.0.join("ReadmeOnly");
    std::fs::create_dir(&ro).unwrap();
    std::fs::write(ro.join("putty.exe"), b"MZ").unwrap();
    std::fs::write(ro.join("README.txt"), b"hi").unwrap();
    std::fs::write(ro.join("manual.PDF"), b"pdf").unwrap();
    std::fs::write(ro.join(".hidden"), b"dot").unwrap();
    std::fs::write(ro.join("Thumbs.db"), b"db").unwrap();
    let got = look(&ro, OsStr::new("putty.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();
    assert!(!got.needs);

    // Folder of unrelated .exe and archive files, plus a bad Windows name on an unrelated .txt
    // file and a tight file limit: returns needs=false immediately without walking/refusing.
    let exes = t.0.join("ManyExes");
    std::fs::create_dir(&exes).unwrap();
    std::fs::write(exes.join("putty.exe"), b"MZ").unwrap();
    std::fs::write(exes.join("other.exe"), b"MZ").unwrap();
    std::fs::write(exes.join("setup.msi"), b"msi").unwrap();
    std::fs::write(exes.join("bundle.zip"), b"pk").unwrap();
    std::fs::write(exes.join("CON.txt"), b"bad name").unwrap();
    let tight = Limits {
        files: 1,
        bytes: 1,
        depth: 0,
    };
    let got = look(&exes, OsStr::new("putty.exe"), &tight, &never)
        .unwrap()
        .unwrap();
    assert!(!got.needs);
    assert!(!got.own);
}

#[test]
fn only_a_dll_beside_the_program_makes_the_folder_its_own() {
    let t = T::new("own");
    let work = t.0.join("Work");
    std::fs::create_dir_all(work.join("Photos")).unwrap();
    std::fs::write(work.join("tool.exe"), b"MZ").unwrap();
    std::fs::write(work.join("Contract.docx"), b"text").unwrap();
    let l = look(&work, OsStr::new("tool.exe"), &LIMITS, &never).unwrap();
    assert!(l.is_some_and(|l| l.needs && !l.own));

    std::fs::write(work.join("core.DLL"), b"MZ").unwrap();
    let l = look(&work, OsStr::new("tool.exe"), &LIMITS, &never).unwrap();
    assert!(l.is_some_and(|l| l.needs && l.own));
}

#[test]
fn another_volume_inside_the_folder_is_not_entered() {
    let t = T::new("mount");
    let st = stat_path(&t.0).unwrap();
    assert_eq!(kind_on(st.st_dev, &st), libc::S_IFDIR);
    assert_eq!(kind_on(st.st_dev + 1, &st), 0);
}

#[test]
fn same_name_and_bad_name_checks() {
    // SameName helper tested directly so it runs identically on case-insensitive volumes.
    assert_eq!(check_case_collisions(["app.exe", "data.dll"]), None);
    assert_eq!(
        check_case_collisions(["Readme.txt", "readme.txt"]),
        Some("readme.txt")
    );
    assert_eq!(check_case_collisions(["A", "b", "a"]), Some("a"));

    // BadName rules.
    assert!(valid_windows_name(b"normal_file-1.dll"));
    assert!(valid_windows_name(b"COM0.txt"));
    assert!(valid_windows_name(b"LPT0"));
    assert!(valid_windows_name(&vec![b'a'; 255]));
    for bad in [
        b"a<b".as_slice(),
        b"a>b",
        b"a:b",
        b"a\"b",
        b"a\\b",
        b"a|b",
        b"a?b",
        b"a*b",
        b"a\x01b",
        b"trail.",
        b"trail ",
        b"CON",
        b"con.txt",
        b"PRN.dll",
        b"aux",
        b"NUL.exe",
        b"com1",
        b"COM9.dat",
        b"lpt1.ini",
        b"LPT9",
        b"\xff\xfe",
    ] {
        assert!(!valid_windows_name(bad), "{bad:?}");
    }
    assert!(!valid_windows_name(&vec![b'a'; 256]));
    // 128 supplementary-plane characters = 256 UTF-16 code units (> 255).
    let astral: String = std::iter::repeat_n('\u{1F600}', 128).collect();
    assert!(!valid_windows_name(astral.as_bytes()));

    // BadName returned by `look` with its relative path.
    let t = T::new("badname");
    let app = t.0.join("App");
    std::fs::create_dir_all(app.join("sub")).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("sub/CON.dat"), b"x").unwrap();
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &LIMITS, &never),
        Err(Refusal::BadName("sub/CON.dat".into()))
    );
}

#[test]
fn changed_between_look_and_copy_removes_dst() {
    let t = T::new("changed");
    let app = t.0.join("App");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("lib.dll"), b"dll").unwrap();
    let agreed = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();

    // Add a file after look.
    std::fs::write(app.join("extra.dat"), b"new").unwrap();
    let dst = t.0.join("dst");
    assert_eq!(
        copy_folder(&app, &dst, &agreed, &LIMITS, 0, &never),
        Err(Refusal::Changed)
    );
    assert!(std::fs::symlink_metadata(&dst).is_err());
}

#[cfg(target_vendor = "apple")]
#[test]
fn a_locked_file_is_copied_unlocked() {
    use std::os::darwin::fs::MetadataExt as _;
    let t = T::new("locked");
    let app = t.0.join("App");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    let dll = app.join("a.dll");
    std::fs::write(&dll, b"aaa").unwrap();
    let c = CString::new(dll.as_os_str().as_bytes()).unwrap();
    // SAFETY: c is NUL-terminated.
    let lock = |f: u32| assert_eq!(unsafe { libc::chflags(c.as_ptr(), f) }, 0);
    lock(libc::UF_IMMUTABLE);
    let r = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .map(Option::unwrap)
        .and_then(|l| copy_folder(&app, &t.0.join("dst"), &l, &LIMITS, 0, &never));
    let source = std::fs::symlink_metadata(&dll).unwrap().st_flags();
    lock(0);
    assert_eq!(r, Ok(true));
    assert_ne!(source & libc::UF_IMMUTABLE, 0);
    let copied = std::fs::symlink_metadata(t.0.join("dst/a.dll")).unwrap();
    assert_eq!(copied.st_flags() & libc::UF_IMMUTABLE, 0);
}

#[test]
fn a_folder_windows_cannot_name_is_refused() {
    let t = T::new("rootname");
    let app = t.0.join("What?");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("a.dll"), b"aaa").unwrap();
    assert_eq!(
        look(&app, OsStr::new("app.exe"), &LIMITS, &never),
        Err(Refusal::BadName("What?".into()))
    );
    std::fs::remove_file(app.join("a.dll")).unwrap();
    std::fs::create_dir(app.join("__MACOSX")).unwrap();
    std::fs::create_dir(app.join(".git")).unwrap();
    let l = look(&app, OsStr::new("app.exe"), &LIMITS, &never).unwrap();
    assert!(!l.unwrap().needs);
}

#[test]
fn stop_during_copy_leaves_nothing() {
    let t = T::new("stop");
    let app = t.0.join("App");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("a.dll"), b"aaa").unwrap();
    std::fs::write(app.join("b.dll"), b"bbb").unwrap();
    let agreed = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();

    let calls = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let stop = || {
        if calls.fetch_add(1, Ordering::SeqCst) >= 3 {
            stopped.store(true, Ordering::SeqCst);
        }
        stopped.load(Ordering::SeqCst)
    };
    let dst = t.0.join("dst");
    assert_eq!(
        copy_folder(&app, &dst, &agreed, &LIMITS, 0, &stop),
        Ok(false)
    );
    assert!(std::fs::symlink_metadata(&dst).is_err());
}

#[test]
fn existing_destination_is_refused_and_untouched() {
    let t = T::new("exists");
    let app = t.0.join("App");
    std::fs::create_dir(&app).unwrap();
    std::fs::write(app.join("app.exe"), b"MZ").unwrap();
    std::fs::write(app.join("a.dll"), b"aaa").unwrap();
    let agreed = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();

    let dst = t.0.join("existing");
    std::fs::create_dir(&dst).unwrap();
    std::fs::write(dst.join("keep.txt"), b"stay").unwrap();

    assert!(copy_folder(&app, &dst, &agreed, &LIMITS, 0, &never).is_err());
    assert_eq!(std::fs::read(dst.join("keep.txt")).unwrap(), b"stay");
}

#[cfg(target_vendor = "apple")]
#[test]
fn quarantine_is_kept_by_streamed_copy_file() {
    use std::os::fd::AsFd;
    let t = T::new("quarantine");
    let src = t.0.join("setup.exe");
    std::fs::write(&src, b"MZ downloaded").unwrap();
    let f = std::fs::File::open(&src).unwrap();
    let mark = b"0083;65000000;Safari;1234";
    // SAFETY: f is open, attr and mark are valid.
    let rc = unsafe {
        libc::fsetxattr(
            f.as_raw_fd(),
            c"com.apple.quarantine".as_ptr(),
            mark.as_ptr().cast(),
            mark.len(),
            0,
            0,
        )
    };
    assert_eq!(rc, 0);

    let dst = t.0.join("copied.exe");
    crate::copy(f.as_fd(), &dst, false, 1 << 20, 0).unwrap();
    let cdst = CString::new(dst.as_os_str().as_bytes()).unwrap();
    let mut got = [0u8; 64];
    // SAFETY: cdst and attr are NUL-terminated, got is valid.
    let n = unsafe {
        libc::getxattr(
            cdst.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            got.as_mut_ptr().cast(),
            got.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    };
    assert_eq!(n, mark.len() as isize);
    assert_eq!(&got[..n as usize], mark);
}

#[test]
fn copy_folder_leaves_source_bytes_and_mtimes_unchanged() {
    let t = T::new("immutable");
    let app = t.0.join("App");
    std::fs::create_dir_all(app.join("sub")).unwrap();
    let f1 = app.join("app.exe");
    let f2 = app.join("sub/data.bin");
    std::fs::write(&f1, b"MZ program bytes").unwrap();
    std::fs::write(&f2, b"companion data").unwrap();

    let fixed = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_123);
    for p in [&f1, &f2] {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(fixed).unwrap();
    }
    let m1_before = std::fs::symlink_metadata(&f1).unwrap();
    let m2_before = std::fs::symlink_metadata(&f2).unwrap();
    std::fs::set_permissions(app.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();

    let agreed = look(&app, OsStr::new("app.exe"), &LIMITS, &never)
        .unwrap()
        .unwrap();
    let dst = t.0.join("dst");
    assert!(copy_folder(&app, &dst, &agreed, &LIMITS, 0, &never).unwrap());

    assert_eq!(std::fs::read(&f1).unwrap(), b"MZ program bytes");
    assert_eq!(std::fs::read(&f2).unwrap(), b"companion data");
    assert_eq!(
        std::fs::read(dst.join("app.exe")).unwrap(),
        b"MZ program bytes"
    );
    assert_eq!(
        std::fs::read(dst.join("sub/data.bin")).unwrap(),
        b"companion data"
    );
    let m1_after = std::fs::symlink_metadata(&f1).unwrap();
    let m2_after = std::fs::symlink_metadata(&f2).unwrap();
    assert_eq!(m1_after.mtime(), m1_before.mtime());
    assert_eq!(m1_after.mtime_nsec(), m1_before.mtime_nsec());
    assert_eq!(m2_after.mtime(), m2_before.mtime());
    assert_eq!(m2_after.mtime_nsec(), m2_before.mtime_nsec());
    // Copied folder keeps 0700 | source perm bits, never setuid/sticky.
    assert_eq!(
        std::fs::symlink_metadata(dst.join("sub")).unwrap().mode() & 0o7777,
        0o755
    );
}

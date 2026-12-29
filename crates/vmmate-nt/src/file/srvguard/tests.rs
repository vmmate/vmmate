// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON2 §5: Unix-namespace and root-relative names into the server directory are refused; names
//! beside it (a sibling with a longer name, its parent) are not.

use super::*;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::vec::Vec;

fn c(p: &Path) -> Vec<u8> {
    let mut v = p.as_os_str().as_bytes().to_vec();
    v.push(0);
    v
}

fn open_dir(p: &Path) -> i32 {
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(c(p).as_ptr().cast(), libc::O_RDONLY | libc::O_DIRECTORY) };
    assert!(fd >= 0);
    fd
}

#[test]
fn names_into_the_server_directory_are_refused() {
    let base = std::env::temp_dir().join(std::format!("vmm-srvguard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let wine = base.join(".wine-501");
    let srv = wine.join("server-1d-2f");
    let sibling = wine.join("server-1d-2f0");
    let other = base.join("drive_c");
    for d in [&srv.join("lo"), &sibling, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(srv.join("lock"), b"").unwrap();
    std::fs::write(sibling.join("lock"), b"").unwrap();
    std::os::unix::fs::symlink(&srv, other.join("link")).unwrap();
    std::os::unix::fs::symlink(srv.join("lock"), other.join("flink")).unwrap();

    // before the server directory is known, nothing is refused
    assert!(!refused_path(&c(&srv.join("lock"))));
    assert!(set(&c(&srv)));
    assert!(!set(&c(&other)), "set once");

    for p in [
        srv.clone(),
        srv.join("lock"),
        srv.join("lo"),
        srv.join("lo/new-socket"),
        srv.join("not-yet"),
        srv.join("not/yet/either"),
        other.join("link/lock"),
        other.join("link/new"),
        other.join("flink"),
        wine.join("server-1d-2f/../server-1d-2f/lock"),
        other.join("missing/../../.wine-501/server-1d-2f/lock"),
    ] {
        assert!(refused_path(&c(&p)), "not refused: {}", p.display());
    }
    for p in [
        wine.clone(),
        sibling.clone(),
        sibling.join("lock"),
        other.join("new-file"),
        other.join("a/b/c"),
        base.clone(),
    ] {
        assert!(!refused_path(&c(&p)), "refused: {}", p.display());
    }
    assert!(!refused_path(b"relative/lock\0"));
    assert!(!refused_path(b"\0"));

    // root-relative names, as ntdll resolves them
    let w = open_dir(&wine);
    assert!(refused_at(w, b"./server-1d-2f/lock\0"));
    assert!(refused_at(w, b"./server-1d-2f\0"));
    assert!(!refused_at(w, b"./server-1d-2f0/lock\0"));
    let s = open_dir(&srv);
    assert!(refused_at(s, b"./anything\0"));
    let o = open_dir(&other);
    assert!(!refused_at(o, b"./new-file\0"));
    // a reparse point resolved under the root leaves an absolute name
    assert!(refused_at(o, &c(&srv.join("lock"))));
    assert!(!refused_at(o, &c(&other.join("new-file"))));
    let b = open_dir(&base);
    assert!(refused_at(b, b"./.wine-501/server-1d-2f/lo/x\0"));
    assert!(!refused_at(b, b"./drive_c/x\0"));
    // the C entry points
    // SAFETY: NUL-terminated strings, open descriptors.
    unsafe {
        assert_eq!(vmm_srvdir_refused(c(&srv.join("lock")).as_ptr().cast()), 1);
        assert_eq!(vmm_srvdir_refused(c(&other.join("x")).as_ptr().cast()), 0);
        assert_eq!(vmm_srvdir_refused(core::ptr::null()), 0);
        assert_eq!(vmm_srvdir_refused_at(w, c"./server-1d-2f/lock".as_ptr()), 1);
        for fd in [w, s, o, b] {
            libc::close(fd);
        }
    }

    // CON3 (docs/designs/con3-srv-shm.md §4): dosdevices (R2, R3) and the drive classes
    use std::os::unix::fs::symlink;
    let prefix = base.join("prefix");
    let dos = prefix.join("dosdevices");
    std::fs::create_dir_all(prefix.join("drive_c/windows")).unwrap();
    std::fs::create_dir_all(&dos).unwrap();
    symlink("../drive_c", dos.join("c:")).unwrap();
    symlink(&base, dos.join("z:")).unwrap();
    symlink(&srv, dos.join("s:")).unwrap();
    symlink(&wine, dos.join("w:")).unwrap();
    symlink(&other, dos.join("d:")).unwrap();
    symlink(&srv, dos.join("unc")).unwrap();
    symlink(&prefix, other.join("pfx")).unwrap();
    // a name through `dosdevices/<entry>`, and the offset just past the entry
    let via = |entry: &str, rest: &str| {
        let s = std::format!("{}/{entry}{rest}", dos.display());
        let end = dos.as_os_str().len() + 1 + entry.len();
        (c(Path::new(&s)), end)
    };
    let refused_via = |entry: &str, rest: &str| {
        let (n, end) = via(entry, rest);
        drive_refused(&n, end)
    };
    // before the prefix is known nothing about it is refused
    assert!(!refused_path(&c(&dos.join("q:"))));
    assert!(!refused_via("s:", "/lock"));
    assert!(set_dosdevices(&c(&dos)));
    assert!(!set_dosdevices(&c(&dos)), "set once");
    // R2: dosdevices itself, a new entry, anything under a real directory there
    for p in [
        dos.clone(),
        dos.join("q:"),
        dos.join("new/sub"),
        other.join("pfx/dosdevices/q:"),
    ] {
        assert!(refused_path(&c(&p)), "not refused: {}", p.display());
    }
    // R3: an existing drive link (its realpath is the drive's root), also through a symlinked parent
    for p in [
        dos.join("c:"),
        dos.join("d:"),
        other.join("pfx/dosdevices/c:"),
    ] {
        assert!(refused_path(&c(&p)), "not refused: {}", p.display());
    }
    // names through the links resolve into the drives, and other names ending in ':' are fine
    for p in [
        dos.join("c:/windows"),
        dos.join("c:/windows/new"),
        prefix.join("drive_c/x:"),
        other.join("pfx/drive_c/windows"),
    ] {
        assert!(!refused_path(&c(&p)), "refused: {}", p.display());
    }
    let pf = open_dir(&prefix);
    assert!(refused_at(pf, b"./dosdevices/q:\0"));
    assert!(refused_at(pf, b"./dosdevices/c:\0"));
    assert!(!refused_at(pf, b"./drive_c/x\0"));
    // drive classes: c: and d: free, s: inside, z: and w: ancestors (per name), other entries per name
    assert!(!refused_via("c:", "/windows/x"));
    assert!(!refused_via("c:", ""));
    assert!(!refused_via("d:", "/new-file"));
    assert!(refused_via("s:", "/lock"));
    assert!(refused_via("s:", ""));
    assert!(!refused_via("z:", "/drive_c/x"));
    assert!(refused_via("z:", "/.wine-501/server-1d-2f/lock"));
    assert!(
        refused_via("z:", "/prefix/dosdevices/q:"),
        "R2 through an ancestor drive"
    );
    assert!(!refused_via("w:", "/server-1d-2f0/lock"));
    assert!(refused_via("w:", "/server-1d-2f/lo/x"));
    assert!(refused_via("unc", "/lock"));
    assert!(refused_via("m:", "/x"), "a missing letter: per name (R2)");
    // residual (§4): a free drive is free by its root's identity alone, so a host symlink inside it
    // that leads to the prefix is not followed by the check (only native code makes such a link;
    // the controller's prefix hygiene removes them in its environments)
    assert!(!refused_via("d:", "/pfx/dosdevices/q:"));
    let class = |l: u8| LETTERS[(l - b'a') as usize].class();
    assert_eq!(
        [
            class(b'c'),
            class(b'd'),
            class(b's'),
            class(b'z'),
            class(b'w'),
            class(b'm')
        ],
        [C_FREE, C_FREE, C_INSIDE, C_ANCESTOR, C_ANCESTOR, 0]
    );
    // a name of another shape is left alone (a reparse point replaced it)
    let (n, _) = via("s:", "/lock");
    assert!(!drive_refused(&c(&srv.join("lock")), 0));
    assert!(!drive_refused(&n, n.len() + 4));
    assert!(!drive_refused(&n, dos.as_os_str().len() + 2), "mid-entry");
    // SAFETY: NUL-terminated strings, an open descriptor.
    unsafe {
        let (n, end) = via("s:", "/lock");
        assert_eq!(vmm_srvdir_drive_refused(n.as_ptr().cast(), end as u32), 1);
        let (n, end) = via("c:", "/windows");
        assert_eq!(vmm_srvdir_drive_refused(n.as_ptr().cast(), end as u32), 0);
        assert_eq!(vmm_srvdir_drive_refused(core::ptr::null(), 0), 0);
        libc::close(pf);
    }

    // With c: classified free (above), drive_c is renamed away and an ancestor of the
    // server directory is moved into its place, each step something Wine's rename allows. The
    // letter's root is a new directory now, so its class is decided again: ancestor, per name.
    assert_eq!(class(b'c'), C_FREE);
    assert!(!refused_via("c:", "/windows"));
    std::fs::rename(prefix.join("drive_c"), prefix.join("drive_c.old")).unwrap();
    std::fs::rename(&wine, prefix.join("drive_c")).unwrap();
    assert!(
        refused_via("c:", "/server-1d-2f/lock"),
        "a stale class let it through"
    );
    assert!(refused_via("c:", "/server-1d-2f"));
    assert!(
        !refused_via("c:", "/server-1d-2f0/lock"),
        "beside it is still fine"
    );
    assert_eq!(class(b'c'), C_ANCESTOR);
    // and back: the original drive_c is free again
    std::fs::rename(prefix.join("drive_c"), &wine).unwrap();
    std::fs::rename(prefix.join("drive_c.old"), prefix.join("drive_c")).unwrap();
    assert!(!refused_via("c:", "/windows"));
    assert_eq!(class(b'c'), C_FREE);

    // An ancestor of the server directory moved *inside* the free c: (drive_c itself
    // stays) leaves c:'s root and so its class unchanged, and the server directory is reachable
    // through it; shown with a host rename, which is what Wine's rename of that directory does.
    std::fs::rename(&wine, prefix.join("drive_c/moved")).unwrap();
    assert!(
        !refused_via("c:", "/moved/server-1d-2f/lock"),
        "M1b: the drive check alone lets it through"
    );
    assert_eq!(class(b'c'), C_FREE);
    std::fs::rename(prefix.join("drive_c/moved"), &wine).unwrap();
    // CON-rename: so the rename is refused at its source (the handle's descriptor): the server
    // directory, dosdevices and every ancestor of either; nothing beside them
    for p in [&srv, &wine, &base, &prefix, &dos] {
        let fd = open_dir(p);
        assert!(rename_refused(fd), "rename of {} allowed", p.display());
        assert_eq!(vmm_srvdir_rename_refused(fd), 1);
        // SAFETY: the test's descriptor.
        unsafe { libc::close(fd) };
    }
    for p in [&prefix.join("drive_c"), &sibling, &other, &srv.join("lo")] {
        let fd = open_dir(p);
        assert!(!rename_refused(fd), "rename of {} refused", p.display());
        // SAFETY: the test's descriptor.
        unsafe { libc::close(fd) };
    }
    // the identity is the descriptor's: the directory opened, then renamed, is still refused
    let fd = open_dir(&wine);
    std::fs::rename(&wine, base.join(".wine-501-renamed")).unwrap();
    assert!(rename_refused(fd));
    std::fs::rename(base.join(".wine-501-renamed"), &wine).unwrap();
    // SAFETY: the test's descriptor.
    unsafe { libc::close(fd) };
    assert_eq!(vmm_srvdir_rename_wanted(), 1);
    assert!(!rename_refused(-1));
    std::fs::remove_dir_all(&base).unwrap();
}

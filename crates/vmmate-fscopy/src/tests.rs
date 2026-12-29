use super::*;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

struct T(PathBuf);
impl T {
    fn new(base: &Path, tag: &str) -> T {
        let p = base.join(format!("fscopy-{tag}-{}-{}", std::process::id(), nanos()));
        std::fs::create_dir_all(&p).unwrap();
        T(p)
    }
}
impl Drop for T {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

fn tmp(tag: &str) -> T {
    T::new(&std::env::temp_dir(), tag)
}

fn open(p: &Path) -> OwnedFd {
    OwnedFd::from(std::fs::File::open(p).unwrap())
}

fn fail_with(code: i32) -> impl FnOnce(BorrowedFd<'_>, &Path) -> io::Result<()> {
    move |_, _| Err(io::Error::from_raw_os_error(code))
}

/// Nothing but the named entries in `dir` (no temporary tree left behind).
fn only(dir: &Path, names: &[&str]) {
    let mut got: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    got.sort();
    assert_eq!(got, names, "entries of {}", dir.display());
}

#[test]
fn needs_copy_takes_cross_volume_and_unsupported_only() {
    for c in [libc::EXDEV, libc::ENOTSUP, libc::EOPNOTSUPP] {
        assert!(needs_copy(&io::Error::from_raw_os_error(c)));
    }
    for c in [libc::EACCES, libc::EEXIST, libc::ENOENT, libc::ENOSPC] {
        assert!(!needs_copy(&io::Error::from_raw_os_error(c)));
    }
}

#[test]
fn a_file_is_copied_on_exdev_with_its_mode_and_time() {
    let t = tmp("file");
    let src = t.0.join("setup.exe");
    let body: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7) as u8).collect();
    std::fs::write(&src, &body).unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o4750)).unwrap();
    let f = std::fs::File::options().write(true).open(&src).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
        .unwrap();
    drop(f);
    let fd = open(&src);
    let out = t.0.join("stage").join("install-1");
    std::fs::create_dir(t.0.join("stage")).unwrap();
    let copied =
        clone_or_copy(fd.as_fd(), &out, false, 1 << 30, 0, fail_with(libc::EXDEV)).unwrap();
    assert!(copied);
    assert_eq!(std::fs::read(&out).unwrap(), body);
    let m = std::fs::symlink_metadata(&out).unwrap();
    assert!(m.is_file());
    assert_eq!(m.mode() & 0o7777, 0o750, "setuid dropped, the rest kept");
    assert_eq!(m.mtime(), 1_700_000_000);
    only(&t.0.join("stage"), &["install-1"]);
    // the descriptor's offset is left alone (pread)
    // SAFETY: fd open.
    assert_eq!(unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) }, 0);
}

#[test]
fn a_successful_clone_is_not_copied_and_other_errors_are_returned() {
    let t = tmp("noclone");
    let src = t.0.join("a");
    std::fs::write(&src, b"x").unwrap();
    let fd = open(&src);
    let ok = clone_or_copy(fd.as_fd(), &t.0.join("b"), false, 10, 0, |_, _| Ok(())).unwrap();
    assert!(!ok);
    let e = clone_or_copy(
        fd.as_fd(),
        &t.0.join("c"),
        false,
        10,
        0,
        fail_with(libc::EACCES),
    )
    .unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EACCES));
    only(&t.0, &["a"]);
}

#[test]
fn a_folder_is_copied_on_enotsup_links_as_links() {
    let t = tmp("tree");
    let outside = t.0.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"host secret").unwrap();
    let src = t.0.join("app");
    std::fs::create_dir_all(src.join("bin/plugins")).unwrap();
    std::fs::create_dir(src.join("empty")).unwrap();
    std::fs::write(src.join("app.exe"), b"MZ app").unwrap();
    std::fs::write(src.join("bin/plugins/p.dll"), b"MZ plugin").unwrap();
    std::fs::set_permissions(src.join("app.exe"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&outside, src.join("escape")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret"), src.join("bin/secret.lnk")).unwrap();
    std::fs::create_dir(src.join("ro")).unwrap();
    std::fs::write(src.join("ro/readme.txt"), b"ro").unwrap();
    std::fs::set_permissions(src.join("ro"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let fd = open(&src);
    let out = t.0.join("install-2");
    let copied =
        clone_or_copy(fd.as_fd(), &out, true, 1 << 20, 0, fail_with(libc::ENOTSUP)).unwrap();
    assert!(copied);
    assert_eq!(std::fs::read(out.join("app.exe")).unwrap(), b"MZ app");
    assert_eq!(
        std::fs::read(out.join("bin/plugins/p.dll")).unwrap(),
        b"MZ plugin"
    );
    assert_eq!(std::fs::read(out.join("ro/readme.txt")).unwrap(), b"ro");
    assert!(
        std::fs::symlink_metadata(out.join("empty"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        std::fs::symlink_metadata(out.join("app.exe"))
            .unwrap()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        std::fs::symlink_metadata(out.join("ro")).unwrap().mode() & 0o777,
        0o555
    );
    // links are copied as links, never followed: no byte of the outside folder comes in
    for l in ["escape", "bin/secret.lnk"] {
        let m = std::fs::symlink_metadata(out.join(l)).unwrap();
        assert!(m.file_type().is_symlink(), "{l}");
    }
    assert_eq!(std::fs::read_link(out.join("escape")).unwrap(), outside);
    only(&t.0, &["app", "install-2", "outside"]);
}

#[test]
fn the_copy_reads_what_was_opened_even_if_the_path_is_swapped() {
    let t = tmp("swap");
    let src = t.0.join("dl");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("setup.exe"), b"checked").unwrap();
    let other = t.0.join("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("setup.exe"), b"swapped in").unwrap();
    let fd = open(&src);
    std::fs::rename(&src, t.0.join("dl.old")).unwrap();
    std::os::unix::fs::symlink(&other, &src).unwrap();
    let out = t.0.join("out");
    copy(fd.as_fd(), &out, true, 1 << 20, 0).unwrap();
    assert_eq!(std::fs::read(out.join("setup.exe")).unwrap(), b"checked");
}

#[test]
fn over_the_cap_nothing_is_left_behind() {
    let t = tmp("cap");
    let src = t.0.join("big");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), vec![1u8; 600]).unwrap();
    std::fs::write(src.join("b"), vec![2u8; 600]).unwrap();
    let fd = open(&src);
    let stage = t.0.join("stage");
    std::fs::create_dir(&stage).unwrap();
    let e = copy(fd.as_fd(), &stage.join("x"), true, 1000, 0).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
    only(&stage, &[]);
    let f = open(&src.join("a"));
    let e = copy(f.as_fd(), &stage.join("y"), false, 599, 0).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::FileTooLarge);
    only(&stage, &[]);
    assert_eq!(
        copy(f.as_fd(), &stage.join("y"), false, 600, 0).unwrap(),
        600
    );
}

#[test]
fn a_fifo_is_refused_and_nothing_is_left_behind() {
    let t = tmp("fifo");
    let src = t.0.join("tree");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a"), b"a").unwrap();
    let c = CString::new(src.join("pipe").as_os_str().as_bytes()).unwrap();
    // SAFETY: c is NUL-terminated.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let fd = open(&src);
    let stage = t.0.join("stage");
    std::fs::create_dir(&stage).unwrap();
    let e = copy(fd.as_fd(), &stage.join("x"), true, 1 << 20, 0).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    only(&stage, &[]);
}

#[test]
fn an_existing_destination_or_the_wrong_kind_is_refused() {
    let t = tmp("exists");
    let src = t.0.join("a");
    std::fs::write(&src, b"a").unwrap();
    std::os::unix::fs::symlink("/nonexistent", t.0.join("dangling")).unwrap();
    let fd = open(&src);
    for d in ["a", "dangling"] {
        let e = copy(fd.as_fd(), &t.0.join(d), false, 10, 0).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{d}");
    }
    assert_eq!(
        std::fs::read_link(t.0.join("dangling")).unwrap(),
        Path::new("/nonexistent")
    );
    let e = copy(fd.as_fd(), &t.0.join("b"), true, 10, 0).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let dfd = open(&t.0);
    let e = copy(dfd.as_fd(), &t.0.join("c"), false, 10, 0).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    only(&t.0, &["a", "dangling"]);
}

/// A real clone across volumes: Linux's FICLONE from tmpfs (/dev/shm) to the disk the build runs
/// on fails with EXDEV, as fclonefileat from the external disk does on the Mac.
#[cfg(target_os = "linux")]
#[test]
fn a_real_clone_across_tmpfs_and_disk_falls_back() {
    const FICLONE: libc::c_ulong = 0x4004_9409;
    let shm = Path::new("/dev/shm");
    let disk = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (Ok(a), Ok(b)) = (std::fs::metadata(shm), std::fs::metadata(disk)) else {
        eprintln!("SKIP: no /dev/shm");
        return;
    };
    if a.dev() == b.dev() {
        eprintln!("SKIP: /dev/shm and the target dir share a volume");
        return;
    }
    let ficlone = |src: BorrowedFd<'_>, dst: &Path| -> io::Result<()> {
        let out = std::fs::File::create_new(dst)?;
        // SAFETY: both descriptors open.
        let rc = unsafe { libc::ioctl(out.as_raw_fd(), FICLONE as _, src.as_raw_fd()) };
        let e = io::Error::last_os_error();
        drop(out);
        if rc == 0 {
            return Ok(());
        }
        let _ = std::fs::remove_file(dst);
        Err(e)
    };
    for (from, to) in [(shm, disk), (disk, shm)] {
        let s = T::new(from, "xs");
        let d = T::new(to, "xd");
        let src = s.0.join("setup.exe");
        std::fs::write(&src, b"installer bytes").unwrap();
        let fd = open(&src);
        let out = d.0.join("install");
        let e = ficlone(fd.as_fd(), &d.0.join("probe")).unwrap_err();
        assert!(needs_copy(&e), "FICLONE across volumes: {e}");
        let copied = clone_or_copy(fd.as_fd(), &out, false, 1 << 20, 0, ficlone).unwrap();
        assert!(copied);
        assert_eq!(std::fs::read(&out).unwrap(), b"installer bytes");
        only(&d.0, &["install"]);
    }
}

#[test]
fn a_copy_that_would_eat_the_reserve_is_refused() {
    let t = tmp("reserve");
    let src = t.0.join("a");
    std::fs::write(&src, vec![0u8; 4096]).unwrap();
    let fd = open(&src);
    let e = copy(fd.as_fd(), &t.0.join("b"), false, u64::MAX, u64::MAX - 4096).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::StorageFull);
    only(&t.0, &["a"]);
}

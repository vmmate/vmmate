// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! CON4 tests (Linux: sealed memfds): the native server's hand-off, adoption and the source of
//! every open (never a path once the server sent objects), the wineserver's objects, and attacks
//! that resize or replace each object while a writer and a reader use it. The attacks and the
//! planted-file test use Linux-only calls (/proc, memfd, fallocate, seals); the rest runs on macOS.
#![cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        unused_imports,
        reason = "helpers of the Linux-only attack tests"
    )
)]

use super::*;
use crate::shmobj::{PAGE, create, fd, publish, put, round_up, usable};
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

/// The object table, the stash, the decision and the adoption are per process: one test at a time.
static LOCK: Mutex<()> = Mutex::new(());

/// Every test of this binary that opens descriptors (the leak checks count them).
pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// ---- attack helpers (copies of vmmate-nt's shmobj/tests.rs helpers, which are cfg(test) there)

fn dup(fd: i32) -> i32 {
    // SAFETY: plain fcntl.
    let d = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    assert!(d >= 0);
    d
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn size_of(fd: i32) -> usize {
    // SAFETY: a zeroed stat buffer, then a plain fstat into it.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        assert_eq!(libc::fstat(fd, &mut st), 0);
        st.st_size as usize
    }
}

#[cfg(target_os = "linux")]
/// Every way to resize the object through `fd`, and through a read-write reopen of it, fails.
fn try_resize(fd: i32, len: usize) -> usize {
    let mut n = 0;
    // SAFETY: plain libc calls on the caller's descriptors.
    unsafe {
        let path = std::format!("/proc/self/fd/{fd}\0");
        let re = libc::open(path.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC);
        for d in [fd, re] {
            if d < 0 {
                continue;
            }
            for size in [0, len / 2, len - PAGE, len + PAGE, len * 2] {
                assert_eq!(
                    libc::ftruncate(d, size as libc::off_t),
                    -1,
                    "resized to {size}"
                );
                n += 1;
            }
            assert_eq!(
                libc::fallocate(d, 0, 0, (len * 2) as libc::off_t),
                -1,
                "grown"
            );
            assert_eq!(libc::fcntl(d, libc::F_ADD_SEALS, 0), -1, "seals still open");
            n += 2;
        }
        if re >= 0 {
            libc::close(re);
        }
    }
    assert_eq!(size_of(fd), len, "size changed");
    n
}

#[cfg(target_os = "linux")]
/// Every way to write a read-only object through its client descriptor or mapping fails.
fn try_write(fd: i32, mapped: *mut u8, len: usize) -> usize {
    // SAFETY: plain libc calls on the caller's descriptor and mapping.
    unsafe {
        let p = libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        assert_eq!(
            p,
            libc::MAP_FAILED,
            "writable mapping of a read-only object"
        );
        // zeroing pages: a hole punched through the descriptor (a read-write object's holes are
        // F9, zeroes its own writers can make anyway, never a size change)
        let punch = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        assert_eq!(
            libc::fallocate(fd, punch, 0, PAGE as libc::off_t),
            -1,
            "hole"
        );
        assert_eq!(
            libc::mprotect(mapped.cast(), PAGE, libc::PROT_READ | libc::PROT_WRITE),
            -1,
            "mprotect gave write access"
        );
        assert_eq!(libc::pwrite(fd, b"x".as_ptr().cast(), 1, 0), -1, "write(2)");
        // qemu-user drops madvise and returns 0 for any advice (an invalid one included): the
        // kernel never sees it there, so only a kernel that rejects bad advice is asked
        let forwarded = libc::madvise(mapped.cast(), PAGE, 0x7fff) == -1;
        if forwarded {
            assert_eq!(
                libc::madvise(mapped.cast(), PAGE, libc::MADV_REMOVE),
                -1,
                "MADV_REMOVE"
            );
        }
        let path = std::format!("/proc/self/fd/{fd}\0");
        let rw = libc::open(path.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC);
        if rw >= 0 {
            let p = libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                rw,
                0,
            );
            assert_eq!(p, libc::MAP_FAILED, "writable mapping after a reopen");
            assert_eq!(libc::pwrite(rw, b"x".as_ptr().cast(), 1, 0), -1);
            assert_eq!(errno(), libc::EPERM);
            libc::close(rw);
        }
    }
    5
}

/// A writer storing through `w` and a reader loading through `r` (two mappings of one object) at
/// the first word of every 1 MiB and at the last word, while `attack` runs on another thread;
/// the reader must see every value in order and nothing may fault.
fn under_attack(w: *mut u8, r: *mut u8, len: usize, attack: impl Fn() -> usize + Send + Sync) {
    let offs: Vec<usize> = (0..len / (1 << 20))
        .map(|i| i << 20)
        .chain([len - 8])
        .filter(|&o| o >= PAGE)
        .collect();
    let (w, r) = (w as usize, r as usize);
    let done = std::sync::atomic::AtomicBool::new(false);
    /// Ends the writer and the reader however the attacker ends (a failed assertion included).
    struct Done<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    std::thread::scope(|s| {
        let a = s.spawn(|| {
            let _d = Done(&done);
            let mut n = 0;
            for _ in 0..20 {
                n += attack();
            }
            n
        });
        let reader = s.spawn(|| {
            let mut seen = 0u64;
            while !done.load(Ordering::Acquire) {
                for &o in &offs {
                    // SAFETY: an aligned word inside the reader's mapping.
                    let v = unsafe { (*((r + o) as *const AtomicU64)).load(Ordering::Acquire) };
                    assert!(v >= seen || o != offs[0], "went back");
                    if o == offs[0] {
                        seen = v;
                    }
                }
            }
            seen
        });
        let mut i = 0u64;
        while !done.load(Ordering::Acquire) {
            i += 1;
            for &o in &offs {
                // SAFETY: an aligned word inside the writer's mapping.
                unsafe { (*((w + o) as *const AtomicU64)).store(i, Ordering::Release) };
            }
        }
        assert!(a.join().unwrap() > 0);
        let seen = reader.join().unwrap();
        assert!(seen <= i);
        for &o in &offs {
            // SAFETY: as above.
            let v = unsafe { (*((r + o) as *const AtomicU64)).load(Ordering::Acquire) };
            assert_eq!(v, i);
        }
    });
}

// ---- the native server's hand-off

fn pair() -> [i32; 2] {
    let mut sv = [-1; 2];
    // SAFETY: plain socketpair into a local array.
    let r = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) };
    assert_eq!(r, 0);
    sv
}

fn open_fds() -> usize {
    std::fs::read_dir(if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    })
    .unwrap()
    .count()
}

fn close(fds: &[i32]) {
    for &fd in fds {
        // SAFETY: the test's descriptors.
        unsafe { libc::close(fd) };
    }
}

fn same(a: i32, b: i32) -> bool {
    // SAFETY: zeroed stat buffers, plain fstat.
    unsafe {
        let (mut x, mut y): (libc::stat, libc::stat) = (core::mem::zeroed(), core::mem::zeroed());
        libc::fstat(a, &mut x) == 0 && libc::fstat(b, &mut y) == 0 && x.st_ino == y.st_ino
    }
}

/// The native server's two objects: (mirror, ring), as `server_objects` makes them.
fn native_objects() -> (shmobj::Obj, shmobj::Obj) {
    let m = create(round_up(crate::layout::TOTAL_SIZE), true).unwrap();
    let r = create(round_up(crate::proto::TOTAL_SIZE), false).unwrap();
    (m, r)
}

fn release(o: &shmobj::Obj) {
    // SAFETY: the test's object.
    unsafe {
        libc::munmap(o.base.cast(), o.len);
        libc::close(o.fd);
    }
}

#[test]
fn the_ready_byte_brings_the_mirror_and_the_ring_and_nothing_else_is_accepted() {
    let _g = lock();
    let (m, r) = native_objects();
    let short = create(PAGE, false).unwrap();
    let ro_ring = create(round_up(crate::proto::TOTAL_SIZE), true).unwrap();
    // refused, each with every received descriptor closed and nothing published
    let refused: &[(u8, &[i32], bool)] = &[
        (b'R', &[m.fd], true),
        (b'R', &[m.fd, r.fd, r.fd], true),
        (b'F', &[m.fd, r.fd], true),
        (b'R', &[r.fd, m.fd], true),
        (b'R', &[m.fd, short.fd], true),
        (b'R', &[m.fd, ro_ring.fd], true),
        (b'R', &[], true),
        (b'R', &[m.fd, r.fd], false),
    ];
    for &(byte, fds, on) in refused {
        publish(tag::REGISTRY, -1);
        publish(tag::SRV_RING, -1);
        let sv = pair();
        let before = open_fds();
        assert!(shmobj::send_with_fds(sv[0], byte, fds));
        assert!(!native_ready(sv[1], 1000, on), "{byte} {fds:?} {on}");
        assert_eq!(open_fds(), before, "a descriptor leaked");
        assert_eq!((fd(tag::REGISTRY), fd(tag::SRV_RING)), (-1, -1));
        close(&sv);
    }
    // a timeout and a closed socket
    let sv = pair();
    assert!(!native_ready(sv[1], 50, true));
    close(&[sv[0]]);
    assert!(!native_ready(sv[1], 1000, true));
    close(&[sv[1]]);
    // the family off: the plain byte, as today
    let sv = pair();
    assert!(shmobj::send_with_fds(sv[0], b'R', &[]));
    assert!(native_ready(sv[1], 1000, false));
    assert_eq!(fd(tag::REGISTRY), -1);
    close(&sv);
    // accepted: published as tags 6 and 7
    let sv = pair();
    assert!(shmobj::send_with_fds(sv[0], b'R', &[m.fd, r.fd]));
    assert!(native_ready(sv[1], 1000, true));
    assert!(same(fd(tag::REGISTRY), m.fd) && same(fd(tag::SRV_RING), r.fd));
    assert!(usable(fd(tag::REGISTRY), crate::layout::TOTAL_SIZE, false));
    close(&[sv[0], sv[1], fd(tag::REGISTRY), fd(tag::SRV_RING)]);
    publish(tag::REGISTRY, -1);
    publish(tag::SRV_RING, -1);
    for o in [&m, &r, &short, &ro_ring] {
        release(o);
    }
}

// ---- adoption and the source of each open

static FETCHES: AtomicU64 = AtomicU64::new(0);
static SEND: Mutex<Vec<(u32, i32)>> = Mutex::new(Vec::new());

/// The server's side of the request, as ntdll's fetch hands it to Rust: every object in `mask`
/// the "server" has goes to the stash; returns what it sent.
extern "C" fn fake_fetch(mask: u32) -> u32 {
    FETCHES.fetch_add(1, Ordering::Relaxed);
    let mut sent = 0;
    for &(t, f) in SEND.lock().unwrap().iter() {
        if mask & tag::bit(t) != 0 {
            put(t, dup(f));
            sent |= tag::bit(t);
        }
    }
    sent
}

fn setup(objs: &[(u32, i32)]) {
    shmobj::reset_client_for_tests();
    reset_for_tests();
    *SEND.lock().unwrap() = objs.to_vec();
    FETCHES.store(0, Ordering::Relaxed);
    shmobj::hook(Some(fake_fetch));
}

#[cfg(target_os = "linux")]
fn perms(p: *mut u8) -> String {
    let a = p as usize;
    for l in std::fs::read_to_string("/proc/self/maps").unwrap().lines() {
        let (range, rest) = l.split_once(' ').unwrap();
        let (s, e) = range.split_once('-').unwrap();
        let (s, e) = (
            usize::from_str_radix(s, 16).unwrap(),
            usize::from_str_radix(e, 16).unwrap(),
        );
        if (s..e).contains(&a) {
            return rest[..4].to_string();
        }
    }
    panic!("not mapped")
}

/// A planted file at a path: valid-looking (the size of the layout, a recognisable first byte).
fn planted(dir: &std::path::Path, name: &str, len: usize) -> std::ffi::CString {
    let p = dir.join(name);
    let f = std::fs::File::create(&p).unwrap();
    f.set_len(len as u64).unwrap();
    use std::os::unix::fs::FileExt;
    f.write_all_at(&[0x5a], 0).unwrap();
    std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap()
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(std::format!("con4-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_maps_what_the_server_sent_and_never_a_planted_file() {
    let _g = lock();
    let (m, r) = native_objects();
    let u = create(round_up(crate::user::TOTAL_SIZE), true).unwrap();
    let s = create(round_up(crate::user::RW_SIZE), false).unwrap();
    let d = tmpdir("adopt");
    let reg = planted(&d, "vmmate-registry", crate::layout::TOTAL_SIZE);
    let ring = planted(&d, "vmmate-ring", crate::proto::TOTAL_SIZE);
    let user = planted(&d, "vmmate-user", crate::user::TOTAL_SIZE);
    let rw = planted(&d, "vmmate-user-rw", crate::user::RW_SIZE);
    let all = [(6, m.fd), (7, r.fd), (8, u.fd), (9, s.fd)];
    // SAFETY: the paths are NUL-terminated; mappings checked through /proc/self/maps.
    unsafe {
        // on, the server sent all four: objects, the right protection, one request
        setup(&all);
        adopt(&|_| true);
        assert_eq!(FETCHES.load(Ordering::Relaxed), 1);
        let b = crate::ffi::regfast_base(Source::Objects, reg.as_ptr());
        assert!(!b.is_null() && *b == 0, "the object, not the planted file");
        assert_eq!(perms(b), "r--s");
        let g = crate::client::ring_base(Source::Objects, ring.as_ptr());
        assert_eq!(perms(g), "rw-s");
        let (ub, uw) = crate::user_ffi::userfast_bases(Source::Objects, user.as_ptr(), rw.as_ptr());
        assert_eq!((perms(ub), perms(uw)), ("r--s".into(), "rw-s".into()));
        // each object is taken once: a second open finds nothing and still never the path
        assert!(crate::ffi::regfast_base(Source::Objects, reg.as_ptr()).is_null());
        assert!(crate::client::ring_base(Source::Objects, ring.as_ptr()).is_null());
        // on, the registry in the wineserver: the mirror without a ring; no ring is no path either
        setup(&[(6, m.fd), (8, u.fd), (9, s.fd)]);
        adopt(&|_| true);
        assert!(crate::client::ring_base(Source::Objects, ring.as_ptr()).is_null());
        // on, nothing sent (a server without the switch, or one that fell back to its files):
        // no mapping, and the valid-looking files at the paths are never opened
        setup(&[]);
        adopt(&|_| true);
        assert!(crate::ffi::regfast_base(Source::Objects, reg.as_ptr()).is_null());
        assert!(crate::client::ring_base(Source::Objects, ring.as_ptr()).is_null());
        let (ub, uw) = crate::user_ffi::userfast_bases(Source::Objects, user.as_ptr(), rw.as_ptr());
        assert!(ub.is_null() && uw.is_null());
        // only the mirror of the user pair came: both off (the slots alone serve nothing)
        setup(&[(8, u.fd)]);
        adopt(&|_| true);
        assert!(
            crate::user_ffi::userfast_bases(Source::Objects, user.as_ptr(), rw.as_ptr())
                .0
                .is_null()
        );
        // a killed family (or the switch off): its objects are left to vmm_shared_fds_close and
        // its files are used, as today
        setup(&all);
        adopt(&|f| f == Family::Registry);
        let (t8, t9) = (shmobj::take(8), shmobj::take(9));
        assert!(t8 >= 0 && t9 >= 0, "left in the stash");
        close(&[t8, t9]);
        let b = crate::ffi::regfast_base(Source::Paths, reg.as_ptr());
        assert_eq!(*b, 0x5a);
        libc::munmap(b.cast(), crate::layout::TOTAL_SIZE);
        let (ub, uw) = crate::user_ffi::userfast_bases(Source::Paths, user.as_ptr(), rw.as_ptr());
        assert_eq!((*ub, *uw), (0x5a, 0x5a));
        libc::munmap(ub.cast(), crate::user::TOTAL_SIZE);
        libc::munmap(uw.cast(), crate::user::RW_SIZE);
        // off: no request at all
        setup(&all);
        adopt(&|_| false);
        assert_eq!(FETCHES.load(Ordering::Relaxed), 0);
        // an unmappable object (unsealed): off, never the path
        let bad = libc::memfd_create(c"bad".as_ptr(), libc::MFD_CLOEXEC);
        libc::ftruncate(bad, round_up(crate::layout::TOTAL_SIZE) as libc::off_t);
        setup(&[(6, bad)]);
        adopt(&|_| true);
        assert!(crate::ffi::regfast_base(Source::Objects, reg.as_ptr()).is_null());
        close(&[bad]);
    }
    shmobj::reset_client_for_tests();
    reset_for_tests();
    for o in [&m, &r, &u, &s] {
        release(o);
    }
    let _ = std::fs::remove_dir_all(&d);
}

// ---- the wineserver's objects

#[test]
fn with_the_switch_the_wineserver_makes_objects_and_removes_old_files() {
    let _g = lock();
    let d = tmpdir("server");
    let reg = planted(&d, "vmmate-registry", 4096);
    let user = planted(&d, "vmmate-user", 8);
    let rw = planted(&d, "vmmate-user-rw", 8);
    let cm = crate::tests::casemap();
    let env = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"1"[..]);
    let decision = shmobj::set_decision_for_tests(&env);
    crate::ffi::reset_writer_for_tests();
    crate::user_ffi::reset_writer_for_tests();
    // SAFETY: NUL-terminated paths and a casemap of its length.
    unsafe {
        assert_eq!(
            crate::user_ffi::vmm_userm_create(
                user.as_ptr(),
                rw.as_ptr(),
                7,
                cm.as_ptr().cast(),
                cm.len() as u32
            ),
            1
        );
        assert_eq!(
            crate::ffi::vmm_regm_create(reg.as_ptr(), 7, cm.as_ptr().cast(), cm.len() as u32),
            1
        );
    }
    for n in ["vmmate-registry", "vmmate-user", "vmmate-user-rw"] {
        assert!(
            !d.join(n).exists(),
            "{n} left (a previous server's file, or the native snapshot)"
        );
    }
    assert!(usable(fd(tag::REGISTRY), crate::layout::TOTAL_SIZE, false));
    assert!(usable(fd(tag::USER), crate::user::TOTAL_SIZE, false));
    assert!(usable(fd(tag::USER_RW), crate::user::RW_SIZE, true));
    // a client maps them and the readers accept what the writers made
    // SAFETY: duplicates of the published descriptors (map_fd closes them).
    unsafe {
        let b = shmobj::map_fd(dup(fd(tag::REGISTRY)), crate::layout::TOTAL_SIZE, false).unwrap();
        let v = crate::layout::View {
            base: b,
            size: crate::layout::TOTAL_SIZE,
        };
        assert!(crate::reader::Reader::new(v, 7).is_some());
        let ub = shmobj::map_fd(dup(fd(tag::USER)), crate::user::TOTAL_SIZE, false).unwrap();
        let uw = shmobj::map_fd(dup(fd(tag::USER_RW)), crate::user::RW_SIZE, true).unwrap();
        let r = crate::user_reader::Reader::new(
            crate::layout::View {
                base: ub,
                size: crate::user::TOTAL_SIZE,
            },
            crate::layout::View {
                base: uw,
                size: crate::user::RW_SIZE,
            },
            7,
        );
        assert!(r.is_some());
    }
    for t in [tag::REGISTRY, tag::USER, tag::USER_RW] {
        publish(t, -1);
    }
    // objects that cannot be made: today's files, made before any client asks, nothing published
    crate::ffi::reset_writer_for_tests();
    crate::user_ffi::reset_writer_for_tests();
    crate::shmobj::tests::FAIL_CREATE.with(|f| f.set(true));
    // SAFETY: as above.
    unsafe {
        assert_eq!(
            crate::user_ffi::vmm_userm_create(
                user.as_ptr(),
                rw.as_ptr(),
                7,
                cm.as_ptr().cast(),
                cm.len() as u32
            ),
            1
        );
        assert_eq!(
            crate::ffi::vmm_regm_create(reg.as_ptr(), 7, cm.as_ptr().cast(), cm.len() as u32),
            1
        );
    }
    crate::shmobj::tests::FAIL_CREATE.with(|f| f.set(false));
    drop(decision);
    for n in ["vmmate-registry", "vmmate-user", "vmmate-user-rw"] {
        assert!(d.join(n).exists(), "{n}: the fallback file");
    }
    for t in [tag::REGISTRY, tag::USER, tag::USER_RW] {
        assert_eq!(fd(t), -1);
    }
    crate::ffi::reset_writer_for_tests();
    crate::user_ffi::reset_writer_for_tests();
    let _ = std::fs::remove_dir_all(&d);
}

// ---- attacks while in use (one per object)

#[cfg(target_os = "linux")]
/// The object behind `o` mapped as a client gets it, attacked through the client's descriptor.
fn attack_object(o: &shmobj::Obj, len: usize, read_only: bool) {
    let client = dup(o.fd);
    // SAFETY: a duplicate of the client descriptor (map_fd closes it).
    let c = unsafe { shmobj::map_fd(dup(client), len, !read_only) }.unwrap();
    let full = size_of(client);
    if read_only {
        let ca = c as usize;
        under_attack(o.base, c, len, move || {
            try_resize(client, full) + try_write(client, ca as *mut u8, full)
        });
    } else {
        // writers on both sides: the client writes, the server reads
        under_attack(c, o.base, len, || try_resize(client, full));
    }
    assert_eq!(size_of(client), full);
    close(&[client]);
}

#[cfg(target_os = "linux")]
#[test]
fn the_registry_mirror_cannot_be_resized_or_written_by_a_client_while_in_use() {
    let _g = lock();
    let o = create(round_up(crate::layout::TOTAL_SIZE), true).unwrap();
    let cm = crate::tests::casemap();
    // SAFETY: a fresh zeroed object of at least TOTAL_SIZE bytes.
    let w = unsafe { crate::writer::Writer::init(o.base, crate::layout::TOTAL_SIZE, 7, &cm, 1) };
    assert!(w.is_some());
    attack_object(&o, crate::layout::TOTAL_SIZE, true);
    // the header the writer made is intact
    let v = crate::layout::View {
        base: o.base,
        size: crate::layout::TOTAL_SIZE,
    };
    assert!(crate::reader::Reader::new(v, 7).is_some());
    release(&o);
}

#[cfg(target_os = "linux")]
#[test]
fn the_ring_cannot_be_resized_by_a_client_while_in_use() {
    let _g = lock();
    let o = create(round_up(crate::proto::TOTAL_SIZE), false).unwrap();
    let ring = crate::proto::Ring { base: o.base };
    ring.a64(crate::proto::H_MAGIC)
        .store(crate::proto::MAGIC, Ordering::Release);
    attack_object(&o, crate::proto::TOTAL_SIZE, false);
    assert_eq!(
        ring.a64(crate::proto::H_MAGIC).load(Ordering::Acquire),
        crate::proto::MAGIC
    );
    release(&o);
}

#[cfg(target_os = "linux")]
#[test]
fn the_user_mirror_and_its_slots_cannot_be_resized_or_written_while_in_use() {
    let _g = lock();
    let m = create(round_up(crate::user::TOTAL_SIZE), true).unwrap();
    let s = create(round_up(crate::user::RW_SIZE), false).unwrap();
    let cm = crate::tests::casemap();
    // SAFETY: fresh zeroed objects of at least their layouts' sizes.
    let w = unsafe {
        crate::user_writer::Writer::init(
            m.base,
            crate::user::TOTAL_SIZE,
            s.base,
            crate::user::RW_SIZE,
            7,
            &cm,
            1,
        )
    };
    assert!(w.is_some());
    attack_object(&m, crate::user::TOTAL_SIZE, true);
    attack_object(&s, crate::user::RW_SIZE, false);
    release(&m);
    release(&s);
}

// ---- §9: the switch agreement, each direction of a mismatch (and the registry family)

fn msg(mine: u8, server: u8) -> String {
    let (m, n) = mismatch_message(mine, server);
    String::from_utf8(m[..n].to_vec()).unwrap()
}

#[test]
fn a_switch_on_process_learns_the_wineserver_from_the_hand_off() {
    let _g = lock();
    let on = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"1"[..]);
    let reg_off = |n: &str| match n {
        "VMMATE_SRV_SHM" => Some(&b"1"[..]),
        "VMMATE_NT_OFF" => Some(&b"srv_shm_registry"[..]),
        _ => None,
    };
    let off = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"0"[..]);
    // the wineserver's side: tag 10 with its switch, tag 11 with its registry family
    let decision = shmobj::set_decision_for_tests(&off);
    assert_eq!((fd(tag::SRV_SHM_ON), fd(tag::SRV_SHM_REGISTRY)), (-1, -1));
    let decision = (decision, shmobj::set_decision_for_tests(&reg_off));
    assert!(fd(tag::SRV_SHM_ON) >= 0 && fd(tag::SRV_SHM_REGISTRY) == -1);
    let decision = (decision, shmobj::set_decision_for_tests(&on));
    let flag = fd(tag::SRV_SHM_ON);
    assert!(
        flag >= 0 && fd(tag::SRV_SHM_REGISTRY) == flag,
        "one descriptor, opened once"
    );
    // SAFETY: plain libc calls on fresh descriptors.
    let (a, b) = unsafe {
        let o = || libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
        (o(), o())
    };
    let learn = |sent: &[(u32, i32)]| {
        setup(sent);
        // SAFETY: no directory (a switch-on process never reads the marker).
        let s = unsafe { server_switch(true, core::ptr::null(), 5) };
        assert_eq!(
            FETCHES.load(Ordering::Relaxed),
            1,
            "the process's one request"
        );
        assert_eq!(shmobj::take(tag::SRV_SHM_ON), -1, "taken and closed");
        s
    };
    let both = learn(&[(tag::SRV_SHM_ON, a), (tag::SRV_SHM_REGISTRY, b)]);
    let killed = learn(&[(tag::SRV_SHM_ON, a)]);
    let none = learn(&[]);
    // client on, server off: stops
    assert!(!agree(SWITCH | REGISTRY, none));
    assert!(msg(SWITCH | REGISTRY, none).contains(
        "this process has VMMATE_SRV_SHM=1, the wineserver does not report VMMATE_SRV_SHM=1"
    ));
    // M1 scenario A: the process kills its registry family, the server does not
    assert!(!agree(SWITCH, both));
    assert!(msg(SWITCH, both).contains(
        "this process has VMMATE_SRV_SHM=1 with VMMATE_NT_OFF=srv_shm_registry, the wineserver reports VMMATE_SRV_SHM=1;"
    ));
    // M1 scenario B: the server kills it, the process does not
    assert!(!agree(SWITCH | REGISTRY, killed));
    assert!(
        msg(SWITCH | REGISTRY, killed).contains(
            "the wineserver reports VMMATE_SRV_SHM=1 with VMMATE_NT_OFF=srv_shm_registry"
        )
    );
    // agreement: both on, or both on with the kill
    assert!(agree(SWITCH | REGISTRY, both) && agree(SWITCH, killed));
    let m = msg(SWITCH | REGISTRY, none);
    assert!(m.ends_with("(wineserver -k) first\n") && m.len() < 320);
    shmobj::reset_client_for_tests();
    reset_for_tests();
    drop(decision);
    close(&[a, b]);
}

#[test]
fn a_switch_off_process_learns_an_on_wineserver_from_the_marker() {
    let _g = lock();
    let d = tmpdir("mark");
    let mut prefix = d.as_os_str().as_encoded_bytes().to_vec();
    prefix.push(b'/');
    let dir = std::ffi::CString::new(d.as_os_str().as_encoded_bytes()).unwrap();
    let mark_path = d.join(MARK_NAME);
    let learn = |start| {
        // SAFETY: a NUL-terminated directory.
        unsafe { server_switch(false, dir.as_ptr(), start) }
    };
    // no marker: off, and both off agree
    setup(&[]);
    assert_eq!(learn(77), 0);
    assert!(agree(0, learn(77)));
    // a switch-on wineserver's marker: client off, server on stops
    assert!(mark(&prefix, 77) && mark_path.is_file());
    assert_eq!(learn(77), SWITCH);
    assert_eq!(
        FETCHES.load(Ordering::Relaxed),
        0,
        "a switch-off process makes no request"
    );
    assert!(!agree(0, learn(77)));
    assert!(msg(0, learn(77)).contains(
        "this process has VMMATE_SRV_SHM unset or not 1, the wineserver reports VMMATE_SRV_SHM=1;"
    ));
    // an earlier server's marker, or none given a directory, is off
    assert_eq!(learn(78), 0);
    // SAFETY: no directory.
    assert_eq!(unsafe { server_switch(false, core::ptr::null(), 77) }, 0);
    // the same start again: nothing rewritten; a new start replaces it
    let ino =
        |p: &std::path::Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = ino(&mark_path);
    assert!(mark(&prefix, 77) && ino(&mark_path) == before);
    assert!(mark(&prefix, 79) && learn(79) == SWITCH && learn(77) == 0);
    // a symlink at the name is never followed (read as off) and is replaced by the next server
    std::fs::remove_file(&mark_path).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", &mark_path).unwrap();
    assert_eq!(learn(79), 0);
    assert!(mark(&prefix, 80));
    assert!(
        std::fs::symlink_metadata(&mark_path)
            .unwrap()
            .file_type()
            .is_file()
    );
    // A directory planted at the name cannot be replaced: mark says so (the server logs it)
    std::fs::remove_file(&mark_path).unwrap();
    std::fs::create_dir(&mark_path).unwrap();
    assert!(!mark(&prefix, 81));
    assert_eq!(learn(81), 0);
    // the server's entry: off writes nothing
    let off = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"0"[..]);
    let decision = shmobj::set_decision_for_tests(&off);
    std::fs::remove_dir(&mark_path).unwrap();
    mark_at_start(&prefix, 82);
    assert!(!mark_path.exists());
    let on = |n: &str| (n == "VMMATE_SRV_SHM").then_some(&b"1"[..]);
    let decision = (decision, shmobj::set_decision_for_tests(&on));
    mark_at_start(&prefix, 82);
    assert_eq!(learn(82), SWITCH, "written at server start");
    drop(decision);
    shmobj::reset_client_for_tests();
    std::fs::remove_dir_all(&d).unwrap();
}

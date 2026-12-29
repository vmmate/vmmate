// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON2 object tests (Linux: sealed memfds; the macOS shm object's rules are the Mac operator's,
//! docs/designs/con2-shm.md): what a process holding a client's descriptor can still do.

use super::*;

std::thread_local! {
    /// [`create`] fails on this thread (the servers' fallback to their files).
    pub static FAIL_CREATE: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// A copy of the server's descriptor, as a client gets it on its fd socket (the same open file).
pub fn dup(fd: i32) -> i32 {
    // SAFETY: plain fcntl.
    let d = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    assert!(d >= 0);
    d
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Every way to resize the object through descriptor `fd` fails; returns the attempts made.
pub fn try_resize(fd: i32, len: usize) -> usize {
    let mut n = 0;
    for size in [0, len / 2, len - PAGE, len + PAGE, len * 2] {
        // SAFETY: plain libc call on the caller's descriptor.
        let r = unsafe { libc::ftruncate(fd, size as libc::off_t) };
        assert_eq!(r, -1, "resized to {size}");
        n += 1;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain libc calls on the caller's descriptor.
        unsafe {
            assert_eq!(
                libc::fallocate(fd, 0, 0, (len * 2) as libc::off_t),
                -1,
                "grown"
            );
            assert_eq!(
                libc::fcntl(fd, libc::F_ADD_SEALS, 0),
                -1,
                "seals still open"
            );
        }
        n += 2;
    }
    // SAFETY: a zeroed stat buffer, then a plain fstat into it.
    let st = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        assert_eq!(libc::fstat(fd, &mut st), 0);
        st
    };
    assert_eq!(st.st_size as usize, len, "size changed");
    n
}

/// Every way to write the read-only object through descriptor `fd` or `mapped` (a client's
/// read-only mapping of it) fails: a writable mapping, mprotect, a read-write reopen, write(2), a
/// store (in a forked child, which must die by a signal). Returns the attempts made. The child
/// faults on purpose, so on macOS it first clears the crash exception ports it inherited (those
/// scripts/nocrash.sh's handler and ReportCrash listen on): its signal files no host-crash report.
pub fn try_write(fd: i32, mapped: *mut u8, len: usize, store: bool) -> usize {
    let mut n = 0;
    // SAFETY: plain libc calls; the forked child only stores and exits.
    unsafe {
        let first = core::ptr::read_volatile(mapped);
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
        n += 1;
        assert_eq!(
            libc::mprotect(mapped.cast(), len, libc::PROT_READ | libc::PROT_WRITE),
            -1,
            "mprotect gave write access"
        );
        n += 1;
        assert_eq!(libc::pwrite(fd, b"x".as_ptr().cast(), 1, 0), -1, "write(2)");
        n += 1;
        #[cfg(target_os = "linux")]
        {
            // zeroing pages: a hole punched through the descriptor, MADV_REMOVE through the mapping
            let punch = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
            assert_eq!(
                libc::fallocate(fd, punch, 0, len as libc::off_t),
                -1,
                "hole punched"
            );
            assert_eq!(
                libc::madvise(mapped.cast(), len, libc::MADV_REMOVE),
                -1,
                "MADV_REMOVE"
            );
            n += 2;
        }
        #[cfg(target_os = "linux")]
        {
            let path = std::format!("/proc/self/fd/{fd}\0");
            let rw = libc::open(path.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC);
            if rw >= 0 {
                // the seal holds whatever the descriptor
                let p = libc::mmap(
                    core::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    rw,
                    0,
                );
                assert_eq!(
                    p,
                    libc::MAP_FAILED,
                    "writable mapping after a read-write reopen"
                );
                assert_eq!(
                    libc::pwrite(rw, b"x".as_ptr().cast(), 1, 0),
                    -1,
                    "write(2) after reopen"
                );
                assert_eq!(errno(), libc::EPERM);
                assert_eq!(libc::ftruncate(rw, 0), -1, "resize after reopen");
                let punch = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
                assert_eq!(
                    libc::fallocate(rw, punch, 0, len as libc::off_t),
                    -1,
                    "hole punched after reopen"
                );
                libc::close(rw);
            }
            n += 1;
        }
        assert_eq!(
            core::ptr::read_volatile(mapped),
            first,
            "the object changed"
        );
        if !store {
            return n;
        }
        let before = core::ptr::read_volatile(mapped);
        let pid = libc::fork();
        if pid == 0 {
            #[cfg(target_os = "macos")]
            if quiet_crash_ports() != 0 {
                libc::_exit(3);
            }
            core::ptr::write_volatile(mapped, before ^ 0xff);
            libc::_exit(0);
        }
        assert!(pid > 0);
        let mut status = 0;
        assert_eq!(libc::waitpid(pid, &mut status, 0), pid);
        assert!(
            libc::WIFSIGNALED(status)
                && matches!(libc::WTERMSIG(status), libc::SIGSEGV | libc::SIGBUS),
            "a store through the read-only mapping did not fault: {status:#x} (exit 3: the child's \
             crash exception ports were not cleared)"
        );
        assert_eq!(core::ptr::read_volatile(mapped), before);
        n += 1;
    }
    n
}

/// Clears this task's EXC_CRASH and EXC_CORPSE_NOTIFY ports (the mask VMMate's hostcrash handler
/// registers; EXC_MASK_ALL holds neither), so a fault still ends the process by its signal but
/// nobody files a report for it. The kernel's return code (0: done).
#[cfg(target_os = "macos")]
fn quiet_crash_ports() -> i32 {
    // Under scripts/nocrash.sh the inherited ports are vmmate's crash handler, which files no
    // report; null ports hand the crash to ReportCrash (macOS 27: a forked
    // null-port child got an .ips bare and under nocrash.sh, one keeping nocrash's ports none).
    if std::env::var_os("VMMATE_NOCRASH_ACTIVE").is_some() {
        return 0;
    }
    const EXC_MASK_CRASH: u32 = 1 << 10;
    const EXC_MASK_CORPSE_NOTIFY: u32 = 1 << 13;
    const EXCEPTION_DEFAULT: i32 = 1;
    #[cfg(target_arch = "aarch64")]
    const THREAD_STATE_NONE: i32 = 5; // mach/arm/thread_status.h
    #[cfg(target_arch = "x86_64")]
    const THREAD_STATE_NONE: i32 = 13; // mach/i386/thread_status.h
    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_set_exception_ports(
            task: u32,
            mask: u32,
            port: u32,
            behavior: i32,
            flavor: i32,
        ) -> i32;
    }
    // SAFETY: a Mach call on our own task; MACH_PORT_NULL (0) clears the ports of the mask.
    unsafe {
        task_set_exception_ports(
            mach_task_self_,
            EXC_MASK_CRASH | EXC_MASK_CORPSE_NOTIFY,
            0,
            EXCEPTION_DEFAULT,
            THREAD_STATE_NONE,
        )
    }
}

#[test]
fn a_client_descriptor_cannot_resize_an_object() {
    let o = create(4 * PAGE, false).expect("object");
    // SAFETY: the descriptor is the test's own copy.
    let c = unsafe { map_fd(dup(o.fd), o.len, true) }.expect("client mapping");
    // SAFETY: both mappings hold 4 pages.
    unsafe {
        c.add(3 * PAGE).write_volatile(7);
        assert_eq!(o.base.add(3 * PAGE).read_volatile(), 7);
    }
    let attacker = dup(o.fd);
    assert!(try_resize(attacker, o.len) >= 5);
    // SAFETY: still mapped, and every byte is still there.
    unsafe {
        assert_eq!(c.add(3 * PAGE + PAGE - 1).read_volatile(), 0);
        assert_eq!(o.base.add(3 * PAGE).read_volatile(), 7);
        libc::close(attacker);
    }
}

#[test]
fn a_read_only_object_gives_no_way_to_write() {
    let o = create(2 * PAGE, true).expect("object");
    // SAFETY: the server's own mapping is writable.
    unsafe { o.base.write_volatile(0x5a) };
    // SAFETY: the test's own copies.
    unsafe {
        assert!(
            map_fd(dup(o.fd), o.len, true).is_none(),
            "a writable client mapping"
        );
    }
    // SAFETY: the test's own copy.
    let c = unsafe { map_fd(dup(o.fd), o.len, false) }.expect("read-only mapping");
    // SAFETY: the client's mapping holds 2 pages.
    assert_eq!(unsafe { c.read_volatile() }, 0x5a);
    let attacker = dup(o.fd);
    assert!(try_write(attacker, c, o.len, true) >= 4);
    assert!(try_resize(attacker, o.len) >= 5);
    // SAFETY: the server still writes and the client still sees it.
    unsafe {
        o.base.add(PAGE).write_volatile(9);
        assert_eq!(c.add(PAGE).read_volatile(), 9);
        libc::close(attacker);
    }
}

#[test]
fn objects_are_whole_pages_and_handed_out_by_tag() {
    assert!(create(PAGE + 1, false).is_none());
    assert!(create(0, true).is_none());
    assert_eq!(vmm_shared_fd(0), -1);
    assert_eq!(vmm_shared_fd(tag::MAX + 1), -1);
    // SAFETY: -1 is refused before any call.
    assert!(unsafe { map_fd(-1, PAGE, false) }.is_none());
    let o = create(PAGE, false).expect("object");
    // SAFETY: an object of one page cannot be mapped as two.
    assert!(unsafe { map_fd(dup(o.fd), 2 * PAGE, true) }.is_none());
}

/// macOS (the Mac operator runs these through light-build; docs/designs/con2-shm.md §8): the POSIX
/// shm object's own rules, which the Linux tests above cannot show.
#[cfg(target_os = "macos")]
mod mac {
    use super::*;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn mach_vm_protect(task: u32, addr: u64, size: u64, set_max: i32, prot: i32) -> i32;
        fn mach_vm_remap(
            target: u32,
            addr: *mut u64,
            size: u64,
            mask: u64,
            flags: i32,
            src_task: u32,
            src: u64,
            copy: i32,
            cur: *mut i32,
            max: *mut i32,
            inherit: u32,
        ) -> i32;
        fn mach_vm_deallocate(task: u32, addr: u64, size: u64) -> i32;
        fn mach_make_memory_entry_64(
            task: u32,
            size: *mut u64,
            offset: u64,
            permission: i32,
            handle: *mut u32,
            parent: u32,
        ) -> i32;
    }
    const VM_PROT_READ: i32 = 1;
    const VM_PROT_WRITE: i32 = 2;
    const VM_PROT_COPY: i32 = 0x10;
    const MAP_MEM_VM_SHARE: i32 = 0x0040_0000;
    const VM_FLAGS_ANYWHERE: i32 = 1;
    const VM_INHERIT_SHARE: u32 = 0;
    /// bsd/sys/mman.h (macOS 14 and later; older kernels answer EINVAL)
    const MADV_ZERO: i32 = 11;

    #[test]
    fn a_sized_shm_object_never_resizes_and_its_read_only_descriptor_never_writes() {
        let o = create(2 * PAGE, true).expect("object");
        // SAFETY: the server's writable mapping.
        unsafe { o.base.write_volatile(0x42) };
        let fd = dup(o.fd);
        // SAFETY: the test's own copy.
        let c = unsafe { map_fd(dup(o.fd), o.len, false) }.expect("read-only mapping");
        // SAFETY: plain libc and Mach calls on the test's own descriptor and mapping.
        unsafe {
            assert_eq!(libc::ftruncate(fd, 0), -1);
            assert_eq!(
                errno(),
                libc::EINVAL,
                "pshm_truncate: one ftruncate per object"
            );
            let p = libc::mmap(
                core::ptr::null_mut(),
                o.len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
            assert_eq!(p, libc::MAP_FAILED);
            assert_eq!(
                errno(),
                libc::EPERM,
                "pshm_mmap: no PROT_WRITE without FWRITE"
            );
            assert_eq!(
                libc::mprotect(c.cast(), o.len, libc::PROT_READ | libc::PROT_WRITE),
                -1
            );
            let path = std::format!("/dev/fd/{fd}\0");
            // refused: EBADF (macOS refuses a POSIX shm descriptor through
            // /dev/fd before dupfdopen's mode check, which would say EACCES)
            assert_eq!(libc::open(path.as_ptr().cast(), libc::O_RDWR), -1);
            let e = errno();
            assert!(
                e == libc::EBADF || e == libc::EACCES,
                "/dev/fd: no writable reopen, errno {e}"
            );
            let task = mach_task_self_;
            let mut size = o.len as u64;
            let mut entry = 0u32;
            assert_ne!(
                mach_make_memory_entry_64(
                    task,
                    &mut size,
                    c as u64,
                    VM_PROT_READ | VM_PROT_WRITE | MAP_MEM_VM_SHARE,
                    &mut entry,
                    0
                ),
                0,
                "a writable memory entry of a read-only mapping"
            );
            // VM_PROT_COPY gives this process a private copy: the object is unchanged
            if mach_vm_protect(
                task,
                c as u64,
                PAGE as u64,
                0,
                VM_PROT_READ | VM_PROT_WRITE | VM_PROT_COPY,
            ) == 0
            {
                c.write_volatile(0x99);
            }
            // raising the maximum protection
            assert_ne!(
                mach_vm_protect(
                    task,
                    c as u64,
                    o.len as u64,
                    1,
                    VM_PROT_READ | VM_PROT_WRITE
                ),
                0,
                "mach_vm_protect raised the maximum protection"
            );
            // a shared remap keeps the source's maximum: still read-only
            let (mut at, mut cur, mut max) = (0u64, 0i32, 0i32);
            if mach_vm_remap(
                task,
                &mut at,
                o.len as u64,
                0,
                VM_FLAGS_ANYWHERE,
                task,
                c as u64,
                0,
                &mut cur,
                &mut max,
                VM_INHERIT_SHARE,
            ) == 0
            {
                assert_eq!(max & VM_PROT_WRITE, 0, "a remap with write in its maximum");
                assert_ne!(
                    mach_vm_protect(task, at, o.len as u64, 0, VM_PROT_READ | VM_PROT_WRITE),
                    0
                );
                mach_vm_deallocate(task, at, o.len as u64);
            }
            // zeroing pages of a read-only entry
            libc::madvise(c.cast(), o.len, MADV_ZERO);
            libc::madvise(c.cast(), o.len, libc::MADV_FREE_REUSABLE);
            assert_eq!(o.base.read_volatile(), 0x42, "the object changed");
            libc::close(fd);
        }
        let d = create(PAGE, false).expect("object");
        let a = dup(d.fd);
        // SAFETY: plain libc calls on the test's descriptor.
        unsafe {
            assert_eq!(libc::ftruncate(a, 0), -1);
            assert_eq!(libc::ftruncate(a, 4 * PAGE as libc::off_t), -1);
            libc::close(a);
        }
    }
}

// ---------------------------------------------------------------- CON3 (docs/designs/con3-srv-shm.md)

static MASKS: std::sync::Mutex<std::vec::Vec<u32>> = std::sync::Mutex::new(std::vec::Vec::new());

/// A stand-in for ntdll's fetch: records the mask and "receives" a fresh object per asked tag.
extern "C" fn fake_fetch(mask: u32) -> u32 {
    MASKS.lock().unwrap().push(mask);
    let mut sent = 0;
    for t in [tag::HANDLES, tag::VIEWS, tag::BELL] {
        if mask & tag::bit(t) != 0 {
            vmm_shared_fd_put(t, dup(create(PAGE, false).expect("object").fd));
            sent |= tag::bit(t);
        }
    }
    sent
}

/// The client stash is process-wide: tests that use it hold obj's TEST_LOCK.
#[test]
fn a_process_fetches_once_and_every_descriptor_is_taken_or_closed() {
    // the hook and the stash are process-wide; obj's CON3 client tests use them too
    let _g = crate::obj::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reset_client();
    // no hook (a process without the glue): nothing happens
    fetch_once(true);
    assert_eq!(take(tag::HANDLES), -1);
    reset_client();
    vmm_shared_fds_hook(Some(fake_fetch));
    fetch_once(true);
    fetch_once(true);
    vmm_shared_fds_ensure(tag::bit(tag::CONRING_HDR) | tag::bit(tag::CONRING_DATA));
    {
        let m = MASKS.lock().unwrap();
        assert_eq!(m.len(), 1, "one request per process: {m:?}");
        assert_eq!(m[0] & 0x1c, 0x1c, "handles, views and the bell in one mask");
        assert_ne!(m[0] & tag::bit(tag::SRV_WORDS), 0, "and the server's words");
    }
    let h = take(tag::HANDLES);
    assert!(h >= 0);
    assert_eq!(take(tag::HANDLES), -1, "taken once");
    // SAFETY: the test's own descriptor, a sealed one-page object.
    assert!(unsafe { map_fd(h, PAGE, true) }.is_some());
    // a second descriptor for a stashed tag and one for an unknown tag are closed, never kept (other
    // tests open descriptors meanwhile, so a closed number is not checked by its reuse)
    let v = take(tag::VIEWS);
    assert!(v >= 0);
    vmm_shared_fd_put(tag::VIEWS, v);
    vmm_shared_fd_put(tag::VIEWS, dup(create(PAGE, false).expect("object").fd));
    vmm_shared_fd_put(tag::MAX + 1, dup(create(PAGE, false).expect("object").fd));
    assert_eq!(take(tag::VIEWS), v, "the first one stays");
    vmm_shared_fd_put(tag::VIEWS, v);
    vmm_shared_fds_close();
    assert_eq!(take(tag::VIEWS), -1, "closed at the end of setup");
    assert_eq!(take(tag::BELL), -1);
    reset_client();
}

/// The pipe's flags, and that a client's copy of the write end cannot read. That is all this shows on
/// Linux: there a process can reopen `/proc/self/fd/<write end>` read-only and get a working read
/// end. On macOS `/dev/fd` refuses a mode the descriptor lacks (`dupfdopen`):
/// [`a_client_cannot_reopen_the_bell_for_reading`], run by the Mac operator.
#[test]
fn the_doorbell_pipe_rings_only_one_way() {
    let (r, w) = bell_pipe().expect("pipe");
    let c = dup(w);
    // SAFETY: plain libc calls on the test's descriptors.
    unsafe {
        for fd in [r, w] {
            assert_ne!(libc::fcntl(fd, libc::F_GETFL) & libc::O_NONBLOCK, 0);
            assert_ne!(libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC, 0);
        }
        let mut b = [0u8; 4];
        assert_eq!(
            libc::read(c, b.as_mut_ptr().cast(), 4),
            -1,
            "a client drains the bell"
        );
        assert_eq!(libc::write(c, b"x".as_ptr().cast(), 1), 1);
        assert_eq!(libc::read(r, b.as_mut_ptr().cast(), 4), 1);
        assert_eq!(
            libc::read(r, b.as_mut_ptr().cast(), 4),
            -1,
            "empty: no block"
        );
        assert_eq!(errno(), libc::EAGAIN);
        for fd in [r, w, c] {
            libc::close(fd);
        }
    }
}

/// A writable object: a read-write reopen through /proc (what a process holding a client's
/// descriptor can do on Linux) still cannot resize it.
#[cfg(target_os = "linux")]
pub fn try_resize_reopened(fd: i32, len: usize) -> usize {
    let p = std::format!("/proc/self/fd/{fd}\0");
    // SAFETY: a NUL-terminated path.
    let rw = unsafe { libc::open(p.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC) };
    assert!(rw >= 0, "reopen");
    let n = try_resize(rw, len);
    // SAFETY: the test's descriptor.
    unsafe { libc::close(rw) };
    n
}

/// macOS: a client's copy of the doorbell's write end cannot be reopened for reading through
/// `/dev/fd` (`dupfdopen` refuses a mode the descriptor lacks), so no client can drain the bell.
#[cfg(target_os = "macos")]
#[test]
fn a_client_cannot_reopen_the_bell_for_reading() {
    let (r, w) = bell_pipe().expect("pipe");
    let c = dup(w);
    let p = std::format!("/dev/fd/{c}\0");
    // SAFETY: a NUL-terminated path; the test's descriptors.
    unsafe {
        let fd = libc::open(p.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        assert_eq!(fd, -1, "a read end from the write end");
        assert_eq!(errno(), libc::EACCES);
        for fd in [r, w, c] {
            libc::close(fd);
        }
    }
}

/// macOS: an object the size of K2's mirror (193 MiB) is made, sized once and mapped.
#[cfg(target_os = "macos")]
#[test]
fn a_mirror_sized_object_is_sized_once() {
    let len = crate::obj::layout::TOTAL_SIZE;
    let o = create(len, false).expect("193 MiB object");
    // SAFETY: the test's own copy; the last byte of both mappings.
    unsafe {
        let c = map_fd(dup(o.fd), len, true).expect("client mapping");
        c.add(len - 1).write_volatile(3);
        assert_eq!(o.base.add(len - 1).read_volatile(), 3);
        assert_eq!(libc::ftruncate(o.fd, (len / 2) as libc::off_t), -1);
        assert_eq!(errno(), libc::EINVAL);
    }
}

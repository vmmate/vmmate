// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Process creation without a fork (patch 0043).
//!
//! Wine's `spawn_process` forked an intermediate copy of the whole creating process (~4-5 ms
//! under Rosetta, more for a large parent and under load), which forked again (patch 0027
//! made that second step a `posix_spawn`) and exited, so the new process was reparented to
//! launchd and never became a zombie of a long-lived parent. Here the creating process starts
//! the loader itself with one `posix_spawn` (~1 ms): everything the intermediate set up in its
//! copy (standard descriptors, closed descriptors, the current directory, a new session, the
//! environment changes, SIGPIPE back to its default) is expressed as spawn attributes, file
//! actions and an environment vector built here, so the parent's own state is never touched.
//!
//! The new process is then a Unix child of its creator, so this module also reaps it: a
//! reaper thread (started on the first spawn, all signals blocked, blocked in `kevent` with
//! nothing to do: zero cost at rest) waits on a kqueue for `NOTE_EXIT` of exactly the pids it
//! started and collects each one's status. Pids it did not start are never waited for. When
//! the creator exits first, its children are reparented to launchd as before.
//!
//! The environment vector is built with pointers only (no string is copied) in a private
//! anonymous mapping, so nothing here allocates through malloc.

use crate::host::kq;
use core::ffi::c_char;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

/// `VmmSpawn::flags`: start the process in a new session (`setsid()`), process group = pid.
pub const NEW_SESSION: i32 = 1;
/// `VmmSpawn::flags`: `_POSIX_SPAWN_DISABLE_ASLR` (the preloader's candidates).
pub const DISABLE_ASLR: i32 = 2;
/// `VmmSpawn::flags`: the child's 2 is `stderr_fd` (else the creator's 2). Patch 0086: a detached
/// child does not keep its creator's stderr pipe open.
pub const STDERR_FD: i32 = 4;

use crate::host::{POSIX_SPAWN_DISABLE_ASLR, POSIX_SPAWN_SETSID};

unsafe extern "C" {
    fn posix_spawn_file_actions_addfchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}
use crate::host::posix_spawnattr_set_4k_page_size_np;

/// K5.7 (docs/designs/k5-sections.md §21): a child whose environment has `VMMATE_PAGE_4K=1` is
/// started with 4 KiB pages when this process runs with them (so the engine has the entitlement):
/// the loader otherwise starts at 16 KiB and replaces itself with a 4 KiB copy (arm64 patch 0012),
/// a second exec per process. When the attribute cannot be set, the child does that as before.
/// `VMMATE_SPAWN_4K=0` in this process's environment turns it off.
///
/// # Safety
/// `at` is an initialised attribute set; `env` a null-terminated vector of C strings.
pub(crate) unsafe fn start_4k(at: *mut libc::posix_spawnattr_t, env: *const *const c_char) {
    // SAFETY: plain libc calls; caller contract on `env`.
    unsafe {
        if libc::sysconf(libc::_SC_PAGESIZE) != 0x1000 {
            return;
        }
        let off = libc::getenv(c"VMMATE_SPAWN_4K".as_ptr());
        if !off.is_null() && core::ffi::CStr::from_ptr(off).to_bytes() == b"0" {
            return;
        }
        if wants_4k(env) {
            posix_spawnattr_set_4k_page_size_np(at);
        }
    }
}

/// Whether `env` holds exactly `VMMATE_PAGE_4K=1` (the loader's test).
///
/// # Safety
/// `env` is a null-terminated vector of C strings.
pub(crate) unsafe fn wants_4k(env: *const *const c_char) -> bool {
    let mut i = 0;
    loop {
        // SAFETY: caller contract.
        let e = unsafe { *env.add(i) };
        if e.is_null() {
            return false;
        }
        // SAFETY: a C string of the vector.
        let b = unsafe { core::ffi::CStr::from_ptr(e) }.to_bytes();
        if let Some(v) = b.strip_prefix(b"VMMATE_PAGE_4K=") {
            // the first definition is the one getenv finds
            return v == b"1";
        }
        i += 1;
    }
}

/// What `spawn_process`'s intermediate child used to set up before starting the loader.
#[repr(C)]
pub struct VmmSpawn {
    /// Loader candidates, tried in order; NULL-terminated.
    pub paths: *const *const c_char,
    /// The loader's arguments; `argv[0]` is set to each candidate in turn. NULL-terminated.
    pub argv: *mut *const c_char,
    /// Base environment (the creator's `environ`); NULL-terminated.
    pub envp: *const *const c_char,
    /// Changes to `envp`, applied in order as `putenv` ("NAME=value": replaced in place or
    /// appended) and `unsetenv` ("NAME": every entry of that name removed). NULL-terminated.
    pub env_set: *const *const c_char,
    /// Descriptor for the child's 0 and 1; -1 = `/dev/null`.
    pub stdin_fd: i32,
    pub stdout_fd: i32,
    /// Closed in the child after the standard descriptors are set, in order; -1 = none.
    pub close_fds: [i32; 2],
    /// The child's current directory (closed in the child afterwards); -1 = the creator's.
    pub cwd_fd: i32,
    /// [`NEW_SESSION`], [`DISABLE_ASLR`], [`STDERR_FD`].
    pub flags: i32,
    /// Descriptor for the child's 2 with [`STDERR_FD`].
    pub stderr_fd: i32,
}

/// Number of entries before the NULL terminator.
///
/// # Safety
/// `v` is NULL or a NULL-terminated pointer vector.
pub(crate) unsafe fn count(v: *const *const c_char) -> usize {
    let mut n = 0;
    if v.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    while unsafe { !(*v.add(n)).is_null() } {
        n += 1;
    }
    n
}

/// Length of the name part of `s` ("NAME=value" or "NAME") and whether it has a value.
///
/// # Safety
/// `s` is NUL-terminated.
unsafe fn name_len(s: *const c_char) -> (usize, bool) {
    let mut i = 0;
    loop {
        // SAFETY: caller contract, stops at NUL.
        match unsafe { *s.add(i) } as u8 {
            0 => return (i, false),
            b'=' => return (i, true),
            _ => i += 1,
        }
    }
}

/// Whether entry `e` ("NAME=value") has the name `s[..n]`.
///
/// # Safety
/// Both are NUL-terminated; `s` has at least `n` bytes before its NUL.
unsafe fn same_name(e: *const c_char, s: *const c_char, n: usize) -> bool {
    // SAFETY: caller contract; `e` is read up to its NUL or n + 1 bytes.
    unsafe {
        for i in 0..n {
            let c = *e.add(i);
            if c == 0 || c != *s.add(i) {
                return false;
            }
        }
        *e.add(n) as u8 == b'='
    }
}

/// Apply `set` to `env[..len]` (capacity for every addition, plus the terminator); new length.
///
/// # Safety
/// `env` holds `len + count(set) + 1` slots; every pointer is NUL-terminated.
pub unsafe fn apply_env(
    env: *mut *const c_char,
    mut len: usize,
    set: *const *const c_char,
) -> usize {
    // SAFETY: caller contract.
    unsafe {
        for k in 0..count(set) {
            let s = *set.add(k);
            let (n, has_value) = name_len(s);
            if n == 0 {
                continue;
            }
            if has_value {
                match (0..len).find(|&i| same_name(*env.add(i), s, n)) {
                    Some(i) => *env.add(i) = s,
                    None => {
                        *env.add(len) = s;
                        len += 1;
                    }
                }
            } else {
                let mut w = 0;
                for r in 0..len {
                    let e = *env.add(r);
                    if !same_name(e, s, n) {
                        *env.add(w) = e;
                        w += 1;
                    }
                }
                len = w;
            }
        }
        *env.add(len) = ptr::null();
        len
    }
}

/// Anonymous private mapping of `bytes`, or NULL.
fn map(bytes: usize) -> *mut u8 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        ptr::null_mut()
    } else {
        p.cast()
    }
}

/// The reaper's kqueue: -1 not started, -2 could not be started.
static REAPER_KQ: AtomicI32 = AtomicI32::new(-1);
/// Children started (for the `+spawn` trace and the probe).
static STARTED: AtomicU64 = AtomicU64::new(0);
/// Children reaped by the reaper thread.
static REAPED: AtomicU64 = AtomicU64::new(0);

fn errno() -> i32 {
    crate::host::errno()
}

/// Collect `pid`'s exit status (blocking until it has exited).
fn reap(pid: libc::pid_t) {
    let mut st = 0;
    // SAFETY: waits for exactly this child.
    while unsafe { libc::waitpid(pid, &mut st, 0) } < 0 && errno() == libc::EINTR {}
    REAPED.fetch_add(1, Ordering::Relaxed);
}

extern "C" fn reaper_main(arg: *mut libc::c_void) -> *mut libc::c_void {
    let kq = arg as usize as i32;
    crate::host::set_thread_name(c"vmmate-reaper");
    loop {
        // SAFETY: zeroed kevent structs are valid output buffers.
        let mut ev: [kq::kevent; 8] = unsafe { core::mem::zeroed() };
        // SAFETY: waiting on our own kqueue.
        let n = unsafe { kq::kevent(kq, ptr::null(), 0, ev.as_mut_ptr(), 8, ptr::null()) };
        if n < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return ptr::null_mut();
        }
        for e in &ev[..n as usize] {
            if e.filter == kq::EVFILT_PROC && e.fflags & kq::NOTE_EXIT != 0 {
                reap(e.ident as libc::pid_t);
                crate::spare::exited(e.ident as libc::pid_t);
            } else if e.filter == kq::EVFILT_USER
                && e.ident == SPARE_EVENT
                && let Some(pid) = crate::spare::start()
            {
                watch(kq, pid);
            }
        }
    }
}

/// The reaper's kqueue, starting it on first use; -1 if it cannot run.
fn reaper() -> i32 {
    let kq = REAPER_KQ.load(Ordering::Acquire);
    if kq != -1 {
        return if kq < 0 { -1 } else { kq };
    }
    // SAFETY: a new kqueue, a detached thread started with every signal blocked (Wine's
    // handlers expect a Wine thread), then the caller's mask restored.
    unsafe {
        let q = kq::kqueue();
        if q < 0 {
            return -1;
        }
        libc::fcntl(q, libc::F_SETFD, libc::FD_CLOEXEC);
        // the creator's "start a spare" requests (patch 0045, spare.rs)
        let mut ue: kq::kevent = core::mem::zeroed();
        ue.ident = SPARE_EVENT;
        ue.filter = kq::EVFILT_USER;
        ue.flags = kq::EV_ADD | kq::EV_CLEAR;
        kq::kevent(q, &ue, 1, ptr::null_mut(), 0, ptr::null());
        if REAPER_KQ
            .compare_exchange(-1, q, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            libc::close(q);
            return reaper();
        }
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        let mut attr: libc::pthread_attr_t = core::mem::zeroed();
        libc::pthread_attr_init(&mut attr);
        libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
        libc::pthread_attr_setstacksize(&mut attr, 256 << 10);
        let mut t: libc::pthread_t = core::mem::zeroed();
        let ok =
            libc::pthread_create(&mut t, &attr, reaper_main, q as usize as *mut libc::c_void) == 0;
        libc::pthread_attr_destroy(&mut attr);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, ptr::null_mut());
        if !ok {
            // Another thread may already have registered with it; it keeps the kqueue, which
            // only means those children are collected by launchd after the creator exits.
            REAPER_KQ.store(-2, Ordering::Release);
            return -1;
        }
        q
    }
}

/// `EVFILT_USER` ident of the reaper's "start a spare" event.
const SPARE_EVENT: usize = 0x5350;

/// Ask the reaper thread to start a spare ([`crate::spare::start`]); false if it cannot run.
pub(crate) fn trigger_spare() -> bool {
    let kq = reaper();
    if kq < 0 {
        return false;
    }
    // SAFETY: triggering a user event on our own kqueue.
    unsafe {
        let mut ev: kq::kevent = core::mem::zeroed();
        ev.ident = SPARE_EVENT;
        ev.filter = kq::EVFILT_USER;
        ev.fflags = kq::NOTE_TRIGGER;
        kq::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null()) == 0
    }
}

/// Hand `pid` to the reaper.
fn watch(kq: i32, pid: libc::pid_t) {
    // SAFETY: registering a process filter on our own kqueue.
    unsafe {
        let mut ev: kq::kevent = core::mem::zeroed();
        ev.ident = pid as usize;
        ev.filter = kq::EVFILT_PROC;
        ev.flags = kq::EV_ADD | kq::EV_ONESHOT;
        ev.fflags = kq::NOTE_EXIT;
        if kq::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null()) < 0 {
            // ESRCH: it has already exited; collect it now.
            reap(pid);
        }
    }
}

/// Start the loader as described by `req` (see [`VmmSpawn`]); 0 and the pid, or the error
/// of the last candidate (nothing was started; the caller may fall back to Wine's way).
///
/// # Safety
/// `req` and every pointer in it follow [`VmmSpawn`]'s contract.
pub unsafe fn spawn(req: &VmmSpawn, pid_out: &mut i32) -> i32 {
    let kq = reaper();
    if kq < 0 {
        return libc::EAGAIN;
    }
    // SAFETY: caller contract for every pointer; all libc objects are initialised before use
    // and destroyed on every path.
    unsafe {
        let n_env = count(req.envp);
        let n_set = count(req.env_set);
        let bytes = ((n_env + n_set + 1) * size_of::<*const c_char>()).next_multiple_of(16384);
        let env = map(bytes) as *mut *const c_char;
        if env.is_null() {
            return libc::ENOMEM;
        }
        ptr::copy_nonoverlapping(req.envp, env, n_env);
        apply_env(env, n_env, req.env_set);

        let mut fa: libc::posix_spawn_file_actions_t = core::mem::zeroed();
        let mut at: libc::posix_spawnattr_t = core::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut fa);
        libc::posix_spawnattr_init(&mut at);
        let mut err = 0;
        // The standard descriptors as set_stdio_fd() set them: stdin first, then stdout.
        let devnull = c"/dev/null".as_ptr();
        if req.stdin_fd == -1 {
            err |= libc::posix_spawn_file_actions_addopen(&mut fa, 0, devnull, libc::O_RDWR, 0);
        } else if req.stdin_fd != 0 {
            err |= libc::posix_spawn_file_actions_adddup2(&mut fa, req.stdin_fd, 0);
        }
        if req.stdout_fd == -1 {
            err |= if req.stdin_fd == -1 {
                libc::posix_spawn_file_actions_adddup2(&mut fa, 0, 1)
            } else {
                libc::posix_spawn_file_actions_addopen(&mut fa, 1, devnull, libc::O_RDWR, 0)
            };
        } else if req.stdout_fd != 1 {
            err |= libc::posix_spawn_file_actions_adddup2(&mut fa, req.stdout_fd, 1);
        }
        if req.flags & STDERR_FD != 0 && req.stderr_fd >= 0 && req.stderr_fd != 2 {
            err |= libc::posix_spawn_file_actions_adddup2(&mut fa, req.stderr_fd, 2);
        }
        let mut closed = [-1i32; 3];
        for (k, &fd) in req.close_fds.iter().chain([req.cwd_fd].iter()).enumerate() {
            if k == 2 && fd != -1 {
                err |= posix_spawn_file_actions_addfchdir_np(&mut fa, fd);
            }
            if fd >= 0 && !closed.contains(&fd) {
                err |= libc::posix_spawn_file_actions_addclose(&mut fa, fd);
                closed[k] = fd;
            }
        }
        let mut flags = libc::POSIX_SPAWN_SETSIGDEF as libc::c_short;
        if req.flags & NEW_SESSION != 0 {
            flags |= POSIX_SPAWN_SETSID;
        }
        if req.flags & DISABLE_ASLR != 0 {
            flags |= POSIX_SPAWN_DISABLE_ASLR;
        }
        let mut def: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut def);
        libc::sigaddset(&mut def, libc::SIGPIPE);
        err |= libc::posix_spawnattr_setsigdefault(&mut at, &def);
        err |= libc::posix_spawnattr_setflags(&mut at, flags);
        start_4k(&mut at, env);

        let mut ret = if err != 0 { libc::EINVAL } else { libc::ENOENT };
        if err == 0 {
            let mut i = 0;
            loop {
                let path = *req.paths.add(i);
                if path.is_null() {
                    break;
                }
                *req.argv = path;
                let mut pid: libc::pid_t = 0;
                ret = libc::posix_spawn(&mut pid, path, &fa, &at, req.argv.cast(), env.cast());
                if ret == 0 {
                    STARTED.fetch_add(1, Ordering::Relaxed);
                    watch(kq, pid);
                    *pid_out = pid;
                    break;
                }
                i += 1;
            }
        }
        libc::posix_spawnattr_destroy(&mut at);
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::munmap(env.cast(), bytes);
        ret
    }
}

/// Children started and reaped so far (`+spawn` trace).
pub fn counts() -> (u64, u64) {
    (
        STARTED.load(Ordering::Relaxed),
        REAPED.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    #[test]
    fn four_k_follows_the_loaders_test() {
        let check = |vars: &[&str]| {
            let v: Vec<CString> = vars.iter().map(|s| CString::new(*s).unwrap()).collect();
            let mut p: Vec<*const c_char> = v.iter().map(|s| s.as_ptr()).collect();
            p.push(ptr::null());
            // SAFETY: a null-terminated vector of live C strings.
            unsafe { wants_4k(p.as_ptr()) }
        };
        assert!(check(&["A=1", "VMMATE_PAGE_4K=1"]));
        assert!(!check(&["VMMATE_PAGE_4K=0"]));
        assert!(
            !check(&["VMMATE_PAGE_4K=11", "VMMATE_PAGE_4K=1"]),
            "getenv takes the first"
        );
        assert!(!check(&["VMMATE_PAGE_4KX=1"]));
        assert!(!check(&[]));
    }

    fn run_env(base: &[&str], set: &[&str]) -> Vec<String> {
        let b: Vec<CString> = base.iter().map(|s| CString::new(*s).unwrap()).collect();
        let s: Vec<CString> = set.iter().map(|s| CString::new(*s).unwrap()).collect();
        let mut bp: Vec<*const c_char> = b.iter().map(|c| c.as_ptr()).collect();
        bp.push(ptr::null());
        let mut sp: Vec<*const c_char> = s.iter().map(|c| c.as_ptr()).collect();
        sp.push(ptr::null());
        let mut env = vec![ptr::null(); b.len() + s.len() + 1];
        env[..b.len()].copy_from_slice(&bp[..b.len()]);
        // SAFETY: `env` has b.len() + s.len() + 1 slots (enough for every addition and the NULL); all strings are live CStrings.
        let n = unsafe { apply_env(env.as_mut_ptr(), b.len(), sp.as_ptr()) };
        assert!(env[n].is_null());
        env[..n]
            .iter()
            // SAFETY: every env[..n] entry is one of the live NUL-terminated CStrings of `b` or `s`.
            .map(|p| unsafe { CStr::from_ptr(*p) }.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn env_changes_like_putenv_and_unsetenv() {
        assert_eq!(
            run_env(
                &["A=1", "WINEDEBUG=x", "AB=2", "B=3"],
                &["WINEDEBUG=-all", "C=4", "A", "D=", "AB=5"]
            ),
            ["WINEDEBUG=-all", "AB=5", "B=3", "C=4", "D="]
        );
        // A name is matched whole: "A" never matches "AB=...", "A=" sets an empty value.
        assert_eq!(run_env(&["AB=1"], &["A=", "A"]), ["AB=1"]);
        assert_eq!(run_env(&[], &["X=1", "X=2"]), ["X=2"]);
        assert_eq!(run_env(&["X=1", "X=2"], &["X"]), Vec::<String>::new());
        assert_eq!(run_env(&["X=1"], &["=bad", ""]), ["X=1"]);
    }

    fn spawn_sh(script: &str, stdin_fd: i32, stdout_fd: i32, cwd_fd: i32, flags: i32) -> i32 {
        spawn_sh_err(script, stdin_fd, stdout_fd, cwd_fd, flags, -1)
    }

    fn spawn_sh_err(
        script: &str,
        stdin_fd: i32,
        stdout_fd: i32,
        cwd_fd: i32,
        flags: i32,
        stderr_fd: i32,
    ) -> i32 {
        let sh = CString::new("/bin/sh").unwrap();
        let c = CString::new("-c").unwrap();
        let s = CString::new(script).unwrap();
        let paths = [c"/nonexistent/loader".as_ptr(), sh.as_ptr(), ptr::null()];
        let mut argv = [ptr::null(), c.as_ptr(), s.as_ptr(), ptr::null()];
        let env_base = [c"KEEP=1".as_ptr(), c"DROP=1".as_ptr(), ptr::null()];
        let set = [c"DROP".as_ptr(), c"NEW=yes".as_ptr(), ptr::null()];
        let req = VmmSpawn {
            paths: paths.as_ptr(),
            argv: argv.as_mut_ptr(),
            envp: env_base.as_ptr(),
            env_set: set.as_ptr(),
            stdin_fd,
            stdout_fd,
            close_fds: [-1, -1],
            cwd_fd,
            flags,
            stderr_fd,
        };
        let mut pid = 0;
        // SAFETY: `req` meets VmmSpawn's contract: NULL-terminated vectors of NUL-terminated strings, all alive for the call.
        assert_eq!(unsafe { spawn(&req, &mut pid) }, 0);
        assert!(pid > 0);
        pid
    }

    #[test]
    fn spawns_with_stdio_env_cwd_and_reaps() {
        let mut p = [0i32; 2];
        // SAFETY: `p` is a live 2-int array for pipe's two descriptors.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let dir = CString::new("/usr").unwrap();
        // SAFETY: a NUL-terminated CString path.
        let dfd = unsafe { libc::open(dir.as_ptr(), libc::O_RDONLY) };
        let (before, _) = counts();
        let pid = spawn_sh(
            "echo \"$KEEP-$DROP-$NEW $(pwd) $(ps -o sess= -p $$ | tr -d ' ')\"",
            -1,
            p[1],
            dfd,
            0,
        );
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(p[1]) };
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is a live array of buf.len() bytes.
        let n = unsafe { libc::read(p[0], buf.as_mut_ptr().cast(), buf.len()) };
        let out = std::str::from_utf8(&buf[..n as usize]).unwrap();
        assert!(out.starts_with("1--yes /usr "), "{out}");
        assert!(counts().0 > before);
        // The reaper collects it: no zombie left behind.
        let t = std::time::Instant::now();
        loop {
            // SAFETY: a null status pointer is allowed by waitpid(2).
            let r = unsafe { libc::waitpid(pid, ptr::null_mut(), libc::WNOHANG) };
            if r == -1 && errno() == libc::ECHILD {
                break;
            }
            assert!(t.elapsed().as_secs() < 5, "child not reaped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(p[0]) };
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(dfd) };
    }

    #[test]
    fn stderr_goes_where_asked() {
        let (mut p, mut q) = ([0i32; 2], [0i32; 2]);
        // SAFETY: `p` is a live 2-int array for pipe's two descriptors.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // SAFETY: `q` is a live 2-int array for pipe's two descriptors.
        assert_eq!(unsafe { libc::pipe(q.as_mut_ptr()) }, 0);
        spawn_sh_err(
            "echo out; echo err >&2",
            -1,
            p[1],
            -1,
            NEW_SESSION | STDERR_FD,
            q[1],
        );
        // SAFETY: closes descriptors this test opened, each once.
        unsafe {
            libc::close(p[1]);
            libc::close(q[1]);
        }
        let mut buf = [0u8; 64];
        // SAFETY: `buf` is a live array of buf.len() bytes.
        let n = unsafe { libc::read(q[0], buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(&buf[..n as usize], b"err\n");
        // SAFETY: `buf` is a live array of buf.len() bytes.
        let n = unsafe { libc::read(p[0], buf.as_mut_ptr().cast(), buf.len()) };
        assert_eq!(&buf[..n as usize], b"out\n");
        // SAFETY: closes descriptors this test opened, each once.
        unsafe {
            libc::close(p[0]);
            libc::close(q[0]);
        }
    }

    #[test]
    fn new_session_leads_its_group() {
        let mut p = [0i32; 2];
        // SAFETY: `p` is a live 2-int array for pipe's two descriptors.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        let pid = spawn_sh("ps -o pgid= -p $$ | tr -d ' '", -1, p[1], -1, NEW_SESSION);
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(p[1]) };
        let mut buf = [0u8; 64];
        // SAFETY: `buf` is a live array of buf.len() bytes.
        let n = unsafe { libc::read(p[0], buf.as_mut_ptr().cast(), buf.len()) };
        let out = std::str::from_utf8(&buf[..n as usize])
            .unwrap()
            .trim()
            .to_string();
        assert_eq!(out, pid.to_string());
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(p[0]) };
    }

    #[test]
    fn nothing_started_when_no_candidate_exists() {
        let paths = [c"/nonexistent/a".as_ptr(), ptr::null()];
        let mut argv = [ptr::null(), ptr::null()];
        let env_base = [ptr::null()];
        let req = VmmSpawn {
            paths: paths.as_ptr(),
            argv: argv.as_mut_ptr(),
            envp: env_base.as_ptr(),
            env_set: env_base.as_ptr(),
            stdin_fd: -1,
            stdout_fd: -1,
            close_fds: [-1, -1],
            cwd_fd: -1,
            flags: 0,
            stderr_fd: -1,
        };
        let mut pid = 0;
        // SAFETY: `req` meets VmmSpawn's contract: NULL-terminated vectors of NUL-terminated literals.
        assert_eq!(unsafe { spawn(&req, &mut pid) }, libc::ENOENT);
        assert_eq!(pid, 0);
    }
}

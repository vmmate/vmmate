//! vmmate-volumes: `vmmate-volumes /usr/bin/sandbox-exec -p <profile> <program> [args...]`.
//!
//! macOS attributes a process's privacy (TCC) rights to its responsible process. The controller
//! starts confined programs with that responsibility disclaimed, so a guest never holds the
//! launching app's rights (policy.rs DisclaimedExec). The self-responsible process is then its
//! own TCC subject, identified by its executable: for an environment that is the per-build host
//! copy `<home>/libexec/envhost-<hash>`, which no grant can follow, and whose first open on a
//! removable volume makes macOS ask the person about "envhost-…".
//!
//! This program is that subject instead. The controller starts it with the responsibility
//! disclaimed (it is responsible for itself, and checks that it is); it forks, and the child
//! execs sandbox-exec without disclaiming, so the whole confined tree is attributed to this
//! program alone. It holds no right but the Removable Volumes grant the person gives it once,
//! and it never asks TCC for anything itself. The sandbox profile still decides every path: the
//! grant only lets macOS's own volume check pass.
//!
//! Any process of the same user can start it, so it runs nothing but the sandbox-exec command
//! the controller builds (lib.rs `check_argv`), with every dynamic-linker variable removed
//! from what it passes on (`scrubbed_env`); scripts/dev-sign.sh signs it with the hardened
//! runtime, so no such variable reaches the helper itself either.
//! And it runs it only for its parent when that is the vmmate controller:
//! the parent image that started it, named by the audit token of the parent's pid at the
//! pid version the kernel recorded when it forked the helper (a parent that exec'd since has
//! another version, so the token names nothing), must satisfy the requirement compiled in
//! (lib.rs `PARENT_REQUIREMENT`) and run with the hardened runtime and library validation,
//! neither debuggable nor debugged. Otherwise a same-user process could start it with any
//! profile, `(allow default)` too, and get an unsandboxed tree that carries the person's
//! Removable Volumes grant, if need be by exec'ing the controller right after the spawn.
//!
//! Nor does it run inside a sandbox (lib.rs `sandbox_verdict`): the
//! parent check proves which image forked it, not that the controller meant to start it, and a
//! confined guest is an exec chain below a controller fork. A sandbox outlives every exec, so
//! such a guest that execs the helper finds it refusing; the profiles deny exec of the helper's
//! paths as well (policy.rs `ProfileSpec::render`).
//!
//! A refusal ends it by SIGUSR2 (never the child's exit status, which could be anything): the
//! controller reports that as the helper's refusal, a sandbox error. A child that
//! dies of SIGUSR2 itself is passed on as exit status 128 + SIGUSR2 instead.
//!
//! It stays the parent for the child's lifetime (TCC looks the responsible process up while the
//! child runs), forwards SIGTERM, SIGINT, SIGHUP and SIGQUIT to it, closes its own copies of the
//! child's descriptors (end-of-file reaches the controller when the child's last copy closes),
//! and exits with the child's status, or dies of the child's signal. It leaves the child
//! unreaped (`WNOWAIT`): while the helper runs, the child's pid cannot be reused, so the
//! controller may trust it as long as it sees the helper alive. launchd reaps it
//! once the helper is gone.

#[cfg(target_os = "macos")]
fn main() {
    mac::main()
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("vmmate-volumes: macOS only");
    std::process::exit(vmmate_xvol::REFUSED)
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CString, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicI32, Ordering};

    use vmmate_xvol::{
        CHECK_PARENT_ENV, PARENT_REQUIREMENT, PROC_PIDUNIQIDENTIFIERINFO, UniqIdentifierInfo,
        audit_token, check_argv, checks_parent, parent_verdict, sandbox_verdict, scrubbed_env,
    };

    unsafe extern "C" {
        /// libquarantine (in libSystem), private: the pid macOS attributes `pid`'s TCC rights to.
        fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
        /// libsystem_sandbox (in libSystem): with a null operation and no filter, whether `pid`
        /// runs under a sandbox profile (1), not (0), or cannot be told (-1).
        fn sandbox_check(
            pid: libc::pid_t,
            operation: *const libc::c_char,
            filter_type: libc::c_int,
            ...
        ) -> libc::c_int;
        /// libSystem: the kernel's code-signing record of a process (xnu `sys/codesign.h`).
        fn csops(
            pid: libc::pid_t,
            ops: libc::c_uint,
            useraddr: *mut libc::c_void,
            usersize: usize,
        ) -> libc::c_int;
        /// libSystem: `csops` for the process `pid` only while it runs at the token's pid
        /// version (ESRCH otherwise).
        fn csops_audittoken(
            pid: libc::pid_t,
            ops: libc::c_uint,
            useraddr: *mut libc::c_void,
            usersize: usize,
            token: *const [u32; 8],
        ) -> libc::c_int;
        /// libproc.
        fn proc_pidinfo(
            pid: libc::c_int,
            flavor: libc::c_int,
            arg: u64,
            buffer: *mut libc::c_void,
            size: libc::c_int,
        ) -> libc::c_int;
        /// Mach: this task's port, and its audit token (TASK_AUDIT_TOKEN).
        static mach_task_self_: libc::c_uint;
        fn task_info(
            task: libc::c_uint,
            flavor: libc::c_int,
            info: *mut libc::c_int,
            count: *mut libc::c_uint,
        ) -> libc::c_int;
    }

    type CFTypeRef = *const libc::c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: libc::c_void;
        static kCFTypeDictionaryValueCallBacks: libc::c_void;
        fn CFStringCreateWithBytes(
            alloc: CFTypeRef,
            bytes: *const u8,
            len: isize,
            encoding: u32,
            external: u8,
        ) -> CFTypeRef;
        fn CFDataCreate(alloc: CFTypeRef, bytes: *const u8, len: isize) -> CFTypeRef;
        fn CFDictionaryCreate(
            alloc: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            n: isize,
            key_callbacks: *const libc::c_void,
            value_callbacks: *const libc::c_void,
        ) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFNumberGetValue(number: CFTypeRef, kind: isize, value: *mut libc::c_void) -> u8;
        fn CFDataGetLength(data: CFTypeRef) -> isize;
        fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecGuestAttributeAudit: CFTypeRef;
        static kSecCodeInfoFlags: CFTypeRef;
        static kSecCodeInfoUnique: CFTypeRef;
        fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> i32;
        fn SecCodeCopySigningInformation(code: CFTypeRef, flags: u32, info: *mut CFTypeRef) -> i32;
        fn SecRequirementCreateWithString(text: CFTypeRef, flags: u32, req: *mut CFTypeRef) -> i32;
        fn SecCodeCopyGuestWithAttributes(
            host: CFTypeRef,
            attributes: CFTypeRef,
            flags: u32,
            guest: *mut CFTypeRef,
        ) -> i32;
        fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, req: CFTypeRef) -> i32;
    }

    const CS_OPS_STATUS: libc::c_uint = 0;
    const CS_OPS_CDHASH: libc::c_uint = 5;
    const CF_NUMBER_SINT32: isize = 3;
    const TASK_AUDIT_TOKEN: libc::c_int = 15;
    const UTF8: u32 = 0x0800_0100;

    /// Releases a Core Foundation object it owns (null: nothing).
    struct Cf(CFTypeRef);

    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: an object this program created or copied, released once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// The CodeDirectory flags of this process's running image (lib.rs `CS_ADHOC`): the
    /// Security framework reads them from the signature, and they count only when that
    /// signature's cdhash is the one the kernel recorded for this process at exec (a file swapped
    /// on disk since then names another cdhash). None when either cannot be read.
    fn own_code_directory_flags() -> Option<u32> {
        let mut kernel = [0u8; 20];
        // SAFETY: kernel is writable for 20 bytes; 0 is this process.
        if unsafe { csops(0, CS_OPS_CDHASH, kernel.as_mut_ptr().cast(), kernel.len()) } != 0 {
            return None;
        }
        // SAFETY: every owned object is checked for null and released by Cf; the dictionary's
        // values are borrowed from it while it lives, and their types are the documented ones
        // (kSecCodeInfoFlags a CFNumber, kSecCodeInfoUnique a CFData).
        unsafe {
            let mut code = Cf(std::ptr::null());
            if SecCodeCopySelf(0, &mut code.0) != 0 || code.0.is_null() {
                return None;
            }
            let mut info = Cf(std::ptr::null());
            if SecCodeCopySigningInformation(code.0, 0, &mut info.0) != 0 || info.0.is_null() {
                return None;
            }
            let unique = CFDictionaryGetValue(info.0, kSecCodeInfoUnique);
            if unique.is_null()
                || CFDataGetLength(unique) != kernel.len() as isize
                || std::slice::from_raw_parts(CFDataGetBytePtr(unique), kernel.len()) != kernel
            {
                return None;
            }
            let flags = CFDictionaryGetValue(info.0, kSecCodeInfoFlags);
            let mut f: i32 = 0;
            if flags.is_null()
                || CFNumberGetValue(flags, CF_NUMBER_SINT32, (&raw mut f).cast()) == 0
            {
                return None;
            }
            Some(f as u32)
        }
    }

    /// The kernel's code-signing status of the process `token` names (its pid at its pid
    /// version), if that process still runs that image.
    fn status_by_token(token: &[u32; 8]) -> Option<u32> {
        let mut s: u32 = 0;
        // SAFETY: s is writable for 4 bytes; the token is 32 readable bytes.
        let r = unsafe {
            csops_audittoken(
                token[5] as libc::pid_t,
                CS_OPS_STATUS,
                (&raw mut s).cast(),
                4,
                token,
            )
        };
        (r == 0).then_some(s)
    }

    /// This process's own audit token.
    fn own_token() -> Option<[u32; 8]> {
        let mut t = [0u32; 8];
        let mut count: libc::c_uint = 8;
        // SAFETY: t is writable for count (8) integers; mach_task_self_ is this task's port.
        let r = unsafe {
            task_info(
                mach_task_self_,
                TASK_AUDIT_TOKEN,
                t.as_mut_ptr().cast(),
                &mut count,
            )
        };
        (r == 0 && count == 8).then_some(t)
    }

    /// The pid version this process's parent had when it forked this process (0: unknown, before
    /// macOS 15.4; lib.rs `UniqIdentifierInfo`).
    fn parent_version_at_start() -> Option<i32> {
        let mut info = UniqIdentifierInfo::default();
        let size = std::mem::size_of::<UniqIdentifierInfo>() as libc::c_int;
        // SAFETY: info is writable for size bytes; getpid cannot fail.
        let r = unsafe {
            proc_pidinfo(
                libc::getpid(),
                PROC_PIDUNIQIDENTIFIERINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        (r == size).then_some(info.orig_ppidversion)
    }

    /// Whether the process `token` names satisfies `requirement` (its dynamic code, looked up by
    /// audit token and checked by the Security framework against the kernel's record, bound to
    /// the token's pid version; no network, never a prompt).
    fn satisfies(token: &[u32; 8], requirement: &str) -> bool {
        // SAFETY: every object is created here, checked for null, and released by Cf; the
        // dictionary retains its key and value; the data copies the token's 32 bytes.
        unsafe {
            let text = Cf(CFStringCreateWithBytes(
                std::ptr::null(),
                requirement.as_ptr(),
                requirement.len() as isize,
                UTF8,
                0,
            ));
            let mut req = Cf(std::ptr::null());
            if text.0.is_null() || SecRequirementCreateWithString(text.0, 0, &mut req.0) != 0 {
                return false;
            }
            let data = Cf(CFDataCreate(
                std::ptr::null(),
                token.as_ptr().cast(),
                std::mem::size_of::<[u32; 8]>() as isize,
            ));
            if data.0.is_null() {
                return false;
            }
            let attrs = Cf(CFDictionaryCreate(
                std::ptr::null(),
                &kSecGuestAttributeAudit,
                &data.0,
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            ));
            let mut code = Cf(std::ptr::null());
            if attrs.0.is_null()
                || SecCodeCopyGuestWithAttributes(std::ptr::null(), attrs.0, 0, &mut code.0) != 0
            {
                return false;
            }
            !code.0.is_null() && SecCodeCheckValidity(code.0, 0, req.0) == 0
        }
    }

    /// Refuse unless the parent image that started this helper is the vmmate controller
    /// (lib.rs `parent_verdict`). A debug-profile ad-hoc helper
    /// (cargo's build, the tests) skips it (lib.rs `checks_parent`).
    fn check_parent() {
        let forced = std::env::var_os(CHECK_PARENT_ENV).is_some();
        if !checks_parent(own_code_directory_flags(), forced) {
            return;
        }
        // SAFETY: getppid cannot fail.
        let ppid = unsafe { libc::getppid() };
        let version = parent_version_at_start();
        let token = match (version, own_token()) {
            (Some(v), Some(own)) if v != 0 && ppid > 1 => Some(audit_token(own, ppid, v)),
            _ => None,
        };
        let signed = token.is_some_and(|t| satisfies(&t, PARENT_REQUIREMENT));
        let status = token.and_then(|t| status_by_token(&t));
        // SAFETY: getppid cannot fail.
        let after = unsafe { libc::getppid() };
        if let Err(why) = parent_verdict(ppid, version, signed, status, after) {
            refuse(why);
        }
    }

    /// The forwarded signals.
    const FORWARD: [libc::c_int; 4] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT];

    static CHILD: AtomicI32 = AtomicI32::new(0);

    extern "C" fn forward(sig: libc::c_int) {
        let pid = CHILD.load(Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: kill is async-signal-safe; pid is our own child, unreaped.
            unsafe { libc::kill(pid, sig) };
        }
    }

    /// Say why and die of SIGUSR2, the helper's refusal (the controller tells it from any exit
    /// status of the program).
    fn refuse(why: &str) -> ! {
        eprintln!("vmmate-volumes: {why}");
        // SAFETY: resetting our own disposition and mask for SIGUSR2, then raising it.
        unsafe {
            libc::signal(libc::SIGUSR2, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGUSR2);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::raise(libc::SIGUSR2);
        }
        std::process::exit(vmmate_xvol::REFUSED)
    }

    pub fn main() {
        // SAFETY: getpid cannot fail; a null operation with no filter only asks whether a
        // profile applies to this process.
        let sandboxed = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) };
        if let Err(why) = sandbox_verdict(sandboxed) {
            refuse(why);
        }
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        if let Err(why) = check_argv(&args) {
            refuse(why);
        }
        // Responsible for itself, or the confined tree would carry the launcher's rights
        // (Accessibility, Screen Recording...), the escape the disclaim exists to close.
        // SAFETY: plain queries; getpid cannot fail.
        let (me, responsible) = unsafe {
            let me = libc::getpid();
            (me, responsibility_get_pid_responsible_for_pid(me))
        };
        if responsible != me {
            refuse("not responsible for itself (start it with the responsibility disclaimed)");
        }
        check_parent();
        let cstrings: Option<Vec<CString>> = args
            .iter()
            .map(|a| CString::new(a.as_bytes()).ok())
            .collect();
        let Some(cstrings) = cstrings else {
            refuse("an argument holds a NUL byte")
        };
        let mut argv: Vec<*const libc::c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        argv.push(std::ptr::null());
        let env = scrubbed_env(std::env::vars_os());
        let mut envp: Vec<*const libc::c_char> = env.iter().map(|c| c.as_ptr()).collect();
        envp.push(std::ptr::null());

        // Signals blocked across the fork: none lands before CHILD is set, and the child unblocks
        // them only after it restored the default actions.
        // SAFETY: sigset operations on a local set; sigprocmask on this thread (the only one).
        let old = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in FORWARD {
                libc::sigaddset(&mut set, s);
            }
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigprocmask(libc::SIG_BLOCK, &set, &mut old);
            old
        };
        // SAFETY: single-threaded; the child only calls async-signal-safe functions before execve.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            refuse(&format!("fork: {}", std::io::Error::last_os_error()));
        }
        if pid == 0 {
            // SAFETY: async-signal-safe calls only; argv and envp outlive the exec. argv[0] is
            // sandbox-exec's absolute path (check_argv).
            unsafe {
                for s in FORWARD {
                    libc::signal(s, libc::SIG_DFL);
                }
                libc::sigprocmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
                libc::execve(argv[0], argv.as_ptr(), envp.as_ptr());
                libc::_exit(127);
            }
        }
        CHILD.store(pid, Ordering::SeqCst);
        // SAFETY: installing a handler that only calls kill; then the old mask is restored.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
            sa.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut sa.sa_mask);
            for s in FORWARD {
                libc::sigaction(s, &sa, std::ptr::null_mut());
            }
            libc::sigprocmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
        // The child holds the descriptors now: this program's copies go, so a pipe or socket the
        // controller reads ends when the child's side does. 0-2 become /dev/null (never a reused
        // number), 3 (the confined program's stderr log, when given) is closed.
        // SAFETY: opening /dev/null and duplicating it over our own stdio; closing our own fd 3.
        unsafe {
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
            if null >= 0 {
                for fd in 0..3 {
                    libc::dup2(null, fd);
                }
                if null > 2 {
                    libc::close(null);
                }
            }
            libc::close(3);
        }
        // Wait without reaping: the child's pid stays its own while this program runs.
        // SAFETY: an all-zero siginfo_t is valid; waitid fills it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: waiting for our own child; WNOWAIT leaves it a zombie.
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if r == 0 && info.si_pid == pid {
                break;
            }
            if r != 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::EINTR) {
                    // the child's end cannot be passed on: stop it and refuse, never
                    // an exit status the controller would take for the program's
                    // SAFETY: our own child, unreaped.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    refuse(&format!("waitid: {e}"));
                }
            }
        }
        if info.si_code == libc::CLD_EXITED {
            std::process::exit(info.si_status);
        }
        let sig = if matches!(info.si_code, libc::CLD_KILLED | libc::CLD_DUMPED) {
            info.si_status
        } else {
            libc::SIGKILL
        };
        // SIGUSR2 is this program's refusal: the child's own SIGUSR2 is passed on as a status
        if sig == libc::SIGUSR2 {
            std::process::exit(128 + sig);
        }
        // Die of the same signal, so the controller sees what the child did (no core file of ours).
        // SAFETY: resetting our own disposition, mask and core limit, then signalling ourselves.
        unsafe {
            let none = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &none);
            libc::signal(sig, libc::SIG_DFL);
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, sig);
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            libc::kill(libc::getpid(), sig);
        }
        std::process::exit(128 + sig)
    }
}

//! vmmate-volumes as the controller runs it: started with the responsibility disclaimed.
//! None of these touch a protected location, so no test reaches TCC from the startup disk. From an
//! external disk macOS would ask the person for each self-responsible program, so there they are
//! skipped ([`skip_on_external_disk`]). macOS only (the helper is);
//! the argument and environment checks themselves are lib.rs unit tests that run everywhere.
#![cfg(target_os = "macos")]

use std::ffi::CString;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn responsibility_spawnattrs_setdisclaim(
        attr: *mut libc::posix_spawnattr_t,
        disclaim: libc::c_int,
    ) -> libc::c_int;
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
    fn proc_listchildpids(
        ppid: libc::pid_t,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

const HELPER: &str = env!("CARGO_BIN_EXE_vmmate-volumes");

/// Whether `path` is on another disk than the startup disk: a network or external volume, wherever
/// it is mounted. A path that can't be checked counts as external.
fn external(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: statfs fills the zeroed struct; its mount point is NUL-terminated.
    let at = unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        if libc::statfs(c.as_ptr(), &mut st) != 0 {
            return true;
        }
        std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()).to_owned()
    };
    let at = at.to_bytes();
    at != b"/" && !at.starts_with(b"/System/Volumes/")
}

/// True, with a message, when the test binary, the helper or the working folder is on an external
/// disk. A program that is responsible for itself makes macOS ask "would like to access files on
/// a removable volume" there, and hangs until the person answers.
fn skip_on_external_disk() -> bool {
    let me = std::env::current_exe().unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_default();
    let tmp = std::env::temp_dir();
    let skip = [me.as_path(), std::path::Path::new(HELPER), &cwd, &tmp]
        .into_iter()
        .any(external);
    if skip {
        eprintln!(
            "SKIP: vmmate-volumes tests need the startup disk (source, build and temporary folder): \
             from an external disk macOS would open a permission window"
        );
    }
    assert!(
        !skip || std::env::var("VMMATE_XVOL_TESTS").as_deref() != Ok("required"),
        "the vmmate-volumes tests must run in this check: build and test from the startup disk"
    );
    skip
}

/// Whether the program at `path` is ad-hoc (or linker-) signed.
fn ad_hoc(path: &str) -> bool {
    let out = std::process::Command::new("/usr/bin/codesign")
        .args(["-dv", path])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).contains("Signature=adhoc")
}

/// The helper the tests run: the built one when it is ad-hoc signed (cargo's linker
/// signature), else an ad-hoc signed copy. A dev-signed helper (scripts/dev-sign.sh) checks its
/// parent and refuses this test binary; an ad-hoc one holds no grant and skips
/// that check.
fn helper() -> &'static str {
    static H: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        if ad_hoc(HELPER) {
            return HELPER.to_string();
        }
        let dir = std::env::temp_dir().join(format!("xv1-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("vmmate-volumes");
        std::fs::copy(HELPER, &copy).unwrap();
        let st = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&copy)
            .status()
            .unwrap();
        assert!(st.success(), "ad-hoc signing a copy of the helper");
        copy.to_str().unwrap().to_string()
    })
}

/// The prefix the helper requires, with a profile that allows what the tests' programs do.
const SBX: [&str; 3] = [
    vmmate_xvol::SANDBOX_EXEC,
    "-p",
    "(version 1)(allow default)",
];

fn sbx(rest: &[&str]) -> Vec<String> {
    SBX.iter().chain(rest).map(|s| s.to_string()).collect()
}

/// `vmmate-volumes args...` with environment `env`, disclaimed (as policy.rs starts it),
/// stdout on `stdout` when given.
fn spawn_env(
    args: &[String],
    env: &[&str],
    disclaim: bool,
    stdout: Option<libc::c_int>,
) -> libc::pid_t {
    spawn_at(helper(), args, env, disclaim, stdout)
}

/// [`spawn_env`] of the helper at `path`.
fn spawn_at(
    path: &str,
    args: &[String],
    env: &[&str],
    disclaim: bool,
    stdout: Option<libc::c_int>,
) -> libc::pid_t {
    let c: Vec<CString> = std::iter::once(path.to_string())
        .chain(args.iter().cloned())
        .map(|a| CString::new(a).unwrap())
        .collect();
    let mut argv: Vec<*mut libc::c_char> = c.iter().map(|s| s.as_ptr() as *mut _).collect();
    argv.push(std::ptr::null_mut());
    let e: Vec<CString> = env.iter().map(|s| CString::new(*s).unwrap()).collect();
    let mut envp: Vec<*mut libc::c_char> = e.iter().map(|s| s.as_ptr() as *mut _).collect();
    envp.push(std::ptr::null_mut());
    // SAFETY: attributes and file actions are initialised before use and destroyed after; every
    // string outlives the call.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        let mut fa: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        assert_eq!(libc::posix_spawnattr_init(&mut attr), 0);
        assert_eq!(libc::posix_spawn_file_actions_init(&mut fa), 0);
        // its own process group, so a test's signal reaches only this tree
        assert_eq!(
            libc::posix_spawnattr_setflags(&mut attr, libc::POSIX_SPAWN_SETPGROUP as _),
            0
        );
        if disclaim {
            assert_eq!(responsibility_spawnattrs_setdisclaim(&mut attr, 1), 0);
        }
        if let Some(fd) = stdout {
            assert_eq!(libc::posix_spawn_file_actions_adddup2(&mut fa, fd, 1), 0);
        }
        let mut pid = 0;
        let r = libc::posix_spawn(
            &mut pid,
            c[0].as_ptr(),
            &fa,
            &attr,
            argv.as_ptr(),
            envp.as_ptr(),
        );
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut attr);
        assert_eq!(r, 0, "spawn");
        pid
    }
}

fn spawn(args: &[String], disclaim: bool, stdout: Option<libc::c_int>) -> libc::pid_t {
    spawn_env(args, &[], disclaim, stdout)
}

fn wait(pid: libc::pid_t) -> libc::c_int {
    let mut st = 0;
    // SAFETY: our own child.
    assert_eq!(unsafe { libc::waitpid(pid, &mut st, 0) }, pid);
    st
}

fn children(pid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut buf = [0 as libc::pid_t; 16];
    // SAFETY: buf is writable for its size in bytes.
    let n = unsafe {
        proc_listchildpids(
            pid,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as _,
        )
    };
    buf[..n.max(0) as usize].to_vec()
}

fn responsible(pid: libc::pid_t) -> libc::pid_t {
    // SAFETY: a plain query.
    unsafe { responsibility_get_pid_responsible_for_pid(pid) }
}

/// A pipe whose ends are close-on-exec (helpers other tests spawn meanwhile must not inherit
/// the write end).
fn pipe() -> [libc::c_int; 2] {
    let mut p = [0; 2];
    // SAFETY: a valid out array.
    assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
    for fd in p {
        // SAFETY: our own descriptors.
        let r = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(r, 0);
    }
    p
}

fn read_all(fd: libc::c_int) -> Vec<u8> {
    let mut out = Vec::new();
    let mut b = [0u8; 256];
    loop {
        // SAFETY: b is writable for its length.
        let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) };
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&b[..n as usize]);
    }
    out
}

/// The helper's refusal: it dies of SIGUSR2.
fn refused(st: libc::c_int) -> bool {
    libc::WIFSIGNALED(st) && libc::WTERMSIG(st) == libc::SIGUSR2
}

#[test]
fn the_confined_tree_is_attributed_to_the_helper_alone() {
    if skip_on_external_disk() {
        return;
    }
    let h = spawn(&sbx(&["/bin/sleep", "5"]), true, None);
    let deadline = Instant::now() + Duration::from_secs(5);
    let kid = loop {
        if let Some(&k) = children(h).first() {
            break k;
        }
        assert!(Instant::now() < deadline, "no child");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(responsible(h), h, "the helper is responsible for itself");
    assert_eq!(
        responsible(kid),
        h,
        "its child is attributed to it, not to the test"
    );
    // SIGTERM to the helper reaches the child, and the helper dies of it as the child did
    // SAFETY: signalling our own child.
    unsafe { libc::kill(h, libc::SIGTERM) };
    let st = wait(h);
    assert!(libc::WIFSIGNALED(st), "{st:#x}");
    assert_eq!(libc::WTERMSIG(st), libc::SIGTERM);
}

/// Started without the disclaim, under a live responsible process, the helper refuses. The
/// test makes that process itself: it reruns this test in a disclaimed copy of the test binary
/// (responsible for itself), which spawns the helper without the disclaim. Spawning the helper
/// straight from the test depended on how the test was launched: once the responsible process
/// of the test's own chain has exited (a gate in a detached job whose terminal app quit), the
/// kernel reports every process of that chain, and a child spawned without the disclaim, as
/// responsible for itself, so the helper rightly ran (gate 117-4). The copy is not
/// /bin/sh: a child of a disclaimed platform binary is also reported as responsible for itself.
#[test]
fn refuses_unless_responsible_for_itself() {
    if skip_on_external_disk() {
        return;
    }
    if std::env::var_os("XVOL_RESPONSIBLE_INNER").is_some() {
        let st = wait(spawn(&sbx(&["/usr/bin/true"]), false, None));
        assert!(refused(st), "{st:#x}");
        return;
    }
    let me = std::env::current_exe().unwrap();
    let args = [
        "refuses_unless_responsible_for_itself",
        "--exact",
        "--test-threads=1",
    ]
    .map(String::from);
    let p = pipe();
    let inner = spawn_at(
        me.to_str().unwrap(),
        &args,
        &["XVOL_RESPONSIBLE_INNER=1"],
        true,
        Some(p[1]),
    );
    // SAFETY: our own write end, closed once; the read end is owned by the File from here.
    let mut r = unsafe {
        libc::close(p[1]);
        <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(p[0])
    };
    let mut out = String::new();
    std::io::Read::read_to_string(&mut r, &mut out).unwrap();
    let st = wait(inner);
    assert!(
        libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0 && out.contains(" 1 passed"),
        "{st:#x}\n{out}"
    );
}

/// Nothing but the sandbox-exec command runs, and a refused command starts nothing
/// (each would create the marker file).
#[test]
fn refuses_any_other_program_or_shape_and_runs_nothing() {
    if skip_on_external_disk() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("xv1-refuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let m = marker.to_str().unwrap();
    let touch = format!("touch '{m}'");
    let shapes: Vec<Vec<String>> = vec![
        vec![],
        vec!["/bin/sh".into(), "-c".into(), touch.clone()],
        vec!["/usr/bin/touch".into(), m.into()],
        vec!["touch".into(), m.into()],
        vec![
            "sandbox-exec".into(),
            "-p".into(),
            SBX[2].into(),
            "/usr/bin/touch".into(),
            m.into(),
        ],
        vec![
            "/usr/bin/../bin/sandbox-exec".into(),
            "-p".into(),
            SBX[2].into(),
            "/usr/bin/touch".into(),
            m.into(),
        ],
        vec![
            SBX[0].into(),
            "-f".into(),
            "/dev/null".into(),
            "/usr/bin/touch".into(),
            m.into(),
        ],
        sbx(&["touch", m]),
        sbx(&["-D", "A=1", "/usr/bin/touch", m]),
    ];
    for args in &shapes {
        let st = wait(spawn(args, true, None));
        assert!(refused(st), "{args:?} {st:#x}");
    }
    assert!(!marker.exists(), "a refused command ran");
    // and the accepted shape does run
    assert_eq!(wait(spawn(&sbx(&["/usr/bin/touch", m]), true, None)), 0);
    assert!(marker.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// No dynamic-linker variable reaches what the helper starts; the rest does.
#[test]
fn loader_variables_never_reach_the_confined_program() {
    if skip_on_external_disk() {
        return;
    }
    let p = pipe();
    let h = spawn_env(
        &sbx(&["/usr/bin/env"]),
        &[
            "DYLD_FALLBACK_LIBRARY_PATH=/nonexistent",
            "__XPC_DYLD_INSERT_LIBRARIES=/nonexistent/x.dylib",
            "LD_PRELOAD=/nonexistent/x.so",
            "XV1_KEPT=yes",
        ],
        true,
        Some(p[1]),
    );
    // SAFETY: our own write end; the children hold theirs.
    unsafe { libc::close(p[1]) };
    let out = String::from_utf8(read_all(p[0])).unwrap();
    // SAFETY: our own read end.
    unsafe { libc::close(p[0]) };
    assert_eq!(wait(h), 0);
    assert!(out.lines().any(|l| l == "XV1_KEPT=yes"), "{out}");
    for l in out.lines() {
        let name = l.split('=').next().unwrap_or("");
        assert!(!vmmate_xvol::loader_var(name.as_bytes()), "{l}");
    }
}

#[test]
fn exits_as_the_child_did() {
    if skip_on_external_disk() {
        return;
    }
    let st = wait(spawn(&sbx(&["/bin/sh", "-c", "exit 7"]), true, None));
    assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 7, "{st:#x}");
    let st = wait(spawn(&sbx(&["/bin/sh", "-c", "kill -INT $$"]), true, None));
    assert!(
        libc::WIFSIGNALED(st) && libc::WTERMSIG(st) == libc::SIGINT,
        "{st:#x}"
    );
    // a missing program fails in sandbox-exec, and the helper passes that on
    let st = wait(spawn(&sbx(&["/nonexistent/program"]), true, None));
    assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) != 0, "{st:#x}");
    // SIGUSR2 is the helper's own refusal: a child's SIGUSR2 comes back as a status instead
    let st = wait(spawn(&sbx(&["/bin/sh", "-c", "kill -USR2 $$"]), true, None));
    assert!(
        libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 128 + libc::SIGUSR2,
        "{st:#x}"
    );
    assert!(!refused(st));
}

/// A sandboxed process that execs the helper (a confined guest below a controller
/// fork would be one) gets its refusal, even when it is responsible for itself and its parent
/// passes; the same command unsandboxed runs (the control).
#[test]
fn refuses_inside_a_sandbox_even_when_responsible_for_itself() {
    if skip_on_external_disk() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("xv1-nested-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let m = marker.to_str().unwrap();
    let inner = sbx(&["/usr/bin/touch", m]);
    // sandbox-exec, disclaimed, applies an allow-everything profile and execs the helper at its
    // own pid: responsible for itself, and sandboxed
    let outer: Vec<String> = ["-p", "(version 1)(allow default)", helper()]
        .iter()
        .map(|s| s.to_string())
        .chain(inner.iter().cloned())
        .collect();
    let st = wait(spawn_at(vmmate_xvol::SANDBOX_EXEC, &outer, &[], true, None));
    assert!(refused(st), "{st:#x}");
    assert!(
        !marker.exists(),
        "the helper ran a program inside a sandbox"
    );
    let st = wait(spawn(&inner, true, None));
    assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0, "{st:#x}");
    assert!(marker.exists(), "the unsandboxed control did not run");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A helper signed by scripts/dev-sign.sh runs nothing for a parent that is not
/// the dev-signed controller with the hardened runtime, such as this test binary. cargo's
/// ad-hoc build skips that check unless told to make it (lib.rs `CHECK_PARENT_ENV`), so it
/// runs the same check here, and the same helper unforced runs the program (the skip works).
#[test]
fn a_signed_helper_refuses_a_parent_that_is_not_the_controller() {
    if skip_on_external_disk() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("xv1-parent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("ran");
    let m = marker.to_str().unwrap();
    let force = format!("{}=1", vmmate_xvol::CHECK_PARENT_ENV);
    let st = wait(spawn_at(
        HELPER,
        &sbx(&["/usr/bin/touch", m]),
        &[force.as_str()],
        true,
        None,
    ));
    assert!(refused(st), "{st:#x}");
    assert!(
        !marker.exists(),
        "the helper ran a program for a foreign parent"
    );
    if ad_hoc(HELPER) {
        let st = wait(spawn_at(
            HELPER,
            &sbx(&["/usr/bin/touch", m]),
            &[],
            true,
            None,
        ));
        assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0, "{st:#x}");
        assert!(
            marker.exists(),
            "an ad-hoc debug helper skips the parent check"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

unsafe extern "C" {
    fn proc_pidinfo(
        pid: libc::c_int,
        flavor: libc::c_int,
        arg: u64,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
    fn csops_audittoken(
        pid: libc::pid_t,
        ops: libc::c_uint,
        useraddr: *mut libc::c_void,
        usersize: usize,
        token: *const [u32; 8],
    ) -> libc::c_int;
}

fn identity(pid: libc::pid_t) -> vmmate_xvol::UniqIdentifierInfo {
    let mut info = vmmate_xvol::UniqIdentifierInfo::default();
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: info is writable for size bytes.
    let r = unsafe {
        proc_pidinfo(
            pid,
            vmmate_xvol::PROC_PIDUNIQIDENTIFIERINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    assert_eq!(r, size, "proc_pidinfo({pid})");
    info
}

/// What the parent check stands on: the kernel records the parent's pid version
/// at the fork (here cargo's, which has not exec'd since it started this test), and the
/// parent's audit token at that version reaches its code-signing status while one version
/// off does not (what an exec of the parent turns the recorded token into).
#[test]
fn the_parent_version_at_the_start_names_the_running_parent() {
    if skip_on_external_disk() {
        return;
    }
    // SAFETY: getpid and getppid cannot fail.
    let (me, ppid) = unsafe { (libc::getpid(), libc::getppid()) };
    let mine = identity(me);
    let parent = identity(ppid);
    assert_ne!(mine.orig_ppidversion, 0, "macOS 15.4 or later records it");
    assert_eq!(mine.orig_ppidversion, parent.idversion);
    assert_eq!(mine.puniqueid, parent.uniqueid);
    let own = [0u32; 8];
    let status = |v: i32| {
        let t = vmmate_xvol::audit_token(own, ppid, v);
        let mut s: u32 = 0;
        // SAFETY: s is writable for 4 bytes; t is 32 readable bytes.
        let r = unsafe { csops_audittoken(ppid, 0, (&raw mut s).cast(), 4, &t) };
        (r == 0).then_some(s)
    };
    assert!(status(mine.orig_ppidversion).is_some());
    assert_eq!(status(mine.orig_ppidversion.wrapping_add(1)), None);
}

/// The helper leaves its child unreaped while it runs, so the child's pid stays its
/// own: here the child exits at once and the helper is stopped before it can exit itself.
#[test]
fn the_child_stays_unreaped_while_the_helper_runs() {
    if skip_on_external_disk() {
        return;
    }
    let h = spawn(
        &sbx(&["/bin/sh", "-c", "kill -STOP $PPID; exit 3"]),
        true,
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let kid = loop {
        if let Some(&k) = children(h).first() {
            break k;
        }
        assert!(Instant::now() < deadline, "no child");
        std::thread::sleep(Duration::from_millis(5));
    };
    // the child stopped the helper and exited; it is still the helper's child (a zombie). Wait
    // for the stop itself: under load the child's kill can come after any fixed sleep, and a
    // SIGCONT sent before it leaves the helper stopped for good.
    let mut st = 0;
    // SAFETY: our own child.
    assert_eq!(unsafe { libc::waitpid(h, &mut st, libc::WUNTRACED) }, h);
    assert!(libc::WIFSTOPPED(st), "{st:#x}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(children(h), vec![kid]);
    // SAFETY: continuing our own child.
    unsafe { libc::kill(h, libc::SIGCONT) };
    let st = wait(h);
    assert!(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 3, "{st:#x}");
}

/// The helper keeps no copy of the child's descriptors: a pipe the child closes ends at once,
/// while the child (and the helper waiting for it) still runs.
#[test]
fn end_of_file_reaches_the_reader_while_the_child_runs() {
    if skip_on_external_disk() {
        return;
    }
    let p = pipe();
    let h = spawn(
        &sbx(&["/bin/sh", "-c", "echo hi; exec 1>&-; sleep 3"]),
        true,
        Some(p[1]),
    );
    // SAFETY: our own write end; the children hold theirs.
    unsafe { libc::close(p[1]) };
    let t = Instant::now();
    let out = read_all(p[0]);
    assert_eq!(
        out,
        b"hi
"
    );
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "EOF took {:?}",
        t.elapsed()
    );
    // SAFETY: our own read end and child.
    unsafe {
        libc::close(p[0]);
        libc::kill(h, libc::SIGTERM);
    }
    wait(h);
}

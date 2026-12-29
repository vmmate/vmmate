//! `vmmate call` through the resident controller (docs/designs/call-forwarding.md): the first call
//! starts it, later calls with the same build and settings go through it, anything else runs
//! in-process with a note, and `controller stop` ends it. Every test uses a temp home and stops its
//! controller; the controller also exits once its home's socket is gone.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::RwLock;

/// Held (shared) by every spawn of this test binary, and (exclusive) while a test creates a
/// socket. On macOS a socket is made in two steps, socket(2) and then FD_CLOEXEC, so a child
/// spawned by a parallel test in between inherits it and keeps it open past its exec: a "stale"
/// socket a child still listens on accepts connections instead of refusing them (FLK1).
static SPAWN: RwLock<()> = RwLock::new(());

fn spawn_guard() -> std::sync::RwLockReadGuard<'static, ()> {
    SPAWN.read().unwrap_or_else(|e| e.into_inner())
}

/// A process by pid and start time (µs since the epoch), so a reused pid never matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Proc {
    pid: libc::pid_t,
    start: u64,
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// `pid`'s uid, start time and executable (libproc); None when it is gone or unreadable.
fn proc_info(pid: libc::pid_t) -> Option<(libc::uid_t, u64, PathBuf)> {
    // SAFETY: a plain-data struct, filled by proc_pidinfo below.
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `bi` holds `size` bytes.
    let n =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut bi).cast(), size) };
    if n != size {
        return None;
    }
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most `buf.len()` bytes into our buffer.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    buf.truncate(len as usize);
    let start = bi.pbi_start_tvsec * 1_000_000 + bi.pbi_start_tvusec;
    use std::os::unix::ffi::OsStringExt;
    Some((
        bi.pbi_uid,
        start,
        PathBuf::from(std::ffi::OsString::from_vec(buf)),
    ))
}

/// Whether the test process a marker names is certainly gone: no such pid, or a pid with another
/// start time. A lookup that fails while the pid exists counts as still owned, so a concurrent run's
/// live home never looks abandoned.
fn owner_gone(owner: Proc) -> bool {
    // SAFETY: a plain-data struct, filled by proc_pidinfo below.
    let mut bi: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `bi` holds `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            owner.pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut bi).cast(),
            size,
        )
    };
    if n == size {
        return bi.pbi_start_tvsec * 1_000_000 + bi.pbi_start_tvusec != owner.start;
    }
    // SAFETY: signal 0 only checks that the pid exists.
    let r = unsafe { libc::kill(owner.pid, 0) };
    r != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// A child this test started, killed (that pid) and reaped when the guard drops, asserts or not.
struct KillOnDrop(std::process::Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn uid() -> libc::uid_t {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

/// The controller binary under test, as libproc reports an executable's path.
fn our_exe() -> &'static Path {
    static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    EXE.get_or_init(|| std::fs::canonicalize(env!("CARGO_BIN_EXE_vmmate")).unwrap())
}

/// Whether `p` is still the controller this test recorded: the same pid and start time, our uid,
/// the binary under test.
fn ours(p: Proc) -> bool {
    proc_info(p.pid)
        .is_some_and(|(u, start, exe)| u == uid() && start == p.start && exe == our_exe())
}

/// The pids holding `home`'s run/controller.log open (a controller has it as stdout and stderr from
/// its spawn on); None when lsof did not answer within 10 s.
#[allow(
    clippy::disallowed_methods,
    reason = "lsof, to find the controllers this test started"
)]
fn log_holders(home: &Path) -> Option<Vec<libc::pid_t>> {
    let log = home.join("run/controller.log");
    if !log.exists() {
        return Some(Vec::new());
    }
    let mut c = Command::new("/usr/sbin/lsof")
        .args(["-t", "-w", "--"])
        .arg(&log)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while c.try_wait().ok()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = c.kill();
            let _ = c.wait();
            eprintln!(
                "call_forwarding: lsof did not answer in 10 s: no controller recorded or signalled"
            );
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let o = c.wait_with_output().ok()?;
    Some(
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect(),
    )
}

/// The controllers a call that began at `t0` started for `home`: holders of its log that are the
/// binary under test, ours, session leaders (start_controller spawns with POSIX_SPAWN_SETSID) and
/// started since `t0`. Each is also written to the home's marker, for a later run's sweep.
fn record(home: &Path, t0: u64) -> Vec<Proc> {
    use std::io::Write;
    let now = now_us();
    let mut found = Vec::new();
    for pid in log_holders(home).unwrap_or_default() {
        let Some((u, start, exe)) = proc_info(pid) else {
            continue;
        };
        // SAFETY: reads the session of a live process.
        let leader = unsafe { libc::getsid(pid) } == pid;
        if u == uid() && exe == our_exe() && leader && (t0..=now).contains(&start) {
            found.push(Proc { pid, start });
        }
    }
    if let Ok(mut m) = std::fs::OpenOptions::new()
        .append(true)
        .open(home.join(MARKER))
    {
        for p in &found {
            let _ = writeln!(m, "ctl {} {}", p.pid, p.start);
        }
    }
    found
}

/// Stops recorded controllers that are still ours: 5 s to exit after `controller stop`, then
/// SIGKILL to the process group each leads (its own session, made by start_controller), checked
/// to be the recorded pid with its recorded start time just before.
fn stop(procs: &[Proc]) {
    for &p in procs {
        let wait_gone = |s: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(s);
            while ours(p) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        wait_gone(5);
        // SAFETY: reads the session of a live process.
        if ours(p) && unsafe { libc::getsid(p.pid) } == p.pid {
            // SAFETY: SIGKILL to the group of the controller this test started and recorded.
            unsafe { libc::kill(-p.pid, libc::SIGKILL) };
            wait_gone(5);
        }
    }
}

/// The test's own temp root: a real directory of ours (never a symlink), mode 0700. Short: a home's
/// socket path must fit sockaddr_un (103 bytes).
fn root() -> &'static Path {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let r = Path::new("/private/tmp/vmf");
    let _ = std::fs::DirBuilder::new().mode(0o700).create(r);
    let m = std::fs::symlink_metadata(r).unwrap();
    assert!(
        m.file_type().is_dir() && m.uid() == uid() && m.mode() & 0o777 == 0o700,
        "{}: not a 0700 directory of ours",
        r.display()
    );
    r
}

/// The file a home carries from its creation on: `test <pid> <start>` of the test process that made
/// it, then `ctl <pid> <start>` per controller recorded there.
const MARKER: &str = ".vmf-owner";

/// Exclusive while a sweep runs, or while a test makes a home for a test process that is gone.
fn sweep_lock() -> std::fs::File {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(root().join(".lock"))
        .unwrap();
    // SAFETY: flock on our own open file.
    assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
    f
}

/// Controllers left by an earlier run of this test binary that ended without its teardown (killed at a
/// gate deadline). Once per process, first thing.
fn stop_orphans() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _l = sweep_lock();
        sweep_locked();
    });
}

/// Under [sweep_lock]: each real directory of ours directly under [root] whose marker names a test
/// process that is gone has its recorded controllers stopped (each checked by [ours]) and is removed.
/// No marker, no sweep.
fn sweep_locked() {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let Ok(d) = std::fs::read_dir(root()) else {
        return;
    };
    for e in d.flatten() {
        let path = e.path();
        let Ok(m) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !m.file_type().is_dir() || m.uid() != uid() {
            continue;
        }
        let Ok(mut f) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.join(MARKER))
        else {
            continue;
        };
        let mut text = String::new();
        if !f.metadata().is_ok_and(|m| m.is_file() && m.uid() == uid())
            || f.read_to_string(&mut text).is_err()
        {
            continue;
        }
        let mut owner = None;
        let mut ctl = Vec::new();
        for line in text.lines() {
            let w: Vec<&str> = line.split(' ').collect();
            let (Some(pid), Some(start)) = (
                w.get(1).and_then(|p| p.parse().ok()),
                w.get(2).and_then(|s| s.parse().ok()),
            ) else {
                continue;
            };
            match w[0] {
                "test" => owner = Some(Proc { pid, start }),
                "ctl" => ctl.push(Proc { pid, start }),
                _ => {}
            }
        }
        let Some(owner) = owner else {
            continue;
        };
        if !owner_gone(owner) {
            continue;
        }
        stop(&ctl);
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Makes `dir` (under [root]) with its marker naming `owner`.
fn make_home(dir: &Path, owner: Proc) {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    std::fs::write(
        dir.join(MARKER),
        format!("test {} {}\n", owner.pid, owner.start),
    )
    .unwrap();
}

/// `vmmate` with `home` as its data folder; a call's controllers are recorded into `started`.
#[allow(
    clippy::disallowed_methods,
    reason = "runs the controller binary under test, not an engine"
)]
fn run_vmmate(
    home: &Path,
    args: &[&str],
    extra: &[(&str, &str)],
    started: &mut Vec<Proc>,
) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_vmmate"));
    c.args(args)
        .env("VMMATE_HOME", home)
        .env_remove("VMMATE_CALL_FORWARD")
        .env("VMMATE_CONTROLLER_IDLE_S", "20");
    for (k, v) in extra {
        c.env(k, v);
    }
    let t0 = now_us();
    let child = {
        let _g = spawn_guard();
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let o = child.wait_with_output().unwrap();
    if args.first() == Some(&"call") {
        for p in record(home, t0) {
            if !started.contains(&p) {
                started.push(p);
            }
        }
    }
    o
}

struct Home(PathBuf, std::cell::RefCell<Vec<Proc>>);
impl Home {
    fn new(tag: &str) -> Home {
        stop_orphans();
        let me = std::process::id() as libc::pid_t;
        let start = proc_info(me).unwrap().1;
        let p = root().join(format!("{tag}-{me}"));
        let _ = std::fs::remove_dir_all(&p);
        make_home(&p, Proc { pid: me, start });
        Home(p, std::cell::RefCell::new(Vec::new()))
    }
    fn vmmate(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        run_vmmate(&self.0, args, extra, &mut self.1.borrow_mut())
    }
    fn status(&self) -> serde_json::Value {
        let o = self.vmmate(&["controller", "status"], &[]);
        serde_json::from_slice(&o.stdout).unwrap_or_else(|e| {
            panic!(
                "controller status: {e}: {:?}, stderr {}\ncontroller.log:\n{}",
                o.status,
                stderr(&o),
                self.log()
            )
        })
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("run/controller.log")).unwrap_or_default()
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.vmmate(&["controller", "stop", "--force"], &[]);
        stop(&self.1.borrow());
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn envs(o: &Output) -> serde_json::Value {
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    v["envs"].clone()
}

#[test]
fn a_call_starts_the_controller_and_later_calls_go_through_it() {
    let h = Home::new("start");
    let o = h.vmmate(&["call", "env_list"], &[]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("running in-process"), "{}", stderr(&o));
    assert_eq!(envs(&o), serde_json::json!([]));
    let s = h.status();
    assert_eq!(s["running"], true, "{s}");
    let pid = s["pid"].as_u64().unwrap();
    let o = h.vmmate(&["call", "env_list"], &[]);
    assert!(o.status.success());
    let s = h.status();
    assert_eq!(s["pid"].as_u64(), Some(pid), "the same controller");
    assert!(s["calls"].as_u64().unwrap() >= 2);
    // the socket and its directory are private
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&h.0.join("run")), 0o700);
    assert_eq!(mode(&h.0.join("run/controller.sock")), 0o600);
    let o = h.vmmate(&["controller", "stop"], &[]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while h.status()["running"] == true && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(h.status()["running"], false, "stopped");
}

#[test]
fn other_settings_run_in_process_with_a_note() {
    let h = Home::new("ident");
    assert!(h.vmmate(&["call", "env_list"], &[]).status.success());
    let o = h.vmmate(&["call", "env_list"], &[("VMMATE_WARM_SESSION_S", "7")]);
    assert!(o.status.success());
    assert!(
        stderr(&o).contains("another build or other settings"),
        "{}",
        stderr(&o)
    );
    assert_eq!(envs(&o), serde_json::json!([]), "and it still ran");
    // a client-only knob does not count as another setting
    let o = h.vmmate(&["call", "env_list"], &[("VMMATE_CONTROLLER_IDLE_S", "99")]);
    assert!(!stderr(&o).contains("running in-process"), "{}", stderr(&o));
}

#[test]
fn forwarding_off_runs_in_process_quietly_and_starts_nothing() {
    let h = Home::new("off");
    let o = h.vmmate(&["call", "env_list"], &[("VMMATE_CALL_FORWARD", "0")]);
    assert!(o.status.success());
    assert!(stderr(&o).is_empty(), "{}", stderr(&o));
    assert_eq!(h.status()["running"], false);
}

#[test]
fn a_run_directory_that_is_not_private_is_not_used() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new("perm");
    std::fs::create_dir_all(h.0.join("run")).unwrap();
    std::fs::set_permissions(h.0.join("run"), std::fs::Permissions::from_mode(0o750)).unwrap();
    let o = h.vmmate(&["call", "env_list"], &[]);
    assert!(o.status.success());
    assert!(stderr(&o).contains("not private"), "{}", stderr(&o));
    assert_eq!(h.status()["running"], false);
}

#[test]
fn a_stale_socket_is_replaced_by_the_controller() {
    let h = Home::new("stale");
    std::fs::create_dir_all(h.0.join("run")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(h.0.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // a socket nobody listens on any more (a crashed controller's); made while no test spawns,
    // so no child of a parallel test inherits it and keeps it listening (SPAWN)
    {
        let _no_spawns = SPAWN.write().unwrap_or_else(|e| e.into_inner());
        drop(std::os::unix::net::UnixListener::bind(h.0.join("run/controller.sock")).unwrap());
    }
    let o = h.vmmate(&["call", "env_list"], &[]);
    assert!(o.status.success());
    assert!(
        !stderr(&o).contains("running in-process"),
        "{}\ncontroller.log:\n{}\nrun/: {:?}",
        stderr(&o),
        std::fs::read_to_string(h.0.join("run/controller.log")).unwrap_or_default(),
        std::fs::read_dir(h.0.join("run"))
            .map(|d| d.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
            .ok()
    );
    assert_eq!(h.status()["running"], true);
}

#[test]
fn a_relative_path_setting_runs_in_process() {
    let h = Home::new("rel");
    let o = h.vmmate(&["call", "env_list"], &[("VMMATE_RECIPES", "recipes")]);
    assert!(o.status.success());
    assert!(stderr(&o).contains("relative path"), "{}", stderr(&o));
    assert_eq!(h.status()["running"], false);
}

/// The controller refuses a sandboxed peer (review Info 5): a client confined by sandbox-exec
/// that may connect to the socket gets "sandboxed caller" for its hello.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "a sandbox-exec of our own test profile, not a guest"
)]
fn a_sandboxed_peer_is_refused() {
    use std::io::Write;
    let h = Home::new("sbx");
    assert!(h.vmmate(&["call", "env_list"], &[]).status.success());
    assert_eq!(h.status()["running"], true);
    let sock = h.0.join("run/controller.sock");
    let mut c = {
        let _g = spawn_guard();
        Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "/usr/bin/nc", "-U"])
            .arg(&sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    writeln!(
        c.stdin.as_mut().unwrap(),
        "{}",
        serde_json::json!({"proto": 1, "kind": "call"})
    )
    .unwrap();
    let o = c.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("sandboxed caller"), "{out}");
    assert!(!out.contains("identity"), "{out}");
}

/// The teardown stops a controller that no longer answers (ten controllers outlived failed or
/// timed-out starts): none this Home started survives it.
#[test]
fn the_teardown_stops_a_controller_that_does_not_answer() {
    let h = Home::new("hung");
    assert!(h.vmmate(&["call", "env_list"], &[]).status.success());
    let started = h.1.borrow().clone();
    assert!(!started.is_empty(), "the call's controller was recorded");
    for p in &started {
        assert!(ours(*p), "{p:?}");
        // SAFETY: stops a controller this test started and recorded, as a hung start leaves it.
        assert_eq!(unsafe { libc::kill(p.pid, libc::SIGSTOP) }, 0);
    }
    drop(h);
    for p in started {
        assert!(!ours(p), "controller {} survived its Home", p.pid);
    }
}

/// Only controllers the test recorded are signalled: another process holding the home's log open (a
/// tail -f, a log viewer), even a session leader, is left alone.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "tail -f in a session of its own, a holder of the log the test did not start as a controller"
)]
fn a_foreign_holder_of_the_log_is_never_signalled() {
    use std::os::unix::process::CommandExt;
    let h = Home::new("foreign");
    assert!(h.vmmate(&["call", "env_list"], &[]).status.success());
    let mut tail = {
        let _g = spawn_guard();
        let mut c = Command::new("/usr/bin/tail");
        c.arg("-f")
            .arg(h.0.join("run/controller.log"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null());
        // SAFETY: setsid is async-signal-safe; nothing else runs between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        KillOnDrop(c.spawn().unwrap())
    };
    let tail_pid = tail.0.id() as libc::pid_t;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !log_holders(&h.0).unwrap_or_default().contains(&tail_pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "tail never opened the log"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(h.vmmate(&["call", "env_list"], &[]).status.success());
    assert!(
        !h.1.borrow().iter().any(|p| p.pid == tail_pid),
        "tail was recorded"
    );
    drop(h);
    let untouched = tail.0.try_wait().unwrap().is_none();
    drop(tail);
    assert!(untouched, "the teardown signalled tail");
}

/// A marker's test process counts as gone only when that is certain: its pid is free, or holds a
/// process with another start time.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "sleep, for a pid that has exited"
)]
fn a_marker_owner_is_gone_only_when_certain() {
    let me = std::process::id() as libc::pid_t;
    let start = proc_info(me).unwrap().1;
    assert!(
        !owner_gone(Proc { pid: me, start }),
        "this live test process"
    );
    assert!(
        owner_gone(Proc {
            pid: me,
            start: start + 1
        }),
        "the same pid, another process"
    );
    let mut c = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = c.id() as libc::pid_t;
    let s = proc_info(pid).unwrap().1;
    c.kill().unwrap();
    c.wait().unwrap();
    assert!(owner_gone(Proc { pid, start: s }), "an exited process");
}

/// A run of this test binary that ended without its teardown (killed at a gate deadline) leaves its
/// controllers to the next run's sweep, which stops them and removes the home. A symlink under the
/// root and a directory without a marker are never swept.
#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "sleep, for the pid and start time of a test process that is gone"
)]
fn controllers_of_a_test_run_that_is_gone_are_stopped() {
    stop_orphans();
    let _l = sweep_lock();
    let mut gone = Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = gone.id() as libc::pid_t;
    let owner = Proc {
        pid,
        start: proc_info(pid).unwrap().1,
    };
    gone.kill().unwrap();
    gone.wait().unwrap();
    let dir = root().join(format!("orphan-{pid}"));
    let _ = std::fs::remove_dir_all(&dir);
    make_home(&dir, owner);
    let mut started = Vec::new();
    let o = run_vmmate(&dir, &["call", "env_list"], &[], &mut started);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!started.is_empty(), "the call's controller was recorded");
    let outside = std::env::temp_dir().join(format!("vmf-outside-{pid}"));
    let _ = std::fs::remove_dir_all(&outside);
    make_home(&outside, owner);
    let link = root().join(format!("link-{pid}"));
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let bare = root().join(format!("bare-{pid}"));
    let _ = std::fs::create_dir(&bare);
    sweep_locked();
    let (outside_kept, bare_kept) = (outside.join(MARKER).exists(), bare.exists());
    let _ = std::fs::remove_file(&link);
    let _ = std::fs::remove_dir_all(&outside);
    let _ = std::fs::remove_dir(&bare);
    for p in &started {
        assert!(!ours(*p), "controller {} survived", p.pid);
    }
    assert!(!dir.exists(), "{} removed", dir.display());
    assert!(outside_kept, "the sweep followed a symlink");
    assert!(bare_kept, "the sweep removed a directory without a marker");
}

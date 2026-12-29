//! The game controller service of an environment: vmmate-pads
//! (crates/vmmate-input) keeps the pad table in the prefix (`drive_c/windows/vmmate/input`)
//! from GameController.framework, and vmmate's XInput modules (crates/vmmate-xinput, the
//! rustmods `xinput*` sets behind `VMMATE_INPUT`) read it.
//!
//! The controller starts it with an environment's session when both hold:
//! - the person granted the environment game controllers (design 1.5), and
//! - the XInput switch is on (`VMMATE_INPUT`, rustmods::switch_wanted).
//!
//! Without the grant nothing reads the Mac's controllers: no service, and the XInput modules
//! decline to Wine's, which sees none either. A grant taken back stops the service at the
//! environment's next start (and with its wineserver at once, which a revoke stops).
//!
//! No privacy prompt: the service uses GameController.framework only (game controllers need no
//! permission; no GCKeyboard/GCMouse, no IOHIDManager, so never Input Monitoring) and runs with
//! its responsibility disclaimed, so it never carries vmmate's privacy rights either.
//!
//! Lifetime: one service per environment, unconfined (it reads no guest input on its command
//! line; it opens the table without following links, crates/vmmate-input/src/host.rs) in its
//! own session; it ends by itself once the environment's wineserver socket is gone or the
//! prefix is (`--server-dir`). `<home>/pads/<env id>.lock` is its exclusive flock and holds
//! `<pid>\n<server dir>\n`: a service of an earlier prefix (env_reset re-clones it) is asked to
//! stop (SIGTERM to the lock holder's recorded pid) and a fresh one starts.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The service binary's name next to the controller's (cargo's target dir, the app bundle's
/// Contents/MacOS).
pub const PADS_BIN: &str = "vmmate-pads";

/// The service's own upper bound (it ends with its wineserver long before).
const MAX_SECS: u64 = 7 * 24 * 3600;

/// The service binary: `VMMATE_PADS_BIN` (tests), else next to the controller's binary (as
/// found or resolved).
pub fn find_bin() -> Option<PathBuf> {
    if let Some(p) = vmmate_brand::var_os("VMMATE_PADS_BIN") {
        let p = PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let real = std::fs::canonicalize(&exe).ok();
    [Some(exe.as_path()), real.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|e| e.parent())
        .map(|d| d.join(PADS_BIN))
        .find(|p| p.is_file())
}

/// Whether the environment wants the service: the grant and the switch.
pub fn wanted(controllers_granted: bool) -> bool {
    controllers_granted && crate::rustmods::switch_wanted("INPUT")
}

fn lock_path(home: &Path, env_id: &str) -> PathBuf {
    home.join("pads").join(format!("{env_id}.lock"))
}

fn open_lock(p: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
}

/// Who holds the lock at `p`.
#[derive(Debug, PartialEq, Eq)]
enum Holder {
    /// No service runs.
    None,
    /// A service holds the flock but has not written its record yet (it flocks, truncates,
    /// then writes; a record still missing after [`RECORD_WAIT`] counts as this too).
    Starting,
    /// The service's recorded pid and server dir.
    Running(i32, String),
}

/// How long a reader waits for a just-started service to write its record.
const RECORD_WAIT: Duration = Duration::from_millis(500);

/// The service holding the lock at `p`.
fn holder(p: &Path) -> Holder {
    holder_within(p, RECORD_WAIT)
}

/// [`holder`], waiting up to `wait` for a record being written.
fn holder_within(p: &Path, wait: Duration) -> Holder {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = open_lock(p) else {
        return Holder::None;
    };
    // SAFETY: flock on a descriptor we own.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        crate::lockfile::release(f);
        return Holder::None;
    }
    let t = Instant::now();
    loop {
        let mut s = String::new();
        let read = f
            .seek(SeekFrom::Start(0))
            .and_then(|_| f.by_ref().take(4096).read_to_string(&mut s));
        // a record ends with its server dir's newline: a partial one is still being written
        if read.is_ok()
            && s.lines().count() >= 2
            && s.ends_with('\n')
            && let Some((pid, dir)) = parse_record(&s)
        {
            return Holder::Running(pid, dir);
        }
        if t.elapsed() >= wait {
            return Holder::Starting;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `<pid>\n<server dir>\n` as the service writes it.
fn parse_record(s: &str) -> Option<(i32, String)> {
    let mut l = s.lines();
    let pid = l.next()?.trim().parse::<i32>().ok().filter(|p| *p > 1)?;
    Some((pid, l.next().unwrap_or("").to_string()))
}

/// Whether `pid` runs a binary named [`PADS_BIN`].
fn runs_pads(pid: i32) -> bool {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: proc_pidpath writes at most `buf.len()` bytes into our buffer.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    n > 0
        && Path::new(std::ffi::OsStr::from_bytes(&buf[..n as usize]))
            .file_name()
            .is_some_and(|f| f == PADS_BIN)
}

/// Ask the service of the lock at `p` to stop and wait up to 2 s. True when none runs now.
fn stop(p: &Path) -> bool {
    let pid = match holder(p) {
        Holder::None => return true,
        // no pid to signal yet: the caller treats it as still running
        Holder::Starting => return false,
        Holder::Running(pid, _) => pid,
    };
    // The holder wrote its own pid after taking the flock; it could still exit between our
    // check and the signal, so the pid must also run the service binary (no reused pid of
    // another program is signalled).
    if !runs_pads(pid) {
        return false;
    }
    // SAFETY: a signal to a vmmate-pads process that held our lock file's flock just now.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(2) {
        if holder(p) == Holder::None {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Whether a service recorded for server dir `theirs` serves the session at `sd` and keeps
/// serving it: the same server dir with its wineserver socket present. With the socket absent
/// (the old wineserver gone, the new one not up yet) the old service stops by itself within
/// 3 s however late the new socket comes, so it is replaced by one that waits for it.
fn serves(theirs: &str, sd: &Path) -> bool {
    theirs == sd.display().to_string() && sd.join("socket").exists()
}

/// Make the environment's service match what it wants: started (for `server_dir`) when `want`,
/// stopped otherwise. Ok(Some(pid)) for a service started here, Ok(None) when nothing was
/// started (one runs already, not wanted, or no binary).
pub fn ensure(
    home: &Path,
    env_id: &str,
    env_dir: &Path,
    server_dir: &Path,
    want: bool,
) -> crate::error::Result<Option<u32>> {
    use crate::error::Error;
    let lock = lock_path(home, env_id);
    if !want {
        if lock.exists() {
            stop(&lock);
        }
        return Ok(None);
    }
    let sd = crate::policy::real_path(server_dir);
    match holder(&lock) {
        Holder::None => {}
        // a concurrent launch is starting one for this environment
        Holder::Starting => return Ok(None),
        Holder::Running(_, theirs) if serves(&theirs, &sd) => return Ok(None),
        // a service of the prefix before an env_reset (another server directory), or one of
        // a session whose wineserver is gone: it would stop within 3 s, before a slow new
        // wineserver creates its socket, leaving the new session without pads
        Holder::Running(..) => {
            if !stop(&lock) {
                return Err(Error::io(
                    "vmmate-pads",
                    std::io::Error::other("the environment's previous pads service did not stop"),
                ));
            }
        }
    }
    let Some(bin) = find_bin() else {
        return Ok(None);
    };
    // the controller's own signed service only (helpersig)
    crate::helpersig::verify(&bin, crate::helpersig::Helper::Pads)?;
    let dir = home.join("pads");
    std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
    let err = File::create(dir.join(format!("{env_id}.err")))
        .map_err(|e| Error::io_path("create", &dir, e))?;
    #[allow(
        clippy::disallowed_methods,
        reason = "the controller's own controller service, outside every sandbox by design (pads.rs); no guest input on its command line"
    )]
    let mut cmd = std::process::Command::new(&bin);
    cmd.arg("--prefix")
        .arg(crate::policy::real_path(env_dir))
        .arg("--server-dir")
        .arg(&sd)
        .arg("--lock")
        .arg(&lock)
        .arg("--max-secs")
        .arg(MAX_SECS.to_string());
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(err);
    // its own session; its own responsible process (no privacy rights of the launcher)
    let argv = crate::policy::command_argv(&cmd);
    let env: Vec<_> = crate::policy::inherited_env()
        .into_iter()
        .filter(|(k, _)| {
            ["PATH", "HOME", "USER", "LOGNAME", "TMPDIR", "LANG"]
                .iter()
                .any(|n| k == n)
        })
        .collect();
    crate::policy::disclaim_exec(&mut cmd, &bin, &argv, &env, true);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::io_path("start vmmate-pads", &bin, e))?;
    let pid = child.id();
    // reap it whenever it ends (a long-running controller must not collect zombies)
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(Some(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_parse() {
        assert_eq!(parse_record("123\n/tmp/s\n"), Some((123, "/tmp/s".into())));
        assert_eq!(parse_record("123\n"), Some((123, String::new())));
        assert_eq!(parse_record("1\n/x\n"), None);
        assert_eq!(parse_record("x\n"), None);
        assert_eq!(parse_record(""), None);
    }

    #[test]
    fn holder_sees_only_a_held_lock_and_follows_no_link() {
        let d = std::env::temp_dir().join(format!("vmm-pads-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("e.lock");
        std::fs::write(&p, "4242\n/srv\n").unwrap();
        assert_eq!(
            holder(&p),
            Holder::None,
            "a record without its flock is no service"
        );
        let f = open_lock(&p).unwrap();
        // SAFETY: flock on our descriptor.
        let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(r, 0);
        assert_eq!(holder(&p), Holder::Running(4242, "/srv".into()));
        // (the service's process ends here; in this one a sibling test's fork may share `f`)
        crate::lockfile::release(f);
        assert_eq!(holder(&p), Holder::None);
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(d.join("elsewhere"), &p).unwrap();
        assert_eq!(holder(&p), Holder::None);
        assert!(!d.join("elsewhere").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The service flocks, truncates, then writes its record: a reader in between sees a held
    /// lock with an empty or partial file and must not take it for "none runs" (stop() would
    /// then miss a running service).
    #[test]
    fn holder_waits_for_a_record_being_written() {
        use std::io::Write;
        let d = std::env::temp_dir().join(format!("vmm-pads-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("e.lock");
        let mut f = open_lock(&p).unwrap();
        assert_eq!(
            // SAFETY: flock on our descriptor.
            unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert_eq!(holder(&p), Holder::Starting, "held, nothing written");
        f.write_all(b"4242\n/sr").unwrap();
        assert_eq!(holder(&p), Holder::Starting, "held, record partial");
        assert!(
            !stop(&p),
            "stop must not report a starting service as stopped"
        );
        let w = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            f.write_all(b"v\n").unwrap();
            f
        });
        // the writer's 100 ms sleep can last longer than RECORD_WAIT on a loaded host (load 38):
        // this reader waits for the record as long as the writer may take
        assert_eq!(
            holder_within(&p, Duration::from_secs(30)),
            Holder::Running(4242, "/srv".into())
        );
        crate::lockfile::release(w.join().unwrap());
        assert_eq!(holder(&p), Holder::None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A service of the same server dir is kept only while the wineserver socket is there: an
    /// absent socket (old session gone, new wineserver slow) means replace it, and once the late
    /// socket appears the (new) service is kept.
    #[test]
    fn same_server_dir_is_kept_only_with_its_socket() {
        let d = std::env::temp_dir().join(format!("vmm-pads-sock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let theirs = d.display().to_string();
        assert!(!serves(&theirs, &d), "socket absent: replace");
        std::fs::write(d.join("socket"), b"").unwrap();
        assert!(serves(&theirs, &d), "socket present: keep");
        assert!(!serves("/other", &d), "another server dir: replace");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Smoke with the real service (`VMMATE_PADS_BIN=<target>/vmmate-pads cargo test -p vmmate
    /// pads -- --ignored`): a service whose socket is absent is replaced at the next launch,
    /// the replacement survives a socket that appears 5 s late, and `ensure(.., false)` stops it.
    #[test]
    #[ignore = "starts vmmate-pads; needs VMMATE_PADS_BIN"]
    fn smoke_service_restarts_for_a_late_socket() {
        assert!(find_bin().is_some(), "set VMMATE_PADS_BIN");
        let d = std::env::temp_dir().join(format!("vmm-pads-smoke-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (home, env, sd) = (d.join("home"), d.join("env"), d.join("srv"));
        std::fs::create_dir_all(env.join("drive_c")).unwrap();
        std::fs::create_dir_all(&sd).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let lock = lock_path(&home, "e1");
        // SAFETY: signal 0 only checks that the pid exists.
        let alive = |pid: u32| unsafe { libc::kill(pid as i32, 0) } == 0;
        let first = ensure(&home, "e1", &env, &sd, true)
            .unwrap()
            .expect("started");
        let t = Instant::now();
        while !matches!(holder(&lock), Holder::Running(p, _) if p as u32 == first) {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "first never took its lock"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // the socket is absent: a new launch replaces the service
        let second = ensure(&home, "e1", &env, &sd, true)
            .unwrap()
            .expect("replaced");
        assert_ne!(first, second);
        let t = Instant::now();
        while !matches!(holder(&lock), Holder::Running(p, _) if p as u32 == second) {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "second never took its lock"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_secs(5));
        std::fs::write(sd.join("socket"), b"").unwrap();
        std::thread::sleep(Duration::from_secs(2));
        assert!(alive(second), "the replacement waits for a late socket");
        assert_eq!(ensure(&home, "e1", &env, &sd, true).unwrap(), None, "kept");
        assert_eq!(ensure(&home, "e1", &env, &sd, false).unwrap(), None);
        assert_eq!(holder(&lock), Holder::None, "stopped");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn not_wanted_without_the_grant() {
        assert!(!wanted(false));
    }
}

//! Run records. Each run has `record/` (controller-only: run.json, engine log, artifacts)
//! and `guest/` (the only run directory the sandbox may write). Every state change is
//! written and fsynced *before* the side effect it describes (eng review D14), so a
//! crashed controller always leaves enough on disk for the reaper.

use std::fs::{File, OpenOptions};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::policy::write_durable;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Created,
    /// Written before spawn. `pgid` is filled in right after spawn succeeds.
    Spawning,
    Running,
    Stopping,
    /// No process left in the run's group and the clone's wineserver is gone.
    Quiesced,
    /// The app exited by itself (exit code recorded).
    Exited,
    /// Found by the reaper after a controller crash, then cleaned up.
    Abandoned,
}

impl RunState {
    pub fn is_live(self) -> bool {
        matches!(
            self,
            RunState::Spawning | RunState::Running | RunState::Stopping
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub at_ms: u64,
    pub kind: String,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub env_id: String,
    pub engine: String,
    pub exe: String,
    pub args: Vec<String>,
    pub state: RunState,
    pub pgid: Option<i32>,
    /// Start time of the pgid leader (seconds, microseconds) so a recycled pid is never killed.
    pub leader_start: Option<(u64, u64)>,
    pub created_ms: u64,
    pub ended_ms: Option<u64>,
    /// The Windows exit code (0..=u32::MAX), or its low 8 bits when the engine did not log it
    /// (ntexit.rs); None when a signal ended the program.
    pub exit_code: Option<i64>,
    pub events: Vec<Event>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Directories of one run.
#[derive(Debug, Clone)]
pub struct RunDirs {
    pub root: PathBuf,
    pub record: PathBuf,
    pub guest: PathBuf,
}

impl RunDirs {
    pub fn new(runs_root: &Path, id: &str) -> Self {
        let root = runs_root.join(id);
        Self {
            record: root.join("record"),
            guest: root.join("guest"),
            root,
        }
    }
    pub fn record_file(&self) -> PathBuf {
        self.record.join("run.json")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.record.join("lock")
    }
    pub fn engine_log(&self) -> PathBuf {
        self.record.join("engine.log")
    }
    /// What a `run` program printed to its console (escape codes stripped); the engine's
    /// own diagnostics go to `engine_log`.
    pub fn console_log(&self) -> PathBuf {
        self.record.join("console.log")
    }
    /// A `run` program's own stderr (STD_ERROR_HANDLE), apart from the engine's: written
    /// only on an engine that takes VMMATE_STDERR_FD (engine patch 0169).
    pub fn stderr_log(&self) -> PathBuf {
        self.record.join("stderr.log")
    }
    pub fn artifacts(&self) -> PathBuf {
        self.record.join("artifacts")
    }
}

/// A live run owned by this controller process. Holding it holds the run lock.
#[derive(Debug)]
pub struct Run {
    pub dirs: RunDirs,
    pub rec: RunRecord,
    _lock: crate::lockfile::LockFile,
}

impl Run {
    pub fn create(
        runs_root: &Path,
        env_id: &str,
        engine: &str,
        exe: &str,
        args: &[String],
    ) -> Result<Run> {
        let id = format!("{}-{}", now_ms(), crate::env::new_id());
        let dirs = RunDirs::new(runs_root, &id);
        for d in [&dirs.record, &dirs.guest] {
            std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
        }
        let lock = acquire_lock(&dirs.lock_file())?;
        let rec = RunRecord {
            id,
            env_id: env_id.to_string(),
            engine: engine.to_string(),
            exe: exe.to_string(),
            args: args.to_vec(),
            state: RunState::Created,
            pgid: None,
            leader_start: None,
            created_ms: now_ms(),
            ended_ms: None,
            exit_code: None,
            events: Vec::new(),
        };
        let run = Run {
            dirs,
            rec,
            _lock: lock,
        };
        run.persist()?;
        Ok(run)
    }

    pub fn persist(&self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.rec)
            .map_err(|e| Error::io("serialize run", e.into()))?;
        write_durable(&self.dirs.record_file(), &bytes)
    }

    /// Change state and fsync before returning (the caller acts only after this).
    pub fn transition(&mut self, state: RunState, detail: serde_json::Value) -> Result<()> {
        self.rec.state = state;
        if matches!(
            state,
            RunState::Quiesced | RunState::Exited | RunState::Abandoned
        ) && self.rec.ended_ms.is_none()
        {
            self.rec.ended_ms = Some(now_ms());
        }
        self.rec.events.push(Event {
            at_ms: now_ms(),
            kind: format!("{state:?}").to_lowercase(),
            detail,
        });
        self.persist()
    }

    pub fn event(&mut self, kind: &str, detail: serde_json::Value) -> Result<()> {
        self.rec.events.push(Event {
            at_ms: now_ms(),
            kind: kind.to_string(),
            detail,
        });
        self.persist()
    }
}

/// Exclusive, non-blocking lock. A second holder (another agent, another process) gets
/// Busy naming the holder: the lock file carries the holding controller's pid.
pub fn acquire_lock(path: &Path) -> Result<crate::lockfile::LockFile> {
    acquire_lock_as(path, false)
}

/// The lock file's mark of a holder that took an environment only to read it (`windows`,
/// `screenshot` in a short-lived `vmmate call`): a controller that wants to change the
/// environment waits a few seconds for it instead of failing at once (ui-v1c).
const READER_MARK: &str = " read";

/// [`acquire_lock`]; `reader`: the holder only reads (the file says so, [`lock_holder`]).
pub fn acquire_lock_as(path: &Path, reader: bool) -> Result<crate::lockfile::LockFile> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| Error::io_path("open lock", path, e))?;
    match f.try_lock() {
        Ok(()) => {
            // Best effort: only the message to a second controller and its wait depend on it.
            let _ = mark_lock(&f, reader);
            Ok(crate::lockfile::LockFile::held(f))
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let holder = lock_holder(path).map(|(pid, _)| pid);
            Err(Error::Busy(lock_busy_message(path, holder)))
        }
        Err(std::fs::TryLockError::Error(e)) => Err(Error::io_path("lock", path, e)),
    }
}

/// Write this process as the holder of a lock it holds, as a reader or not (one write, so a
/// second controller never reads half of it).
pub fn mark_lock(f: &File, reader: bool) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    let text = format!(
        "{}{}",
        std::process::id(),
        if reader { READER_MARK } else { "" }
    );
    f.set_len(0)?;
    f.write_all_at(text.as_bytes(), 0)
}

/// The holder a lock file names: its pid, and whether it holds the lock only to read.
pub fn lock_holder(path: &Path) -> Option<(u32, bool)> {
    let t = std::fs::read_to_string(path).ok()?;
    let t = t.trim();
    let (pid, reader) = match t.strip_suffix(READER_MARK) {
        Some(p) => (p, true),
        None => (t, false),
    };
    Some((pid.trim().parse::<u32>().ok()?, reader))
}

/// What a second controller hears: who holds the lock and what to do instead. An
/// environment lock (`envs/<id>.lock`) is held by the controller that last used the
/// environment until that controller exits.
fn lock_busy_message(path: &Path, holder: Option<u32>) -> String {
    let who = match holder {
        Some(pid) => {
            format!("another VMMate controller (pid {pid}: an MCP session or a `vmmate call`)")
        }
        None => "another VMMate controller (an MCP session or a `vmmate call`)".to_string(),
    };
    let env = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".lock"))
        .filter(|_| path.parent().and_then(|p| p.file_name()) == Some("envs".as_ref()));
    match env {
        Some(id) => format!(
            "environment {id} is in use by {who}, which keeps it until it exits. Reads work from any session (windows, controls, find, menus, get_text, screenshot, status, collect_artifacts, run_log); changes go through that session, or env_create your own environment"
        ),
        None => format!("{} is held by {who}", path.display()),
    }
}

/// Load every run record under `runs_root` (skipping unreadable ones).
pub fn load_all(runs_root: &Path) -> Vec<(RunDirs, RunRecord)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(runs_root) else {
        return out;
    };
    for e in entries.flatten() {
        let id = e.file_name().to_string_lossy().into_owned();
        let dirs = RunDirs::new(runs_root, &id);
        if let Ok(bytes) = std::fs::read(dirs.record_file())
            && let Ok(rec) = serde_json::from_slice::<RunRecord>(&bytes)
        {
            out.push((dirs, rec));
        }
    }
    out.sort_by_key(|(_, r)| r.created_ms);
    out
}

/// Whether our child `pid` has exited, without reaping it (its pid stays reserved): None when
/// it cannot be waited for (not our child, or already reaped).
pub(crate) fn exited_unreaped(pid: i32) -> Option<bool> {
    loop {
        // SAFETY: an all-zero siginfo_t is valid; waitid fills it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waitid on one pid; WNOWAIT leaves it unreaped, WNOHANG never blocks.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if r == 0 {
            return Some(info.si_pid != 0);
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return None;
        }
    }
}

/// Start time of a process (seconds, microseconds), or None if it does not exist.
pub fn process_start(pid: i32) -> Option<(u64, u64)> {
    // SAFETY: proc_bsdinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_bsdinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Parent pid and start time of a process from one kernel snapshot (one `proc_pidinfo`),
/// so both describe the same process even if the pid is reaped and reused around the call.
pub fn parent_and_start(pid: i32) -> Option<(i32, (u64, u64))> {
    // SAFETY: proc_bsdinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_bsdinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some((
        info.pbi_ppid as i32,
        (info.pbi_start_tvsec, info.pbi_start_tvusec),
    ))
}

/// Parent pid of a process, or None if it does not exist.
pub fn parent_pid(pid: i32) -> Option<i32> {
    // SAFETY: proc_bsdinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_bsdinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some(info.pbi_ppid as i32)
}

/// Whether a process (or zombie) with this pid exists.
pub fn pid_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks existence and permission.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Resident memory of a process in bytes (for run metrics), or None.
pub fn process_rss(pid: i32) -> Option<u64> {
    // SAFETY: proc_taskinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_taskinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    Some(info.pti_resident_size)
}

/// Kill a whole process group, but only if its leader is the process we recorded
/// (same start time). A recycled pgid belonging to someone else is never touched.
pub fn kill_group_if_ours(pgid: i32, leader_start: Option<(u64, u64)>) -> bool {
    match (process_start(pgid), leader_start) {
        (Some(now), Some(rec)) if now == rec => {
            // SAFETY: killpg with a positive pgid we verified; failure is harmless.
            unsafe { libc::killpg(pgid, libc::SIGKILL) == 0 }
        }
        _ => false,
    }
}

/// Working directory of a process (libproc), or None.
pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    // SAFETY: proc_vnodepathinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_vnodepathinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if n != size {
        return None;
    }
    // SAFETY: vip_path is a NUL-terminated MAXPATHLEN buffer filled by the kernel.
    let raw =
        unsafe { std::slice::from_raw_parts(info.pvi_cdir.vip_path.as_ptr().cast::<u8>(), 1024) };
    let end = raw.iter().position(|&b| b == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&raw[..end])))
}

/// Executable path of a process, or None.
pub fn process_exe(pid: i32) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: buf is writable for its length.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

/// argv[0] of a process (KERN_PROCARGS2). Wine sets it to the Windows path of the program,
/// e.g. `C:\\Program Files\\Mozilla Firefox\\firefox.exe`.
pub fn process_argv0(pid: i32) -> Option<String> {
    process_args(pid, 1).and_then(|mut a| (!a.is_empty()).then(|| a.swap_remove(0)))
}

/// A process's KERN_PROCARGS2 block (argc, exec path, argv, environment) in a buffer of
/// `kern.argmax` bytes. A smaller buffer gets the area's tail, not its head: a process with
/// more than the buffer's worth of arguments then seemed to start its argv with environment
/// strings (engine patch 0045's spares reserve 32 KiB of arguments, and the 16 KiB buffer used
/// before read `CYGWIN=...` as svchost.exe's argv[0]).
pub fn procargs_block(pid: i32) -> Option<Vec<u8>> {
    let mut argmax: libc::c_int = 0;
    let mut sz = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: reads an int into the local.
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut argmax as *mut libc::c_int).cast(),
            &mut sz,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    let cap = if ok && argmax > 0 {
        argmax as usize
    } else {
        1 << 20
    };
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; cap];
    let mut len = buf.len();
    // SAFETY: mib names a valid sysctl; buf is writable for `len` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| {
        buf.truncate(len);
        buf
    })
}

/// The first `max` arguments of a process (KERN_PROCARGS2), argv[0] first.
pub fn process_args(pid: i32, max: usize) -> Option<Vec<String>> {
    let buf = procargs_block(pid)?;
    let len = buf.len();
    if len < 4 {
        return None;
    }
    // Layout: argc (i32), exec path NUL, NUL padding, argv[0] NUL, argv[1] NUL, ...
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?).max(0) as usize;
    let rest = &buf[4..len];
    let after_path = rest.iter().position(|&b| b == 0)?;
    let mut pos = after_path + rest[after_path..].iter().position(|&b| b != 0)?;
    let mut out = Vec::new();
    while out.len() < argc.min(max) && pos < rest.len() {
        let end = pos + rest[pos..].iter().position(|&b| b == 0)?;
        out.push(String::from_utf8_lossy(&rest[pos..end]).into_owned());
        pos = end + 1;
    }
    Some(out)
}

/// Wine's own background programs, present in every running environment.
pub(crate) const WINE_SERVICES: &[&str] = &[
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "svchost.exe",
    "explorer.exe",
    "rpcss.exe",
    "conhost.exe",
    "wineboot.exe",
    "tabtip.exe",
    "mscorsvw.exe",
];

/// Engine processes in `dir` that run an application rather than a Wine service (a
/// launcher that exited may have handed off to them).
pub fn app_pids_in(dir: &Path, engine_image: impl Fn(&Path) -> bool) -> Vec<i32> {
    engine_pids_in(dir, engine_image)
        .into_iter()
        .filter(|&p| {
            process_argv0(p).is_some_and(|a| !is_wine_service(&a) && !is_vmmate_helper(&a))
        })
        .collect()
}

/// True if argv[0] is one of VMMate's own helpers in the environment (the trusted copies
/// `C:\vmmate\staged\vmmate\helper.exe` and `...\x86\helper.exe` the controller runs, and the
/// older `C:\vmmate\helper.exe`, `C:\vmmate\x86\helper.exe`): a persistent one lives next to
/// the app, but is not it.
pub fn is_vmmate_helper(argv0: &str) -> bool {
    is_trusted_helper(argv0)
        || argv0.eq_ignore_ascii_case("C:\\vmmate\\helper.exe")
        || argv0.eq_ignore_ascii_case("C:\\vmmate\\x86\\helper.exe")
}

/// True if argv[0] is one of the trusted helper copies (below the write-denied `staged`).
pub fn is_trusted_helper(argv0: &str) -> bool {
    argv0.eq_ignore_ascii_case("C:\\vmmate\\staged\\vmmate\\helper.exe")
        || argv0.eq_ignore_ascii_case("C:\\vmmate\\staged\\vmmate\\x86\\helper.exe")
}

/// True if argv[0] (a Windows or Unix path) names one of Wine's own background programs.
/// An empty program name counts as a service too: it is never the launched application.
pub fn is_wine_service(argv0: &str) -> bool {
    let base = argv0
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    base.is_empty() || WINE_SERVICES.contains(&base.as_str())
}

/// SIGKILL every process of this user whose working directory is `server_dir` and whose
/// executable lies inside `engine_root`: the wineserver of exactly one environment.
/// Used when `wineserver -k` did not stop it (observed: a server outliving its prefix).
pub fn kill_servers_in(server_dir: &Path, engine_root: &Path) -> usize {
    kill_engine_processes(|e| e.starts_with(engine_root), |c| c == server_dir)
}

/// The process holding a wineserver's lock (`<server_dir>/lock`, byte 0, write lock): the
/// running wineserver of exactly that environment, found the way `wineserver -k` finds it.
/// The file is opened read-only and never created; this process holds no lock on it, so
/// closing it releases nothing.
pub fn server_lock_owner(server_dir: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    // The server dir is guest-writable: no link followed (a serial node), no blocking open (a
    // FIFO), only a regular file.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(server_dir.join("lock"))
        .ok()?;
    if !f.metadata().ok()?.file_type().is_file() {
        return None;
    }
    // SAFETY: a zeroed flock is a valid value; every field read by F_GETLK is set below.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    fl.l_start = 0;
    fl.l_len = 1;
    // SAFETY: f is an open descriptor and fl a valid, writable flock.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETLK, &mut fl) } == -1 {
        return None;
    }
    (fl.l_type != libc::F_UNLCK as libc::c_short && fl.l_pid > 0).then_some(fl.l_pid)
}

/// The holder of `server_dir`'s lock if it is that environment's wineserver: it runs from
/// `server_dir` with the engine's wineserver image (`engine_root`/.../wineserver*). A guest can take the lock itself (the
/// server directory is writable to it), so the holder alone proves nothing.
pub fn verified_server(server_dir: &Path, engine_root: &Path) -> Option<i32> {
    let pid = server_lock_owner(server_dir)?;
    (process_cwd(pid).as_deref() == Some(server_dir)
        && process_exe(pid).is_some_and(|e| {
            e.starts_with(engine_root)
                && e.file_name()
                    .is_some_and(|n| n.as_encoded_bytes().starts_with(b"wineserver"))
        }))
    .then_some(pid)
}

/// Ask exactly one environment's wineserver to shut down the way `wineserver -k` does
/// (SIGINT: it SIGKILLs its clients, flushes the registry and exits). Sent from the
/// controller because the sandbox lets a process signal only its own sandbox instance: a
/// `wineserver -k` spawned under a fresh profile cannot reach a server that another call
/// started, so it returned at once and stop waited out the 5 s fallback. The
/// lock owner is signalled only if it runs from `server_dir` with an executable inside
/// `engine_root`. Returns the server's pid when it was signalled.
pub fn signal_server(server_dir: &Path, engine_root: &Path) -> Option<i32> {
    let pid = verified_server(server_dir, engine_root)?;
    // SAFETY: signalling the verified wineserver of this environment; SIGCONT as
    // `wineserver -k` does, in case it is stopped.
    let ok = unsafe { libc::kill(pid, libc::SIGINT) } == 0;
    // SAFETY: as above: the verified wineserver of this environment
    unsafe { libc::kill(pid, libc::SIGCONT) };
    ok.then_some(pid)
}

/// Wait until process `pid` (not necessarily our child) has exited, event-driven
/// (kqueue `EVFILT_PROC`/`NOTE_EXIT`): true if it is gone within `limit`.
pub fn wait_pid_exit(pid: i32, limit: std::time::Duration) -> bool {
    // SAFETY: kqueue has no preconditions; the descriptor is closed below.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return false;
    }
    let ev = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let ts = libc::timespec {
        tv_sec: limit.as_secs() as libc::time_t,
        tv_nsec: limit.subsec_nanos() as libc::c_long,
    };
    // SAFETY: zeroed kevent is a valid out-buffer.
    let mut out: libc::kevent = unsafe { std::mem::zeroed() };
    // SAFETY: kq is open; ev, out and ts are valid for the call.
    let n = unsafe { libc::kevent(kq, &ev, 1, &mut out, 1, &ts) };
    // SAFETY: closing the kqueue we opened.
    unsafe { libc::close(kq) };
    // Registering on a pid that is already gone fails with ESRCH (n = -1, or an EV_ERROR
    // event): gone either way.
    if n < 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    n == 1 && (out.flags & libc::EV_ERROR == 0 || out.data == libc::ESRCH as isize)
}

/// SIGKILL every engine process (`engine_image` accepts its executable) of this user whose
/// working directory is inside `dir`. Wine's service processes (services.exe, plugplay,
/// winedevice, explorer /desktop, rpcss, svchost) do not reliably exit when their
/// wineserver dies: with msync they block on Mach semaphores, not the server socket, and
/// live on for hours, each one a Dock icon (compat suite, 2026-10-13: 232 leaked from ~35
/// destroyed environments). Called after every wineserver stop.
pub fn kill_engine_processes_in(dir: &Path, engine_image: impl Fn(&Path) -> bool) -> usize {
    kill_engine_processes(engine_image, |c| c.starts_with(dir))
}

/// SIGKILL engine processes whose working directory lies in an environment under `root`
/// that no longer exists (leaked before `kill_engine_processes_in` existed, or by a
/// controller that died mid-destroy). `owned` says whether an entry name under `root` is
/// one of ours. Live environments are never touched.
pub fn kill_orphans_under(
    root: &Path,
    engine_image: impl Fn(&Path) -> bool,
    owned: impl Fn(&str) -> bool,
) -> usize {
    kill_engine_processes(engine_image, |c| {
        c.strip_prefix(root)
            .ok()
            .and_then(|rest| rest.components().next())
            .and_then(|n| n.as_os_str().to_str())
            .is_some_and(|n| owned(n) && !root.join(n).exists())
    })
}

fn kill_engine_processes(
    engine_image: impl Fn(&Path) -> bool,
    cwd_matches: impl Fn(&Path) -> bool,
) -> usize {
    let is_engine = |p: i32| engine_process_matches(p, &engine_image, &cwd_matches);
    kill_verified(&SysProcs, SysProcs.list(), |_, p| is_engine(p))
}

/// SIGKILL each of `pids` that `matches` (asked with the ops and the pid), without a pid reuse
/// between the check and the signal reaching another process (fix-ctl, review S1): the start
/// time is read before the check; the process is stopped; then the start time and the check
/// are taken again on the stopped process (which can no longer change its directory, image or
/// sandbox) and only an unchanged one is killed; anything else gets SIGCONT back.
fn kill_verified<O: ProcOps>(ops: &O, pids: Vec<i32>, matches: impl Fn(&O, i32) -> bool) -> usize {
    let me = std::process::id() as i32;
    let mut killed = 0;
    for pid in pids {
        if pid <= 0 || pid == me {
            continue;
        }
        let Some(before) = ops.start(pid) else {
            continue;
        };
        if !matches(ops, pid) {
            continue;
        }
        // tracked before the stop: an exit between the two finds it (`release_held_stops`)
        ops.track(pid, Some(before));
        if ops.signal(pid, libc::SIGSTOP).is_err() {
            ops.track(pid, None);
            continue;
        }
        if ops.start(pid) != Some(before) || !matches(ops, pid) {
            // another process now holds the pid (or it is no longer ours): let it run on
            let _ = ops.signal(pid, libc::SIGCONT);
            ops.track(pid, None);
            continue;
        }
        if ops.signal(pid, libc::SIGKILL).is_ok() {
            killed += 1;
        } else {
            // never left stopped
            let _ = ops.signal(pid, libc::SIGCONT);
        }
        ops.track(pid, None);
    }
    killed
}

/// The processes a sweep of this controller holds SIGSTOPped right now (pid, start time): between
/// a stop and its SIGKILL or SIGCONT. [`release_held_stops`] ends them when the controller exits
/// mid-sweep (a termination signal's `_exit`, a panic: `panic = "abort"` runs no destructor), so no
/// process of an environment is ever left stopped by a controller that went away (sweep1,
/// 2026-11-02: an environment's process found stopped after its controller was ended mid-stop).
type Held = Vec<(i32, (u64, u64))>;
static HELD_STOPS: std::sync::Mutex<Held> = std::sync::Mutex::new(Vec::new());

/// Set by [`release_held_stops`] (the controller is exiting): from then on a sweep still running on
/// another thread does not hold what it is about to stop; `track` kills it at once instead, so
/// nothing it stops after the release is left stopped by the `_exit` that follows.
static EXITING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// SIGKILL `pid` if it is still the process that started at `start`.
fn kill_if_same(pid: i32, start: (u64, u64)) -> bool {
    // SAFETY: a process this controller checked as an environment's (about to be stopped and
    // killed), still that process (its start time).
    process_start(pid) == Some(start) && unsafe { libc::kill(pid, libc::SIGKILL) } == 0
}

/// `SysProcs::track` with the exit flag read under the list's lock (`release_held_stops` sets it
/// before it takes the lock, so a track after the release's drain sees it).
fn track_held(pid: i32, held: Option<(u64, u64)>) {
    track_with(pid, held, &EXITING)
}

/// [`track_held`] with the exit flag `exiting` (a test's own: the real one ends every sweep).
fn track_with(pid: i32, held: Option<(u64, u64)>, exiting: &std::sync::atomic::AtomicBool) {
    let Some(mut g) = held_stops() else {
        // the lock could not be had (only a stuck holder): when exiting, end it here anyway
        if let Some(s) = held
            && exiting.load(std::sync::atomic::Ordering::SeqCst)
        {
            kill_if_same(pid, s);
        }
        return;
    };
    g.retain(|(p, _)| *p != pid);
    if let Some(s) = held {
        if exiting.load(std::sync::atomic::Ordering::SeqCst) {
            drop(g);
            kill_if_same(pid, s);
        } else {
            g.push((pid, s));
        }
    }
}

fn held_stops() -> Option<std::sync::MutexGuard<'static, Held>> {
    // never blocks for long: the holders only push or remove an entry (and a panic hook may run on
    // a thread that holds it: give up rather than deadlock)
    for _ in 0..200 {
        match HELD_STOPS.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
        }
    }
    None
}

/// SIGKILL every process a sweep of this controller holds stopped (each was verified as the
/// environment's and was about to be killed; one whose pid changed hands, by its start time, is
/// left alone). For the exit paths that skip the sweep's own end: the mcp controller's signal
/// handling before its `_exit`, and the panic hook. Returns how many were killed.
pub fn release_held_stops() -> usize {
    EXITING.store(true, std::sync::atomic::Ordering::SeqCst);
    release_held(|_| true)
}

/// [`release_held_stops`] for the held processes `only` accepts.
fn release_held(only: impl Fn(i32) -> bool) -> usize {
    let held: Held = match held_stops() {
        Some(mut g) => {
            let (take, keep) = g.drain(..).partition(|(p, _)| only(*p));
            *g = keep;
            take
        }
        None => return 0,
    };
    held.into_iter()
        .filter(|&(p, s)| kill_if_same(p, s))
        .count()
}

/// What the stop sweeps ask the kernel about a process: a seam, so a test can play a pid that
/// changes hands between a check and a signal.
trait ProcOps {
    /// The process's start time; None when no process has the pid.
    fn start(&self, pid: i32) -> Option<(u64, u64)>;
    /// Send `sig`; the errno on failure.
    fn signal(&self, pid: i32, sig: i32) -> std::result::Result<(), i32>;
    /// This user's processes.
    fn list(&self) -> Vec<i32>;
    /// A process's children.
    fn children(&self, pid: i32) -> Vec<i32>;
    /// Its sandbox instance is frozen (`fork_frozen`), or it cannot be told.
    fn frozen(&self, pid: i32) -> bool;
    /// `pid` is now held stopped by a sweep (Some: its start time), or no longer (None: killed or
    /// resumed): the record [`release_held_stops`] works from.
    fn track(&self, pid: i32, held: Option<(u64, u64)>);
}

/// The real kernel.
struct SysProcs;

impl ProcOps for SysProcs {
    fn start(&self, pid: i32) -> Option<(u64, u64)> {
        process_start(pid)
    }
    fn signal(&self, pid: i32, sig: i32) -> std::result::Result<(), i32> {
        // SAFETY: callers signal only a process they checked (and stopped) as one of the
        // environment's, verified again by its start time; SIGCONT undoes a stop otherwise.
        if unsafe { libc::kill(pid, sig) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EPERM))
        }
    }
    fn list(&self) -> Vec<i32> {
        uid_pids()
    }
    fn children(&self, pid: i32) -> Vec<i32> {
        child_pids(pid)
    }
    fn frozen(&self, pid: i32) -> bool {
        fork_frozen(pid) != Some(false)
    }
    fn track(&self, pid: i32, held: Option<(u64, u64)>) {
        track_held(pid, held)
    }
}

/// What stopping one candidate of the sandbox sweep came to.
#[derive(Debug, PartialEq, Eq)]
enum StopOutcome {
    /// Stopped, verified as the environment's process with this start time.
    Stopped((u64, u64)),
    /// Not the environment's.
    NotOurs,
    /// Gone before its check (or its check could not be made).
    Vanished,
    /// Gone, or the pid changed hands, between the check and the stop (resumed if stopped).
    Gone,
    /// It cannot be signalled.
    NoPerm,
}

/// Stop `pid` if it is the environment's (`ours`: the sandbox check), never another process
/// that took over its pid meanwhile (fix-ctl, review S1): the start time is read before the
/// check and again after SIGSTOP, and the check is made again on the stopped process; a
/// mismatch gets SIGCONT.
fn stop_if_ours<O: ProcOps>(ops: &O, pid: i32, ours: impl Fn(i32) -> Option<bool>) -> StopOutcome {
    let Some(before) = ops.start(pid) else {
        return StopOutcome::Vanished;
    };
    match ours(pid) {
        Some(false) => return StopOutcome::NotOurs,
        None => return StopOutcome::Vanished,
        Some(true) => {}
    }
    // tracked before the stop: an exit between the two finds it (`release_held_stops`)
    ops.track(pid, Some(before));
    match ops.signal(pid, libc::SIGSTOP) {
        Ok(()) => {}
        Err(e) => {
            ops.track(pid, None);
            return if e == libc::ESRCH {
                StopOutcome::Gone
            } else {
                StopOutcome::NoPerm
            };
        }
    }
    if ops.start(pid) != Some(before) || ours(pid) != Some(true) {
        let _ = ops.signal(pid, libc::SIGCONT);
        ops.track(pid, None);
        return StopOutcome::Gone;
    }
    // held: the caller kills it (`kill_sandboxed_with`, at the end of this pass)
    StopOutcome::Stopped(before)
}

// ---- an environment's processes by their sandbox (audit 2026-10-18, H1) ----
//
// Working directory and image find Wine's own processes, but a guest can leave both behind: a
// process that changes directory out of the environment, or execs a non-engine binary (the
// profile allows process-exec* and reads of /bin and /usr), or calls setsid. It stays confined,
// and its sandbox is what identifies it: the kernel keeps a process's sandbox across exec,
// chdir and setsid, and only an environment's profile lets a process write that environment's
// directory and nothing beside it.

unsafe extern "C" {
    /// libsystem_sandbox: 0 allowed, 1 denied (or the process is not visible). `operation` null
    /// with type 0 asks whether the process is sandboxed at all.
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        ty: libc::c_int,
        ...
    ) -> libc::c_int;
    static SANDBOX_CHECK_NO_REPORT: libc::c_int;
    static SANDBOX_CHECK_NOFOLLOW: libc::c_int;
}
const SANDBOX_FILTER_PATH: libc::c_int = 1;

/// `pid`'s sandbox verdict for `operation` on the existing path `path`: Some(true) allowed,
/// Some(false) denied, None when it cannot be told (the process is gone).
fn sandbox_allows(pid: i32, operation: &std::ffi::CStr, path: &std::ffi::CStr) -> Option<bool> {
    sandbox_allows_flags(pid, operation, path, 0)
}

/// `sandbox_allows` with the last path component taken as it is: a symlink planted there is
/// judged by its own path, not its target.
fn sandbox_allows_nofollow(
    pid: i32,
    operation: &std::ffi::CStr,
    path: &std::ffi::CStr,
) -> Option<bool> {
    // SAFETY: reading an exported constant of libsystem_sandbox.
    sandbox_allows_flags(pid, operation, path, unsafe { SANDBOX_CHECK_NOFOLLOW })
}

fn sandbox_allows_flags(
    pid: i32,
    operation: &std::ffi::CStr,
    path: &std::ffi::CStr,
    extra: libc::c_int,
) -> Option<bool> {
    // SAFETY: valid C strings; the variadic argument is the path filter's `const char *`.
    let r = unsafe {
        sandbox_check(
            pid,
            operation.as_ptr(),
            SANDBOX_FILTER_PATH | SANDBOX_CHECK_NO_REPORT | extra,
            path.as_ptr(),
        )
    };
    match r {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// Whether `pid` is sandboxed: None when it cannot be told (the process is gone).
pub(crate) fn sandboxed(pid: i32) -> Option<bool> {
    // SAFETY: no filter argument for a null operation.
    match unsafe { sandbox_check(pid, core::ptr::null(), 0) } {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Whether `pid`'s sandbox now denies it process creation (its instance was frozen,
/// `policy::FREEZE_FLAG`): Some(false) for an unsandboxed process or one that may still fork,
/// None when it cannot be told (the process is gone).
pub fn fork_frozen(pid: i32) -> Option<bool> {
    // SAFETY: a valid C string; no filter argument (type 0 with the no-report flag).
    match unsafe { sandbox_check(pid, c"process-fork".as_ptr(), SANDBOX_CHECK_NO_REPORT) } {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// This user's processes: by effective and by real uid (a guest that exec'd a setuid binary
/// keeps our real uid, and `kill` as us still reaches it).
fn uid_pids() -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4; // <libproc.h>
    const PROC_RUID_ONLY: u32 = 5;
    let me = std::process::id() as i32;
    let mut all = Vec::new();
    for kind in [PROC_UID_ONLY, PROC_RUID_ONLY] {
        let mut pids = vec![0i32; 8192];
        // SAFETY: getuid has no preconditions; pids is writable for its byte size.
        let n = unsafe {
            libc::proc_listpids(
                kind,
                libc::getuid(),
                pids.as_mut_ptr().cast(),
                (pids.len() * 4) as libc::c_int,
            )
        };
        if n > 0 {
            pids.truncate(n as usize / 4);
            all.extend(pids.into_iter().filter(|&p| p > 0 && p != me));
        }
    }
    all.sort_unstable();
    all.dedup();
    all
}

/// The paths a process's sandbox is asked about to tell whether it is the environment's.
struct SandboxProbe {
    root: std::ffi::CString,
    parent: std::ffi::CString,
    engine: std::ffi::CString,
    server: Option<std::ffi::CString>,
    /// The server directory's (dev, ino) when the probe was made; None if it was not there.
    server_id: Option<(u64, u64)>,
}

/// A directory's identity, not following a symlink.
fn dir_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(p).ok()?;
    m.is_dir().then(|| (m.dev(), m.ino()))
}

impl SandboxProbe {
    fn new(root: &Path, engine_root: &Path, server_dir: Option<&Path>) -> Option<Self> {
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok();
        (root.is_dir() && engine_root.is_dir()).then_some(())?;
        // not required to exist: the guest can delete it (see `check`)
        let server = match server_dir {
            Some(d) => Some(c(d)?),
            None => None,
        };
        let server_id = server_dir.and_then(dir_id);
        Some(Self {
            root: c(root)?,
            parent: c(root.parent()?)?,
            engine: c(engine_root)?,
            server,
            server_id,
        })
    }

    /// Confined by an environment profile for `root`: sandboxed, may write `root`, may not
    /// write its parent, may read the engine and may write the environment's server
    /// directory (every profile of this environment does; a foreign sandboxed app holding a
    /// folder extension for `root` does not, and the guest cannot swap that directory: its
    /// parent is not writable to it).
    fn matches(&self, pid: i32) -> bool {
        self.check(pid) == Some(true)
    }

    /// `matches`, or None when the process went away during the checks.
    fn check(&self, pid: i32) -> Option<bool> {
        if !sandboxed(pid)? {
            return Some(false);
        }
        if !(sandbox_allows_nofollow(pid, c"file-write-data", &self.root)?
            && !sandbox_allows(pid, c"file-write-data", &self.parent)?
            && sandbox_allows(pid, c"file-read-data", &self.engine)?)
        {
            return Some(false);
        }
        // The server directory only tells a foreign app apart, and the guest can delete, rename
        // or replace it, or plant a symlink there (it may write the path itself). Taken without
        // following (a symlink is judged by its own path), and a denial counts only when it
        // holds three times with the directory the probe started with in place before and after
        // each query: a missing path is "denied" too, so a deleted, replaced or flipping
        // directory never lets a process off. (APFS never reuses an inode number, so a
        // recreated directory is not the same one; a guest renaming the original out and back
        // would have to win every one of these windows on every pass.)
        let Some(sd) = &self.server else {
            return Some(true);
        };
        let p = Path::new(std::ffi::OsStr::from_bytes(sd.as_bytes()));
        let here = || self.server_id.is_some() && dir_id(p) == self.server_id;
        for _ in 0..3 {
            if !here()
                || sandbox_allows_nofollow(pid, c"file-write-data", sd) != Some(false)
                || !here()
            {
                return Some(true);
            }
        }
        Some(false)
    }
}

/// This user's processes confined to the environment (or base tree) at `root` whose profile
/// names `engine_root`: Wine's processes, the environment's hosts and helpers, and anything a
/// guest started from them, whatever its working directory, image or session. `root`,
/// `engine_root` and `server_dir` (the environment's wineserver directory; None only in tests)
/// are real paths that exist (the checks resolve them).
pub fn sandboxed_pids_in(root: &Path, engine_root: &Path, server_dir: Option<&Path>) -> Vec<i32> {
    let Some(probe) = SandboxProbe::new(root, engine_root, server_dir) else {
        return vec![];
    };
    uid_pids()
        .into_iter()
        .filter(|&p| probe.matches(p))
        .collect()
}

/// [`sandboxed_pids_in`] limited to the processes `pre` accepts (checked first: a cheap filter
/// spares the sandbox checks of every other process).
pub fn sandboxed_pids_matching(
    root: &Path,
    engine_root: &Path,
    server_dir: Option<&Path>,
    pre: impl Fn(i32) -> bool,
) -> Vec<i32> {
    let Some(probe) = SandboxProbe::new(root, engine_root, server_dir) else {
        return vec![];
    };
    uid_pids()
        .into_iter()
        .filter(|&p| pre(p) && probe.matches(p))
        .collect()
}

/// The children of `pid` (zombies included), from the kernel's process tree. The buffer
/// grows while it is full (up to 4096: a guest's many newer children must not push an
/// older one, the chain's successor, out of it; the kernel lists newest first).
fn child_pids(pid: i32) -> Vec<i32> {
    let mut cap = 256usize;
    loop {
        let mut pids = vec![0i32; cap];
        // SAFETY: pids is writable for its byte size.
        let n = unsafe {
            libc::proc_listchildpids(
                pid,
                pids.as_mut_ptr().cast(),
                (pids.len() * 4) as libc::c_int,
            )
        };
        // proc_listchildpids returns a count of pids on Darwin (not bytes, unlike
        // proc_listpids); clamp either way
        let n = (n.max(0) as usize).min(pids.len());
        if n == pids.len() && cap < 4096 {
            cap *= 2;
            continue;
        }
        pids.truncate(n);
        pids.retain(|&p| p > 0);
        return pids;
    }
}

/// How long a sweep goes on after it last stopped a process, and its hard bound.
const SWEEP_QUIET_BOUND: std::time::Duration = std::time::Duration::from_secs(10);
const SWEEP_HARD_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

/// Kill every process confined to the environment at `root` (`sandboxed_pids_in`), except
/// those `keep` names. A guest can fork while a list is taken, so each process found is
/// stopped at once (SIGSTOP right after its check; a stopped process soon forks no more), its
/// children are stopped from the kernel's process tree, and everything a pass stopped is killed at
/// the end of that pass; the list is taken again until three passes in a row find nobody new and
/// lose nobody mid-check. Returns how many were killed.
///
/// A process is held stopped for at most one pass, never across the sweep (up to 60 s): a
/// controller ended mid-sweep (SIGKILL after its grace) left everything the sweep had stopped
/// stopped for good, and an environment reused right away found its processes frozen (sweep1,
/// 2026-11-02). Holding them longer bought nothing: each one's children are read once, right
/// after its stop, and a child forked after that read is found by the next listing either way.
///
/// A fork chain (each member forks its successor and exits) has one live member at a time,
/// and under load a whole listing and its checks can take longer than a member lives
/// (2026-10-26: about 2 s per pass at load 900; the sweep gave up at its 10 s bound with
/// the chain still running). This makes the chain much harder to outrun; it does not make
/// it impossible (a member that exits before its check orphans its successor to launchd, and
/// the sweep is back to listing speed):
/// - processes born since the previous listing are checked first, newest (highest pid) first:
///   the live member is the newest (pids wrap; a wrapped one is still checked in this pass);
/// - each process stopped has its children stopped at once, and theirs, from the kernel's
///   process tree: a stopped parent keeps its link to a child it forked before the stop, so
///   the chain is followed at the speed of a few calls, not of a listing;
/// - the 10 s bound counts from the last process stopped (not from the start), up to a hard
///   bound of 60 s. Only a stop extends it: a vanished new process (anyone's: a build's
///   compilers too) or one that cannot be signalled keeps the passes going but not the time.
///
/// Each stopped process's start time is recorded and checked again right before its
/// SIGKILL: a pid that changed hands meanwhile (another guest process killed the stopped one
/// and the pid was reused) is not killed, and a pid killed in an earlier pass is skipped only
/// while it is still that process (a chain member may get a freed pid within the sweep).
pub fn kill_sandboxed_in(
    root: &Path,
    engine_root: &Path,
    server_dir: Option<&Path>,
    keep: impl Fn(i32) -> bool,
) -> usize {
    kill_sandboxed_counting(root, engine_root, server_dir, keep).killed
}

/// What a sweep did ([`kill_sandboxed_counting`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sweep {
    /// Processes killed.
    pub killed: usize,
    /// Of those, the ones whose sandbox instance was not frozen when they were stopped (no
    /// leader or host, or one that was gone or did not freeze it): stopped by the sweep alone
    /// (containment.md 4.2).
    pub unfrozen: usize,
}

/// [`kill_sandboxed_in`], also counting the processes it stopped in instances that were not
/// frozen (one `sandbox_check` each, before its SIGSTOP).
pub fn kill_sandboxed_counting(
    root: &Path,
    engine_root: &Path,
    server_dir: Option<&Path>,
    keep: impl Fn(i32) -> bool,
) -> Sweep {
    let Some(probe) = SandboxProbe::new(root, engine_root, server_dir) else {
        return Sweep::default();
    };
    kill_sandboxed_with(&SysProcs, |p| probe.check(p), keep)
}

/// `kill_sandboxed_counting` over `ops` (the kernel, or a test's) with `ours` the sandbox check.
fn kill_sandboxed_with<O: ProcOps>(
    ops: &O,
    ours: impl Fn(i32) -> Option<bool>,
    keep: impl Fn(i32) -> bool,
) -> Sweep {
    let start = std::time::Instant::now();
    let mut last_stop = start;
    // pid -> the start time of the process with that pid this sweep killed (or tried to)
    let mut handled: std::collections::HashMap<i32, (u64, u64)> = std::collections::HashMap::new();
    let mut n = Sweep::default();
    // A process found between the listing and its check may already have forked its successor
    // and exited: a pass is quiet only when it stopped nobody, and no process born since the
    // previous listing vanished before its check (a chain member's signature; older exits
    // elsewhere and zombies, which sandbox_check cannot look up, do not count).
    let mut quiet = 0;
    let mut seen: Vec<i32> = Vec::new(); // the last listing, sorted
    loop {
        let now_t = std::time::Instant::now();
        if quiet >= 3
            || now_t.duration_since(start) >= SWEEP_HARD_BOUND
            || now_t.duration_since(last_stop) >= SWEEP_QUIET_BOUND
        {
            break;
        }
        let mut busy = false;
        let now = ops.list();
        let (mut order, mut old): (Vec<i32>, Vec<i32>) =
            now.iter().partition(|p| seen.binary_search(p).is_err());
        order.sort_unstable_by(|a, b| b.cmp(a));
        old.sort_unstable_by(|a, b| b.cmp(a));
        order.extend(old);
        let prev = std::mem::replace(&mut seen, now);
        // this pass's stops: pid, its start time, whether its instance was frozen
        let mut held: Vec<(i32, (u64, u64), bool)> = Vec::new();
        for pid in order {
            // the process and, once it is stopped, its descendants (a worklist: a chain is deep)
            let mut work = vec![pid];
            while let Some(pid) = work.pop() {
                if keep(pid) {
                    continue;
                }
                if let Some(s) = handled.get(&pid)
                    && ops.start(pid).is_none_or(|now| now == *s)
                {
                    // killed already: gone, or a zombie until reaped (not a vanished newcomer,
                    // which would keep the passes going)
                    continue;
                }
                match stop_if_ours(ops, pid, &ours) {
                    StopOutcome::NotOurs => continue,
                    StopOutcome::Vanished => {
                        busy |= prev.binary_search(&pid).is_err() && !prev.is_empty();
                        continue;
                    }
                    StopOutcome::Stopped(started) => {
                        // (the instance's freeze does not change with the stop; gone meanwhile:
                        // not counted as unfrozen)
                        handled.insert(pid, started);
                        held.push((pid, started, ops.frozen(pid)));
                        last_stop = std::time::Instant::now();
                        busy = true;
                        // its children so far (a thread already inside fork may still add one
                        // after the stop: the next listing finds it); each is checked like any
                        // other
                        work.extend(ops.children(pid));
                    }
                    // gone after its check (maybe a chain member), or its pid changed hands
                    StopOutcome::Gone => busy = true,
                    // it cannot be signalled: not busy, or it would hold every pass
                    StopOutcome::NoPerm => {}
                }
            }
        }
        // End of the pass: everything it stopped (and every descendant reachable through them)
        // goes now, not after the last pass.
        for (pid, started, frozen) in held {
            // the same process as the one stopped (a pid reused meanwhile is someone else's: it
            // was never stopped by us, nothing to undo)
            if ops.start(pid) == Some(started) {
                // stopped by us above as one of this environment's processes, and still that
                // process (its start time)
                if ops.signal(pid, libc::SIGKILL).is_ok() {
                    n.killed += 1;
                    n.unfrozen += usize::from(!frozen);
                } else {
                    // never left stopped
                    let _ = ops.signal(pid, libc::SIGCONT);
                }
            }
            ops.track(pid, None);
        }
        quiet = if busy { 0 } else { quiet + 1 };
    }
    n
}

/// This user's engine processes (`engine_image` accepts the executable) whose working
/// directory is inside `dir`: the processes that own an environment's windows.
pub fn engine_pids_in(dir: &Path, engine_image: impl Fn(&Path) -> bool) -> Vec<i32> {
    engine_pids(engine_image, |c| c.starts_with(dir))
}

fn engine_pids(
    engine_image: impl Fn(&Path) -> bool,
    cwd_matches: impl Fn(&Path) -> bool,
) -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4; // <libproc.h>
    let mut pids = vec![0i32; 8192];
    // SAFETY: getuid has no preconditions; pids is writable for its byte size.
    let n = unsafe {
        libc::proc_listpids(
            PROC_UID_ONLY,
            libc::getuid(),
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as libc::c_int,
        )
    };
    if n <= 0 {
        return vec![];
    }
    let me = std::process::id() as i32;
    pids[..(n as usize / 4)]
        .iter()
        .copied()
        .filter(|&p| p > 0 && p != me)
        .filter(|&p| engine_process_matches(p, &engine_image, &cwd_matches))
        .collect()
}

/// `pid` runs an engine image (`engine_image`) with its working directory where `cwd_matches`.
fn engine_process_matches(
    pid: i32,
    engine_image: &impl Fn(&Path) -> bool,
    cwd_matches: &impl Fn(&Path) -> bool,
) -> bool {
    process_cwd(pid).is_some_and(|c| cwd_matches(&c))
        && process_exe(pid).is_some_and(|e| engine_image(&e))
}

/// Free bytes on the volume holding `path`.
pub fn free_bytes(path: &Path) -> Result<u64> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // SAFETY: statfs is plain C data; all-zero is a valid value
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and s a writable statfs.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return Err(Error::io("statfs", std::io::Error::last_os_error()));
    }
    Ok(s.f_bavail * s.f_bsize as u64)
}

// ---- retention (hygiene-3 lane) ----
//
// Every run leaves `runs/<ms>-<id>/` (run.json, engine.log, console.log, artifacts, the guest
// directory): 14,224 of them, 2.0 GB, on a single Mac on 2026-10-30. The controller prunes
// them at its start, in the background: runs older than `VMMATE_RUNS_KEEP_DAYS` (default 14;
// 0: no age limit) go, then the oldest until the rest fit in `VMMATE_RUNS_CAP_MB` (default
// 1024; 0: no cap). The newest [`Retention::keep_min`] always stay, and so does a live run: its
// lock held (another controller's), its state live with a process left in its process group
// (or its leader still there), a live state without a process group recorded in its first
// hour, or no record yet in its first hour. Recipe records (`recipe-*`: the person's verified
// files) are not touched.
//
// The pass never slows a command (hygiene-3b): it runs on a detached thread nobody joins (a
// process that exits mid-delete leaves the rest to the next pass); it runs at most once every
// [`PRUNE_EVERY_MS`] ([`prune_runs_throttled`]: a stamp file, under a lock so two controllers
// never prune at once); a pass removes at most [`Retention::max_runs`] runs in
// [`Retention::budget_ms`] (a pass that stops early leaves the stamp alone: the next start
// continues); and sizes are walked only until the cap is met (every older run is then over it).

/// How many runs `prune_runs` keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retention {
    /// Runs older than this go (0: no age limit).
    pub keep_ms: u64,
    /// The runs kept fit in this many bytes (0: no cap).
    pub cap_bytes: u64,
    /// The newest this many always stay.
    pub keep_min: usize,
    /// A pass removes at most this many runs ...
    pub max_runs: usize,
    /// ... and stops starting removals after this many milliseconds (0: no bound).
    pub budget_ms: u64,
}

impl Retention {
    /// From `VMMATE_RUNS_KEEP_DAYS` (default 14) and `VMMATE_RUNS_CAP_MB` (default 1024).
    pub fn from_env() -> Self {
        let num = |k: &str| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        };
        Retention {
            keep_ms: num("VMMATE_RUNS_KEEP_DAYS")
                .unwrap_or(14)
                .saturating_mul(86_400_000),
            cap_bytes: num("VMMATE_RUNS_CAP_MB")
                .unwrap_or(1024)
                .saturating_mul(1 << 20),
            keep_min: 50,
            max_runs: 2000,
            budget_ms: 30_000,
        }
    }
}

/// A pass of [`prune_runs_throttled`] at most this often (6 h).
pub const PRUNE_EVERY_MS: u64 = 6 * 3_600_000;
/// The stamp under the runs root: the time (ms) the last complete pass started.
const PRUNE_STAMP: &str = ".prune-stamp";
/// Held while a pass runs.
const PRUNE_LOCK: &str = ".prune.lock";

/// What `prune_runs` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    pub runs: usize,
    pub bytes: u64,
    /// Candidates kept because they were live.
    pub live: usize,
    /// The pass stopped at its bound ([`Retention::max_runs`], [`Retention::budget_ms`]) with
    /// runs left to look at.
    pub more: bool,
}

/// A run directory's name: `<created ms>-<hex id>` (None: not a run's).
fn run_dir_ms(name: &str) -> Option<u64> {
    let (ms, id) = name.split_once('-')?;
    (!ms.is_empty()
        && ms.bytes().all(|b| b.is_ascii_digit())
        && !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_hexdigit()))
    .then(|| ms.parse().ok())
    .flatten()
}

/// Bytes under `dir` (symbolic links not followed; what cannot be read counts nothing).
fn dir_bytes(dir: &Path) -> u64 {
    dir_bytes_upto(dir, u64::MAX)
}

/// [`dir_bytes`], the walk stopped once the total is over `limit` (then some total over it).
fn dir_bytes_upto(dir: &Path, limit: u64) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if total > limit {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                continue;
            };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                use std::os::unix::fs::MetadataExt;
                total = total.saturating_add(m.blocks() * 512);
            }
        }
    }
    total
}

/// The run lock of `dirs` taken, if the run is not live (None: live, or not known not to be).
/// Held while its directory is removed, so a controller cannot take it meanwhile.
fn lock_if_dead(
    dirs: &RunDirs,
    created_ms: u64,
    now_ms: u64,
) -> Option<Option<crate::lockfile::LockFile>> {
    let rec = std::fs::read(dirs.record_file())
        .ok()
        .and_then(|b| serde_json::from_slice::<RunRecord>(&b).ok());
    let lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(dirs.lock_file())
    {
        Ok(f) => match f.try_lock() {
            Ok(()) => Some(crate::lockfile::LockFile::held(f)),
            // held: a controller has the run
            Err(_) => return None,
        },
        Err(_) => None,
    };
    let young = now_ms.saturating_sub(created_ms) < 3_600_000;
    match &rec {
        // a run being made has no record yet: not before an hour
        None if young => return None,
        None => {}
        Some(r) if r.state.is_live() => {
            // a live state without its controller: live while a process is left in its
            // group (the leader may have exited before its children) or its leader is there;
            // without a group recorded (spawn under way, an older record), by age alone
            let live = match (r.pgid, r.leader_start) {
                (Some(pgid), start) => {
                    group_alive(pgid)
                        || start.is_some_and(|s| process_start(pgid) == Some(s))
                        || (start.is_none() && young)
                }
                (None, _) => young,
            };
            if live {
                return None;
            }
        }
        Some(_) => {}
    }
    Some(lock)
}

/// Is any process left in process group `pgid` (ours or not: `killpg(pgid, 0)` succeeds or
/// is refused for permission)?
fn group_alive(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only checks; no signal is sent.
    let r = unsafe { libc::killpg(pgid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// [`prune_runs`] at most once every `every_ms` and never by two processes at once: None when
/// skipped (another pass under way, or the last complete one less than `every_ms` ago). The
/// stamp is written (atomically: a temporary renamed over it) only after a pass that looked at
/// every run, so a pass cut short (its bound, a process exit) is continued by the next start.
pub fn prune_runs_throttled(
    runs_root: &Path,
    now_ms: u64,
    r: Retention,
    every_ms: u64,
) -> Option<Pruned> {
    let started = std::time::Instant::now();
    prune_runs_throttled_clocked(runs_root, now_ms, r, every_ms, &mut || {
        started.elapsed().as_millis() as u64
    })
}

/// [`prune_runs_throttled`] with the pass's clock injected: `elapsed_ms` says how long the
/// pass has run (tests drive it, so the budget never depends on the host's load).
fn prune_runs_throttled_clocked(
    runs_root: &Path,
    now_ms: u64,
    r: Retention,
    every_ms: u64,
    elapsed_ms: &mut dyn FnMut() -> u64,
) -> Option<Pruned> {
    if r.keep_ms == 0 && r.cap_bytes == 0 {
        return None;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(runs_root.join(PRUNE_LOCK))
        .ok()?;
    // held: another controller's pass
    lock.try_lock().ok()?;
    let lock = crate::lockfile::LockFile::held(lock);
    let stamp = runs_root.join(PRUNE_STAMP);
    let last = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    // (a stamp in the future, a clock set back: prune now)
    if let Some(last) = last
        && last <= now_ms
        && now_ms - last < every_ms
    {
        return None;
    }
    let p = prune_runs_clocked(runs_root, now_ms, r, elapsed_ms);
    if !p.more {
        let tmp = runs_root.join(format!("{PRUNE_STAMP}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, now_ms.to_string()).is_err()
            || std::fs::rename(&tmp, &stamp).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    drop(lock);
    Some(p)
}

/// Remove old runs under `runs_root` as `r` says (see above). Returns what went.
pub fn prune_runs(runs_root: &Path, now_ms: u64, r: Retention) -> Pruned {
    let started = std::time::Instant::now();
    prune_runs_clocked(runs_root, now_ms, r, &mut || {
        started.elapsed().as_millis() as u64
    })
}

/// [`prune_runs`] with the pass's clock injected (`elapsed_ms`: milliseconds since the pass
/// started), read only when [`Retention::budget_ms`] bounds the pass.
fn prune_runs_clocked(
    runs_root: &Path,
    now_ms: u64,
    r: Retention,
    elapsed_ms: &mut dyn FnMut() -> u64,
) -> Pruned {
    let mut out = Pruned::default();
    if r.keep_ms == 0 && r.cap_bytes == 0 {
        return out;
    }
    let Ok(rd) = std::fs::read_dir(runs_root) else {
        return out;
    };
    let mut runs: Vec<(u64, String)> = rd
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            Some((run_dir_ms(&n)?, n))
        })
        .collect();
    // newest first
    runs.sort_by(|a, b| b.cmp(a));
    let mut kept_bytes = 0u64;
    // the cap met: every older run is over it, no more sizes are walked
    let mut full = false;
    for (k, (ms, name)) in runs.iter().enumerate() {
        let dirs = RunDirs::new(runs_root, name);
        let old = r.keep_ms > 0 && now_ms.saturating_sub(*ms) > r.keep_ms;
        let size = if old || r.cap_bytes == 0 || (full && k >= r.keep_min) {
            0
        } else {
            // (a run kept by keep_min counts whole; another only up to what would fit)
            let room = if k < r.keep_min {
                u64::MAX
            } else {
                r.cap_bytes.saturating_sub(kept_bytes)
            };
            dir_bytes_upto(&dirs.root, room)
        };
        let over = r.cap_bytes > 0 && (full || kept_bytes.saturating_add(size) > r.cap_bytes);
        if k < r.keep_min || !(old || over) {
            kept_bytes = kept_bytes.saturating_add(size);
            continue;
        }
        if over {
            full = true;
        }
        if out.runs >= r.max_runs || (r.budget_ms > 0 && elapsed_ms() >= r.budget_ms) {
            out.more = true;
            break;
        }
        let Some(_lock) = lock_if_dead(&dirs, *ms, now_ms) else {
            out.live += 1;
            continue;
        };
        let size = dir_bytes(&dirs.root);
        if std::fs::remove_dir_all(&dirs.root).is_ok() {
            out.runs += 1;
            out.bytes += size;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the `#[ignore]`d test `child` (this module's) alone in a fresh process of this test
    /// binary and require it to pass. For tests that drop a flock and expect it free at once:
    /// flock locks belong to the open file, which every fork shares, so a child another test
    /// forks while our descriptor is open keeps the lock held until it execs or exits, and
    /// under load that window is long enough to fail the test. The child process runs only
    /// this one test, so nothing forks there.
    #[allow(
        clippy::disallowed_methods,
        reason = "test-only child: this test binary, not an engine process"
    )]
    fn in_own_process(child: &str) {
        let name = format!("run::tests::{child}");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", &name, "--test-threads=1"])
            .env(OWN_PROCESS, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && text.contains("test result: ok. 1 passed"),
            "{name} in its own process:\n{text}"
        );
    }

    /// Set in the process [`in_own_process`] starts; the child tests do nothing without it.
    const OWN_PROCESS: &str = "VMM_RUN_TEST_OWN_PROCESS";

    /// A run directory as `Run::create` leaves it, `bytes` of engine log, created `ms`.
    fn fake_run(root: &Path, ms: u64, state: RunState, bytes: usize) -> RunDirs {
        let dirs = RunDirs::new(root, &format!("{ms}-{:016x}", ms ^ 0xabcdef));
        std::fs::create_dir_all(&dirs.record).unwrap();
        std::fs::create_dir_all(dirs.guest.join("sub")).unwrap();
        std::fs::write(dirs.lock_file(), b"1").unwrap();
        std::fs::write(dirs.engine_log(), vec![b'x'; bytes]).unwrap();
        let rec = RunRecord {
            id: dirs.root.file_name().unwrap().to_string_lossy().into(),
            env_id: "e".into(),
            engine: "none".into(),
            exe: "C:\\a.exe".into(),
            args: vec![],
            state,
            pgid: None,
            leader_start: None,
            created_ms: ms,
            ended_ms: None,
            exit_code: None,
            events: vec![],
        };
        std::fs::write(dirs.record_file(), serde_json::to_vec(&rec).unwrap()).unwrap();
        dirs
    }

    #[test]
    fn old_runs_go_by_age_and_size_live_ones_and_recipes_stay() {
        in_own_process("old_runs_go_by_age_child");
    }

    #[test]
    #[ignore = "run by old_runs_go_by_age_and_size_live_ones_and_recipes_stay in its own process"]
    fn old_runs_go_by_age_child() {
        if std::env::var_os(OWN_PROCESS).is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("vmm-retain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let day = 86_400_000u64;
        let now = 100 * day;
        // 10 runs a day apart, 64 KiB each; the oldest is live (its lock held)
        let runs: Vec<RunDirs> = (0..10)
            .map(|k| fake_run(&root, now - (10 - k) * day, RunState::Exited, 64 << 10))
            .collect();
        let held = File::open(runs[0].lock_file()).unwrap();
        held.try_lock().unwrap();
        // a recipe record and a stray file are not runs
        std::fs::create_dir_all(root.join("recipe-20261015-111139-f5b2591d")).unwrap();
        std::fs::write(root.join("session-x.log"), b"s").unwrap();
        let r = Retention {
            keep_ms: 5 * day,
            cap_bytes: 0,
            keep_min: 2,
            max_runs: usize::MAX,
            budget_ms: 0,
        };
        let p = prune_runs(&root, now, r);
        // older than 5 days: runs 0..5 (0 live, kept)
        assert_eq!((p.runs, p.live), (4, 1), "{p:?}");
        assert!(p.bytes >= 4 * (64 << 10));
        assert!(runs[0].root.exists());
        for d in &runs[1..5] {
            assert!(!d.root.exists());
        }
        for d in &runs[5..] {
            assert!(d.root.exists());
        }
        assert!(root.join("recipe-20261015-111139-f5b2591d").exists());
        assert!(root.join("session-x.log").exists());
        // the cap: the newest runs that fit stay, at least keep_min
        let one = dir_bytes(&runs[9].root);
        let r = Retention {
            keep_ms: 0,
            cap_bytes: 3 * one,
            keep_min: 2,
            max_runs: usize::MAX,
            budget_ms: 0,
        };
        let p = prune_runs(&root, now, r);
        assert_eq!((p.runs, p.live), (2, 1), "{p:?}");
        for d in &runs[7..] {
            assert!(d.root.exists());
        }
        assert!(!runs[5].root.exists() && !runs[6].root.exists());
        // keep_min wins over the cap
        let r = Retention {
            keep_ms: 0,
            cap_bytes: 1,
            keep_min: 3,
            max_runs: usize::MAX,
            budget_ms: 0,
        };
        assert_eq!(prune_runs(&root, now, r).runs, 0);
        // a live state whose leader is still there stays; a record-less run under an hour too
        crate::lockfile::release(held);
        let me = std::process::id() as i32;
        let live = fake_run(&root, now - 50 * day, RunState::Running, 10);
        let mut rec: RunRecord =
            serde_json::from_slice(&std::fs::read(live.record_file()).unwrap()).unwrap();
        rec.pgid = Some(me);
        rec.leader_start = process_start(me);
        std::fs::write(live.record_file(), serde_json::to_vec(&rec).unwrap()).unwrap();
        let young = RunDirs::new(&root, &format!("{}-{:016x}", now - 1000, 7));
        std::fs::create_dir_all(&young.record).unwrap();
        let r = Retention {
            keep_ms: 1,
            cap_bytes: 0,
            keep_min: 0,
            max_runs: usize::MAX,
            budget_ms: 0,
        };
        let p = prune_runs(&root, now, r);
        assert!(live.root.exists() && young.root.exists());
        assert_eq!(p.live, 2, "{p:?}");
        assert!(!runs[0].root.exists(), "its lock is free now");
        assert_eq!(
            run_dir_ms("1792055485835-1652e9de698d514b"),
            Some(1792055485835)
        );
        assert_eq!(run_dir_ms("recipe-20261015-111139-f5b2591d"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pruning_is_throttled_bounded_and_continued() {
        in_own_process("pruning_is_throttled_child");
    }

    #[test]
    #[ignore = "run by pruning_is_throttled_bounded_and_continued in its own process"]
    fn pruning_is_throttled_child() {
        if std::env::var_os(OWN_PROCESS).is_none() {
            return;
        }
        let root = std::env::temp_dir().join(format!("vmm-retain-thr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let day = 86_400_000u64;
        let now = 100 * day;
        let runs: Vec<RunDirs> = (0..10)
            .map(|k| fake_run(&root, now - (20 - k) * day, RunState::Exited, 10))
            .collect();
        let r = Retention {
            keep_ms: 5 * day,
            cap_bytes: 0,
            keep_min: 0,
            max_runs: 4,
            budget_ms: 0,
        };
        let every = PRUNE_EVERY_MS;
        // the pass clock stands still: only max_runs bounds these passes, whatever the load
        let thr = |root: &Path, now: u64, r: Retention, every: u64| {
            prune_runs_throttled_clocked(root, now, r, every, &mut || 0)
        };
        // a pass held by another controller: skipped
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(PRUNE_LOCK))
            .unwrap();
        held.try_lock().unwrap();
        assert_eq!(thr(&root, now, r, every), None);
        crate::lockfile::release(held);
        // bounded: 4 a pass, the stamp left alone so the next start continues
        let p = thr(&root, now, r, every).unwrap();
        assert_eq!((p.runs, p.more), (4, true));
        assert!(!root.join(PRUNE_STAMP).exists());
        let p = thr(&root, now + 1, r, every).unwrap();
        assert_eq!((p.runs, p.more), (4, true));
        let p = thr(&root, now + 2, r, every).unwrap();
        assert_eq!((p.runs, p.more), (2, false));
        assert!(runs.iter().all(|d| !d.root.exists()));
        // complete: stamped, and nothing again for 6 h
        assert_eq!(
            std::fs::read_to_string(root.join(PRUNE_STAMP)).unwrap(),
            (now + 2).to_string()
        );
        let more = fake_run(&root, now - 30 * day, RunState::Exited, 10);
        assert_eq!(thr(&root, now + 3, r, every), None);
        assert_eq!(thr(&root, now + 2 + every - 1, r, every), None);
        assert!(more.root.exists());
        let p = thr(&root, now + 2 + every, r, every).unwrap();
        assert_eq!((p.runs, p.more), (1, false));
        // a stamp from the future (a clock set back) does not stop pruning
        let more = fake_run(&root, now - 30 * day, RunState::Exited, 10);
        assert!(thr(&root, now, r, every).is_some());
        assert!(!more.root.exists());
        // nothing to do without a limit, and no stamp temporaries left
        let none = Retention {
            keep_ms: 0,
            cap_bytes: 0,
            ..r
        };
        assert_eq!(thr(&root, now + 10 * every, none, every), None);
        let left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty());
        // the budget, on an injected clock 400 ms a removal: 3 go in a 1 s budget, then the rest
        let runs: Vec<RunDirs> = (0..5)
            .map(|k| fake_run(&root, now - (40 - k) * day, RunState::Exited, 10))
            .collect();
        let timed = Retention {
            budget_ms: 1000,
            max_runs: usize::MAX,
            ..r
        };
        let mut t = 0u64;
        let mut tick = || {
            let at = t;
            t += 400;
            at
        };
        let p = prune_runs_clocked(&root, now, timed, &mut tick);
        assert_eq!((p.runs, p.more), (3, true), "{p:?}");
        // newest first: runs 4, 3, 2 went
        assert!(runs[..2].iter().all(|d| d.root.exists()));
        assert!(runs[2..].iter().all(|d| !d.root.exists()));
        let p = prune_runs_clocked(&root, now, timed, &mut || 0);
        assert_eq!((p.runs, p.more), (2, false), "{p:?}");
        // no budget: the clock is never read
        let p = prune_runs_clocked(&root, now, r, &mut || unreachable!("budget_ms 0"));
        assert_eq!(p.runs, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_size_walk_stops_once_the_cap_is_met() {
        let root = std::env::temp_dir().join(format!("vmm-retain-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let d = fake_run(&root, 1000, RunState::Exited, 64 << 10);
        for k in 0..20 {
            std::fs::write(d.guest.join(format!("f{k}")), vec![1u8; 16 << 10]).unwrap();
        }
        let all = dir_bytes(&d.root);
        assert!(all >= (64 << 10) + 20 * (16 << 10));
        let part = dir_bytes_upto(&d.root, 1);
        assert!(part > 1 && part < all, "{part} {all}");
        assert_eq!(dir_bytes_upto(&d.root, u64::MAX), all);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test-only child, not an engine process"
    )]
    fn a_run_is_live_while_its_group_has_a_process_and_without_a_group_by_age() {
        use std::os::unix::process::CommandExt;
        let root = std::env::temp_dir().join(format!("vmm-retain-pg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let day = 86_400_000u64;
        let now = 100 * day;
        let with = |dirs: &RunDirs, f: &dyn Fn(&mut RunRecord)| {
            let mut rec: RunRecord =
                serde_json::from_slice(&std::fs::read(dirs.record_file()).unwrap()).unwrap();
            f(&mut rec);
            std::fs::write(dirs.record_file(), serde_json::to_vec(&rec).unwrap()).unwrap();
        };
        // a group whose leader start does not match (the leader gone, a child left): live
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pg = child.id() as i32;
        let grp = fake_run(&root, now - 50 * day, RunState::Running, 10);
        with(&grp, &|r| {
            r.pgid = Some(pg);
            r.leader_start = Some((1, 1));
        });
        // a live state without a group: by age (a young one stays, an old one goes)
        let young = fake_run(&root, now - 1000, RunState::Running, 10);
        let old = fake_run(&root, now - 2 * 3_600_000, RunState::Spawning, 10);
        let r = Retention {
            keep_ms: 1,
            cap_bytes: 0,
            keep_min: 0,
            max_runs: usize::MAX,
            budget_ms: 0,
        };
        let p = prune_runs(&root, now, r);
        assert_eq!((p.runs, p.live), (1, 2), "{p:?}");
        assert!(grp.root.exists() && young.root.exists() && !old.root.exists());
        // the group empty: dead
        let _ = child.kill();
        let _ = child.wait();
        assert!(!group_alive(pg));
        let p = prune_runs(&root, now, r);
        assert_eq!((p.runs, p.live), (1, 1), "{p:?}");
        assert!(!grp.root.exists() && young.root.exists());
        assert!(!group_alive(0) && !group_alive(1));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test-only child, not an engine process"
    )]
    fn argv0_of_a_live_process() {
        use std::os::unix::process::CommandExt;

        let mut child = std::process::Command::new("/bin/sleep")
            .arg0("C:\\Program Files\\App\\app.exe")
            .arg("5")
            .spawn()
            .unwrap();
        let got = process_argv0(child.id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(got.as_deref(), Some("C:\\Program Files\\App\\app.exe"));
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a test-only child, not an engine process"
    )]
    fn wait_pid_exit_is_woken_by_the_exit() {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let t = std::time::Instant::now();
        assert!(!wait_pid_exit(pid, std::time::Duration::from_millis(50)));
        assert!(t.elapsed() >= std::time::Duration::from_millis(50));
        let killer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            // SAFETY: our own test child.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        });
        assert!(wait_pid_exit(pid, std::time::Duration::from_secs(5)));
        killer.join().unwrap();
        let _ = child.wait();
        // Gone already: true at once.
        assert!(wait_pid_exit(pid, std::time::Duration::from_secs(5)));
    }

    #[test]
    fn server_lock_owner_is_the_process_holding_the_lock() {
        let d = root();
        assert_eq!(server_lock_owner(&d), None, "no lock file");
        let lock = d.join("lock");
        std::fs::write(&lock, b"").unwrap();
        assert_eq!(server_lock_owner(&d), None, "nobody holds it");
        let path = std::ffi::CString::new(lock.as_os_str().as_bytes()).unwrap();
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid 2-int array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: getdtablesize has no preconditions.
        let max = unsafe { libc::getdtablesize() };
        // SAFETY: the child only calls async-signal-safe functions (close, open, fcntl, write,
        // pause, _exit) before it is killed.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: in the forked child: only async-signal-safe calls (close, open, fcntl, write, pause,
            // _exit) on the NUL-terminated `path` and the pipe from before the fork
            unsafe {
                // drop the other tests' descriptors the fork copied (srvdir.rs `hold_lock`)
                for fd in 3..max {
                    if fd != fds[1] {
                        libc::close(fd);
                    }
                }
                let fd = libc::open(path.as_ptr(), libc::O_RDWR);
                let mut fl: libc::flock = std::mem::zeroed();
                fl.l_type = libc::F_WRLCK as libc::c_short;
                fl.l_whence = libc::SEEK_SET as libc::c_short;
                fl.l_len = 1;
                let ok = fd >= 0 && libc::fcntl(fd, libc::F_SETLK, &fl) == 0;
                libc::write(fds[1], [ok as u8].as_ptr().cast(), 1);
                loop {
                    libc::pause();
                }
            }
        }
        let mut b = [0u8; 1];
        // SAFETY: reading one byte into b from our pipe.
        assert_eq!(unsafe { libc::read(fds[0], b.as_mut_ptr().cast(), 1) }, 1);
        assert_eq!(b[0], 1, "child took the lock");
        assert_eq!(server_lock_owner(&d), Some(pid));
        // Not a wineserver of this engine: never signalled.
        assert_eq!(signal_server(&d, Path::new("/nonexistent-engine")), None);
        // SAFETY: our own forked child; reap it.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        assert_eq!(server_lock_owner(&d), None, "released on exit");
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn root() -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-runs-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn create_writes_record_and_separate_guest_dir() {
        let r = root();
        let run = Run::create(&r, "env1", "crossover", "C:\\app.exe", &["-x".into()]).unwrap();
        let loaded: RunRecord =
            serde_json::from_slice(&std::fs::read(run.dirs.record_file()).unwrap()).unwrap();
        assert_eq!(loaded.state, RunState::Created);
        assert!(run.dirs.guest.is_dir());
        assert!(!run.dirs.guest.starts_with(&run.dirs.record));
        assert!(!run.dirs.record.starts_with(&run.dirs.guest));
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn transitions_are_on_disk_before_returning() {
        let r = root();
        let mut run = Run::create(&r, "env1", "crossover", "C:\\app.exe", &[]).unwrap();
        run.transition(RunState::Spawning, serde_json::json!({}))
            .unwrap();
        let on_disk: RunRecord =
            serde_json::from_slice(&std::fs::read(run.dirs.record_file()).unwrap()).unwrap();
        assert_eq!(on_disk.state, RunState::Spawning);
        run.transition(RunState::Exited, serde_json::json!({"code": 0}))
            .unwrap();
        let on_disk: RunRecord =
            serde_json::from_slice(&std::fs::read(run.dirs.record_file()).unwrap()).unwrap();
        assert_eq!(on_disk.state, RunState::Exited);
        assert!(on_disk.ended_ms.is_some());
        assert_eq!(on_disk.events.len(), 2);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn second_lock_holder_gets_busy_and_lock_frees_on_drop() {
        let r = root();
        let p = r.join("lock");
        let held = acquire_lock(&p).unwrap();
        match acquire_lock(&p) {
            Err(Error::Busy(m)) => assert!(
                m.contains(&format!("pid {}", std::process::id())),
                "busy message names the holder: {m}"
            ),
            other => panic!("expected Busy, got {other:?}"),
        }
        // the drop unlocks, so a child forked meanwhile (other tests spawn) does not keep it
        drop(held);
        let again = acquire_lock(&p);
        assert!(again.is_ok(), "lock not released after drop: {again:?}");
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn a_reader_holder_is_marked_and_a_writer_is_not() {
        let r = root();
        let p = r.join("lock");
        let f = acquire_lock_as(&p, true).unwrap();
        assert_eq!(lock_holder(&p), Some((std::process::id(), true)));
        mark_lock(&f, false).unwrap();
        assert_eq!(lock_holder(&p), Some((std::process::id(), false)));
        std::fs::write(&p, "42").unwrap();
        assert_eq!(
            lock_holder(&p),
            Some((42, false)),
            "an older controller's plain pid"
        );
        std::fs::write(&p, "").unwrap();
        assert_eq!(lock_holder(&p), None);
        drop(f);
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn env_lock_busy_message_says_what_to_do() {
        let m = lock_busy_message(Path::new("/h/.vmmate/envs/0123456789abcdef.lock"), Some(42));
        assert!(
            m.starts_with("environment 0123456789abcdef is in use by"),
            "{m}"
        );
        assert!(m.contains("pid 42") && m.contains("env_create"), "{m}");
        let m = lock_busy_message(Path::new("/h/runs/r1/record/lock"), None);
        assert!(
            m.starts_with("/h/runs/r1/record/lock is held by another VMMate controller"),
            "{m}"
        );
    }

    #[test]
    fn parent_and_existence_of_processes() {
        let me = std::process::id() as i32;
        // SAFETY: getppid has no preconditions.
        assert_eq!(parent_pid(me), Some(unsafe { libc::getppid() }));
        assert!(pid_exists(me));
        assert!(pid_exists(1), "launchd exists (EPERM counts)");
        assert!(!pid_exists(i32::MAX - 7));
        assert_eq!(parent_pid(i32::MAX - 7), None);
    }

    #[test]
    fn process_start_identifies_this_process_and_not_a_dead_pid() {
        let me = std::process::id() as i32;
        assert!(process_start(me).is_some());
        assert!(process_rss(me).unwrap() > 0);
        assert!(process_start(i32::MAX - 7).is_none());
    }

    /// A fake kernel for the stop sweeps: start times that change when the pid "changes hands"
    /// after a given number of reads, and a log of the signals sent.
    struct FakeProcs {
        /// pid -> start times returned by successive reads (the last one repeats)
        starts: std::cell::RefCell<std::collections::HashMap<i32, Vec<(u64, u64)>>>,
        signals: std::cell::RefCell<Vec<(i32, i32)>>,
        /// the processes held stopped (`track`)
        held: std::cell::RefCell<std::collections::HashSet<i32>>,
        /// how many signals had been sent at each listing
        lists: std::cell::RefCell<Vec<usize>>,
        /// SIGKILL fails (EPERM)
        kill_fails: bool,
        /// (pid, held, signals sent so far) per `track`
        track_log: std::cell::RefCell<Vec<(i32, bool, usize)>>,
    }

    impl FakeProcs {
        fn new(starts: &[(i32, &[(u64, u64)])]) -> Self {
            FakeProcs {
                starts: std::cell::RefCell::new(
                    starts.iter().map(|(p, s)| (*p, s.to_vec())).collect(),
                ),
                signals: std::cell::RefCell::new(vec![]),
                held: Default::default(),
                lists: Default::default(),
                kill_fails: false,
                track_log: Default::default(),
            }
        }
        /// The position of the first `sig` sent to `pid` in the signal log.
        fn at(&self, pid: i32, sig: i32) -> Option<usize> {
            self.signals.borrow().iter().position(|s| *s == (pid, sig))
        }
        fn count(&self, pid: i32, sig: i32) -> usize {
            self.signals
                .borrow()
                .iter()
                .filter(|s| **s == (pid, sig))
                .count()
        }
        fn sent(&self, pid: i32, sig: i32) -> bool {
            self.signals.borrow().contains(&(pid, sig))
        }
    }

    impl ProcOps for FakeProcs {
        fn start(&self, pid: i32) -> Option<(u64, u64)> {
            let mut m = self.starts.borrow_mut();
            let v = m.get_mut(&pid)?;
            let s = v[0];
            if v.len() > 1 {
                v.remove(0);
            }
            Some(s)
        }
        fn signal(&self, pid: i32, sig: i32) -> std::result::Result<(), i32> {
            self.signals.borrow_mut().push((pid, sig));
            if sig == libc::SIGKILL && self.kill_fails {
                return Err(libc::EPERM);
            }
            Ok(())
        }
        fn list(&self) -> Vec<i32> {
            self.lists.borrow_mut().push(self.signals.borrow().len());
            let mut v: Vec<i32> = self.starts.borrow().keys().copied().collect();
            v.sort_unstable();
            v
        }
        fn children(&self, _pid: i32) -> Vec<i32> {
            vec![]
        }
        fn frozen(&self, _pid: i32) -> bool {
            true
        }
        fn track(&self, pid: i32, held: Option<(u64, u64)>) {
            self.track_log
                .borrow_mut()
                .push((pid, held.is_some(), self.signals.borrow().len()));
            if held.is_some() {
                self.held.borrow_mut().insert(pid);
            } else {
                self.held.borrow_mut().remove(&pid);
            }
        }
    }

    /// sweep1: a process the sweep stops is killed before the next listing (held for one pass at
    /// most, never across the whole sweep), and nothing is left held when the sweep returns.
    #[test]
    fn a_sweep_kills_what_it_stopped_at_the_end_of_the_pass() {
        let ops = FakeProcs::new(&[(602, &[(4, 0)]), (650, &[(8, 0)])]);
        let n = kill_sandboxed_with(&ops, |p| Some(p == 602), |_| false);
        assert_eq!(n.killed, 1);
        let lists = ops.lists.borrow().clone();
        assert!(lists.len() >= 2, "{lists:?}");
        let killed_at = ops.at(602, libc::SIGKILL).unwrap();
        assert!(
            killed_at < lists[1],
            "killed before the second listing: {:?} {lists:?}",
            ops.signals.borrow()
        );
        assert_eq!(ops.count(602, libc::SIGKILL), 1, "killed once");
        assert!(ops.held.borrow().is_empty(), "nothing left held");
        assert!(!ops.signals.borrow().iter().any(|(p, _)| *p == 650));
    }

    /// sweep1: a controller that exits mid-sweep kills what its sweeps hold stopped (verified by
    /// start time: a pid that changed hands is left alone).
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test: plain children to stop and kill, not an app"
    )]
    fn release_held_stops_kills_held_processes_only_while_they_are_the_same() {
        use std::os::unix::process::ExitStatusExt;
        let mut a = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut b = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (pa, pb) = (a.id() as i32, b.id() as i32);
        // SAFETY: our own children.
        unsafe { libc::kill(pa, libc::SIGSTOP) };
        SysProcs.track(pa, process_start(pa));
        // b's entry names another start time: its pid "changed hands"
        SysProcs.track(pb, Some((1, 1)));
        assert_eq!(release_held(|p| p == pa || p == pb), 1);
        assert_eq!(a.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(b.try_wait().unwrap().is_none(), "b runs on");
        assert!(
            held_stops()
                .unwrap()
                .iter()
                .all(|(p, _)| *p != pa && *p != pb)
        );
        let _ = b.kill();
        let _ = b.wait();
    }

    /// Once the controller is exiting (its held stops released), a sweep still
    /// running elsewhere does not hold what it is about to stop: tracking it kills it at once.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "test: a plain child to kill, not an app"
    )]
    fn tracking_while_exiting_kills_instead_of_holding() {
        use std::os::unix::process::ExitStatusExt;
        let mut a = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pa = a.id() as i32;
        let exiting = std::sync::atomic::AtomicBool::new(true);
        track_with(pa, process_start(pa), &exiting);
        assert_eq!(a.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(held_stops().unwrap().iter().all(|(p, _)| *p != pa));
    }

    /// A pid is tracked before its SIGSTOP (an exit in between finds it), and a
    /// stop that fails untracks it.
    #[test]
    fn a_pid_is_tracked_before_its_stop() {
        let ops = FakeProcs::new(&[(801, &[(2, 0)])]);
        let _ = stop_if_ours(&ops, 801, |_| Some(true));
        assert_eq!(
            ops.track_log.borrow().first(),
            Some(&(801, true, 0)),
            "tracked with no signal sent yet"
        );
        let _ = kill_verified(&ops, vec![801], |_, _| true);
        assert!(ops.held.borrow().is_empty());
    }

    /// sweep1: a SIGKILL that fails never leaves the process stopped: it gets SIGCONT (both
    /// sweeps).
    #[test]
    fn a_failed_kill_resumes_the_stopped_process() {
        let mut ops = FakeProcs::new(&[(602, &[(4, 0)])]);
        ops.kill_fails = true;
        let n = kill_sandboxed_with(&ops, |_| Some(true), |_| false);
        assert_eq!(n.killed, 0);
        assert!(ops.sent(602, libc::SIGSTOP) && ops.sent(602, libc::SIGCONT));
        assert!(ops.at(602, libc::SIGCONT) > ops.at(602, libc::SIGKILL));
        assert!(ops.held.borrow().is_empty());
        let mut ops = FakeProcs::new(&[(702, &[(3, 0)])]);
        ops.kill_fails = true;
        assert_eq!(kill_verified(&ops, vec![702], |_, _| true), 0);
        assert!(ops.sent(702, libc::SIGCONT) && ops.held.borrow().is_empty());
    }

    /// sweep1: a pid this sweep killed that a new process of the environment takes (a fork chain's
    /// member, within the sweep) is stopped and killed again, not skipped as handled.
    #[test]
    fn a_killed_pid_taken_by_a_new_process_is_swept_again() {
        // 603's reads: before its check, after its stop, before its kill (start 1); from then
        // on the new process (start 9)
        let ops = FakeProcs::new(&[(603, &[(1, 0), (1, 0), (1, 0), (9, 0)])]);
        let n = kill_sandboxed_with(&ops, |_| Some(true), |_| false);
        assert_eq!(n.killed, 2, "{:?}", ops.signals.borrow());
        assert_eq!(ops.count(603, libc::SIGKILL), 2);
        assert!(ops.held.borrow().is_empty());
    }

    /// fix-ctl (review S1): the guest's process exits after its sandbox check and another
    /// process of this user gets the pid before the SIGSTOP: the reused pid is resumed, never
    /// recorded, never killed.
    #[test]
    fn a_pid_reused_between_check_and_stop_is_resumed_not_killed() {
        // pid 501: the environment's process (start 1) until the check, then someone else's
        // (start 2)
        let ops = FakeProcs::new(&[(501, &[(1, 0), (2, 0)])]);
        assert_eq!(stop_if_ours(&ops, 501, |_| Some(true)), StopOutcome::Gone);
        assert!(ops.sent(501, libc::SIGSTOP) && ops.sent(501, libc::SIGCONT));
        // the check on the stopped process no longer matches (the pid was reused by an
        // unconfined process with, by chance, an equal start time): resumed too
        let ops = FakeProcs::new(&[(502, &[(5, 0)])]);
        let calls = std::cell::Cell::new(0);
        let ours = |_| {
            calls.set(calls.get() + 1);
            Some(calls.get() == 1)
        };
        assert_eq!(stop_if_ours(&ops, 502, ours), StopOutcome::Gone);
        assert!(ops.sent(502, libc::SIGCONT));
        // the same process throughout: stopped with the start time read before the check
        let ops = FakeProcs::new(&[(503, &[(7, 0)])]);
        assert_eq!(
            stop_if_ours(&ops, 503, |_| Some(true)),
            StopOutcome::Stopped((7, 0))
        );
        assert!(!ops.sent(503, libc::SIGCONT));
        // a pid no process has: nothing is signalled
        let ops = FakeProcs::new(&[]);
        assert_eq!(
            stop_if_ours(&ops, 504, |_| Some(true)),
            StopOutcome::Vanished
        );
        assert!(ops.signals.borrow().is_empty());
        // the whole sweep: pid 601 is the environment's (start 1) until its check, then an
        // unconfined process's (start 2); 602 stays the environment's
        let ops = FakeProcs::new(&[(601, &[(1, 0), (2, 0)]), (602, &[(4, 0)])]);
        // (601's sandbox check passes once: the first check, before the pid changed hands)
        let checks = std::cell::Cell::new(0);
        let ours = |p: i32| {
            if p == 601 {
                checks.set(checks.get() + 1);
            }
            Some(p == 602 || checks.get() == 1)
        };
        let n = kill_sandboxed_with(&ops, ours, |_| false).killed;
        assert_eq!(n, 1);
        assert!(!ops.sent(601, libc::SIGKILL) && ops.sent(601, libc::SIGCONT));
        assert!(ops.sent(602, libc::SIGKILL));
    }

    /// The same for the engine-process sweep (cwd and image checks, then SIGKILL).
    #[test]
    fn kill_verified_skips_a_pid_that_changed_hands() {
        let ops = FakeProcs::new(&[(701, &[(1, 0), (9, 0)]), (702, &[(3, 0)])]);
        let n = kill_verified(&ops, vec![701, 702, 703], |_, p| p != 703);
        assert_eq!(n, 1, "only the unchanged process");
        assert!(ops.sent(701, libc::SIGCONT) && !ops.sent(701, libc::SIGKILL));
        assert!(ops.sent(702, libc::SIGKILL));
        assert!(!ops.signals.borrow().iter().any(|(p, _)| *p == 703));
    }

    #[test]
    fn kill_group_refuses_mismatched_start_time() {
        let me = std::process::id() as i32;
        // Our own pid with a wrong start time must never be signalled.
        assert!(!kill_group_if_ours(me, Some((1, 1))));
        assert!(!kill_group_if_ours(me, None));
    }

    #[test]
    fn load_all_finds_records_sorted() {
        let r = root();
        let a = Run::create(&r, "e", "x", "a", &[]).unwrap();
        let b = Run::create(&r, "e", "x", "b", &[]).unwrap();
        let all = load_all(&r);
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|(_, rec)| rec.id == a.rec.id));
        assert!(all.iter().any(|(_, rec)| rec.id == b.rec.id));
        std::fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn process_cwd_and_exe_of_self() {
        let me = std::process::id() as i32;
        assert_eq!(
            process_cwd(me).unwrap(),
            crate::policy::real_path(&std::env::current_dir().unwrap())
        );
        assert_eq!(
            process_exe(me).unwrap(),
            std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap()
        );
        assert!(process_cwd(i32::MAX - 7).is_none());
    }

    #[test]
    fn kill_servers_in_never_matches_unrelated_dirs() {
        assert_eq!(
            kill_servers_in(
                Path::new("/nonexistent/server-0-0"),
                Path::new("/nonexistent")
            ),
            0
        );
    }

    #[test]
    fn free_bytes_reports_something() {
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
    }
}

#[cfg(test)]
mod sandbox_tests {
    use super::*;

    /// Audit 2026-10-18 H1, live: a confined process that leaves the environment's directory and
    /// runs a non-engine binary (a guest can: the profile allows process-exec* and /bin) is
    /// invisible to the directory-and-image search, and found and killed by its sandbox.
    #[test]
    fn a_process_that_left_the_environment_is_found_by_its_sandbox() {
        let root = std::env::temp_dir().join(format!("vmm-h1-{}", crate::env::new_id()));
        for d in ["env/drive_c", "engine", "server", "locks", "other"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = crate::policy::real_path(&root);
        let env = root.join("env");
        let spawner = crate::policy::ConfinedSpawner::new(&crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: env.clone(),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        })
        .unwrap();
        let mut child = spawner
            .command(
                Path::new("/bin/sh"),
                ["-c", "cd /; exec /bin/sleep 30"],
                &[],
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let t = std::time::Instant::now();
        while process_cwd(pid).as_deref() != Some(Path::new("/"))
            && t.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            process_cwd(pid).as_deref(),
            Some(Path::new("/")),
            "left the environment"
        );
        // the old search misses it: not in the environment's directory, not an engine image
        assert!(!engine_pids_in(&env, |_| true).contains(&pid));
        let eng = root.join("engine");
        // its sandbox gives it away; another directory's sandbox does not claim it
        assert!(sandboxed_pids_in(&env, &eng, Some(&root.join("server"))).contains(&pid));
        assert!(
            !sandboxed_pids_in(&root.join("other"), &eng, Some(&root.join("server")))
                .contains(&pid)
        );
        assert!(
            !sandboxed_pids_in(&root, &eng, Some(&root.join("server"))).contains(&pid),
            "the parent is denied to it"
        );
        assert_eq!(
            sandboxed_pids_in(&env, &eng, Some(&root.join("server"))),
            vec![pid],
            "only it"
        );
        assert_eq!(
            kill_sandboxed_in(&env, &eng, Some(&root.join("server")), |p| p == pid),
            0,
            "kept"
        );
        assert_eq!(
            kill_sandboxed_in(&env, &eng, Some(&root.join("server")), |_| false),
            1
        );
        let _ = child.wait();
        assert!(!pid_exists(pid));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn confined(tag: &str) -> (PathBuf, PathBuf, PathBuf, crate::policy::ConfinedSpawner) {
        let root = std::env::temp_dir().join(format!("vmm-{tag}-{}", crate::env::new_id()));
        for d in ["env/drive_c", "engine", "server", "locks"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = crate::policy::real_path(&root);
        let spawner = crate::policy::ConfinedSpawner::new(&crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: root.join("env"),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        })
        .unwrap();
        (root.clone(), root.join("env"), root.join("engine"), spawner)
    }

    /// Containment (docs/designs/containment.md), live and small: a host profile's freeze. One
    /// process of an instance stats the freeze trigger; from then on the kernel denies process
    /// creation to that instance, and the controller sees it from outside (`fork_frozen`), while
    /// another instance of the same profile is untouched. At most 2 processes are started (two
    /// `sandbox-exec`s) and one fork is attempted (denied); nothing loops.
    #[test]
    fn a_frozen_instance_cannot_fork_and_others_can() {
        use std::io::{BufRead, Write};
        let root = std::env::temp_dir().join(format!("vmm-freeze-{}", crate::env::new_id()));
        for d in ["env/drive_c", "engine", "server", "locks", "libexec"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = crate::policy::real_path(&root);
        let host = root.join("libexec").join("envhost-test");
        std::fs::write(&host, b"").unwrap();
        let trigger = crate::policy::ensure_freeze_trigger(&host).unwrap();
        let spec = crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: root.join("env"),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: Some(host.clone()),
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        };
        let spawner = crate::policy::ConfinedSpawner::new(&spec).unwrap();
        let script = format!(
            "read a; [ -e '{}' ]; echo \"stat $?\"; read b; /usr/bin/true; r=$?; echo \"fork $r\"; exit $r",
            trigger.display()
        );
        let spawn = |s: &str| {
            spawner
                .command(Path::new("/bin/sh"), ["-c", s], &[])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut frozen = spawn(&script);
        let mut other = spawn("read a; exit 0");
        let (fp, op) = (frozen.id() as i32, other.id() as i32);
        // sandbox-exec has applied the profile once the shell runs (its pid stays the same)
        let t = std::time::Instant::now();
        while (sandboxed(fp) != Some(true) || sandboxed(op) != Some(true))
            && t.elapsed() < std::time::Duration::from_secs(10)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!((sandboxed(fp), sandboxed(op)), (Some(true), Some(true)));
        assert_eq!(
            fork_frozen(fp),
            Some(false),
            "not frozen before the trigger"
        );
        let mut fin = frozen.take_stdin().unwrap();
        writeln!(fin).unwrap();
        let mut out = std::io::BufReader::new(frozen.take_stdout().unwrap());
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "stat 0", "the shell stat'ed the trigger");
        assert_eq!(fork_frozen(fp), Some(true), "frozen, seen from outside");
        assert_eq!(fork_frozen(op), Some(false), "another instance is not");
        writeln!(fin).unwrap();
        drop(fin);
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
        let mut err = String::new();
        std::io::Read::read_to_string(&mut frozen.take_stderr().unwrap(), &mut err).unwrap();
        let st = frozen.wait().unwrap();
        assert!(
            !rest.contains("fork 0") && !st.success(),
            // (bash exits on a failed fork; a shell that goes on exits with the fork's status)
            "the frozen shell could not fork: status {st:?}, out {rest:?}, err {err:?}"
        );
        drop(other.take_stdin());
        let st = other.wait().unwrap();
        assert!(st.success(), "the other instance ended normally: {st:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review of contain2: the sweep counts what it had to stop in an instance that was not
    /// frozen (a gone leader, no leader): one process in a frozen host instance and one in a
    /// plain instance of the same environment; killed 2, unfrozen 1. Two processes, no fork.
    #[test]
    fn the_sweep_counts_processes_of_instances_that_were_not_frozen() {
        use std::io::{BufRead, Write};
        let root = std::env::temp_dir().join(format!("vmm-unfrz-{}", crate::env::new_id()));
        for d in ["env/drive_c", "engine", "server", "locks", "libexec"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let root = crate::policy::real_path(&root);
        let host = root.join("libexec").join("envhost-test");
        std::fs::write(&host, b"").unwrap();
        let trigger = crate::policy::ensure_freeze_trigger(&host).unwrap();
        let spec = crate::policy::ProfileSpec {
            engine_root: root.join("engine"),
            env_root: root.join("env"),
            server_dir: root.join("server"),
            lock_dir: root.join("locks"),
            guest_dir: None,
            frames_dir: None,
            metal_cache: false,
            read_only: vec![],
            exit_log: None,
            host_exe: None,
            devices: vec![],
            capture: Default::default(),
            grants: Default::default(),
        };
        let plain = crate::policy::ConfinedSpawner::new(&spec).unwrap();
        let hosted = crate::policy::ConfinedSpawner::new(&crate::policy::ProfileSpec {
            host_exe: Some(host.clone()),
            ..spec
        })
        .unwrap();
        let mut a = hosted
            .command(
                Path::new("/bin/sh"),
                [
                    "-c",
                    &format!("[ -e '{}' ]; echo ok; read x", trigger.display()),
                ],
                &[],
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut b = plain
            .command(Path::new("/bin/sh"), ["-c", "echo ok; read x"], &[])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for c in [&mut a, &mut b] {
            let mut l = String::new();
            std::io::BufReader::new(c.take_stdout().unwrap())
                .read_line(&mut l)
                .unwrap();
            assert_eq!(l.trim(), "ok");
        }
        assert_eq!(fork_frozen(a.id() as i32), Some(true));
        assert_eq!(fork_frozen(b.id() as i32), Some(false));
        let n = kill_sandboxed_counting(
            &root.join("env"),
            &root.join("engine"),
            Some(&root.join("server")),
            |_| false,
        );
        for c in [&mut a, &mut b] {
            let _ = c.take_stdin().map(|mut s| writeln!(s));
            let _ = c.kill();
            let _ = c.wait();
        }
        assert_eq!(
            n,
            Sweep {
                killed: 2,
                unfrozen: 1
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review finding 1: a fork chain (each generation forks and exits) cannot outrun the
    /// sweep: everything found is stopped first, then killed.
    #[test]
    fn a_fork_chain_does_not_outrun_the_sweep() {
        let (root, env, eng, spawner) = confined("h1fork");
        let mut child = spawner
            .command(
                Path::new("/bin/sh"),
                [
                    "-c",
                    "cd /; x() { [ $1 -lt 20000 ] && x $(($1 + 1)) & exit 0; }; x 0",
                ],
                &[],
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Whatever way the test ends (a failed assertion included), nothing of the chain is
        // left running: an escaped 20,000-generation chain outlives the test process and loads
        // the host for minutes (2026-10-26).
        // the shell's group: the confined spawner's setsid made it the leader (the pid itself;
        // getpgid could already see a zombie first generation and fail)
        let pgid = child.id() as i32;
        let _cleanup = ChainCleanup {
            root: root.clone(),
            env: env.clone(),
            eng: eng.clone(),
            pgid,
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = child.wait(); // the first generation exits at once
        // a loaded host may not have the next generations running yet: retry for a bounded time
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut caught = 0;
        while caught == 0 && std::time::Instant::now() < deadline {
            caught = kill_sandboxed_in(&env, &eng, Some(&root.join("server")), |_| false);
            if caught == 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        assert!(caught >= 1, "the chain was caught");
        std::thread::sleep(std::time::Duration::from_millis(300));
        let left = sandboxed_pids_in(&env, &eng, Some(&root.join("server")));
        assert!(left.is_empty(), "nothing of the chain is left: {left:?}");
    }

    /// Stops what is left of the fork chain test's chain (and removes its directory) on every
    /// exit path: sweeps until 30 s have passed (one sweep may run 60 s, so about 90 s at
    /// worst), and the chain's own process group (the shell never leaves it; never ours, never
    /// 0 or 1) is stopped and killed as a backstop.
    struct ChainCleanup {
        root: PathBuf,
        env: PathBuf,
        eng: PathBuf,
        pgid: i32,
    }

    impl Drop for ChainCleanup {
        fn drop(&mut self) {
            let sd = self.root.join("server");
            let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !sandboxed_pids_in(&self.env, &self.eng, Some(&sd)).is_empty()
                && std::time::Instant::now() < until
            {
                kill_sandboxed_in(&self.env, &self.eng, Some(&sd), |_| false);
            }
            // SAFETY: getpgrp has no preconditions.
            let ours = unsafe { libc::getpgrp() };
            // only while a process of this group is still found in the sandbox: a group that is
            // gone may since be another process's
            let alive = sandboxed_pids_in(&self.env, &self.eng, Some(&sd))
                .into_iter()
                // SAFETY: getpgid has no memory preconditions.
                .any(|p| unsafe { libc::getpgid(p) } == self.pgid);
            if alive && self.pgid > 1 && self.pgid != ours {
                for _ in 0..5 {
                    // SAFETY: the chain's own process group (checked above: not ours, not
                    // 0 or 1); a group that is gone is ESRCH.
                    unsafe { libc::kill(-self.pgid, libc::SIGSTOP) };
                }
                // SAFETY: as above.
                unsafe { libc::kill(-self.pgid, libc::SIGKILL) };
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A guest holding the environment's server lock is not taken for its
    /// wineserver (it is not one), so a sweep that spares the verified server kills it.
    #[test]
    fn a_guest_holding_the_server_lock_is_not_the_server() {
        let (root, env, eng, spawner) = confined("h1lock");
        let sd = root.join("server");
        let script = "use Fcntl; open(F, '>', 'lock') or die; \
                      fcntl(F, F_SETLK, pack('qqlss', 0, 1, 0, F_WRLCK, SEEK_SET)) or die; \
                      sleep 30;";
        let mut child = spawner
            .command(
                Path::new("/bin/sh"),
                [
                    "-c",
                    &format!(
                        "cd '{}' && exec /usr/bin/perl -e \"{script}\"",
                        sd.display()
                    ),
                ],
                &[],
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let t = std::time::Instant::now();
        while server_lock_owner(&sd) != Some(pid) && t.elapsed() < std::time::Duration::from_secs(5)
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            server_lock_owner(&sd),
            Some(pid),
            "the guest holds the lock"
        );
        assert_eq!(verified_server(&sd, &eng), None, "but is no wineserver");
        let spared = verified_server(&sd, &eng);
        assert_eq!(
            kill_sandboxed_in(&env, &eng, Some(&root.join("server")), |p| Some(p)
                == spared),
            1
        );
        let _ = child.wait();
        assert!(!pid_exists(pid));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review finding 6: a confined process cannot shed the environment's sandbox by applying
    /// another one to itself (sandbox-exec inside the sandbox fails, or the child stays found).
    #[test]
    fn a_nested_sandbox_does_not_hide_a_process() {
        let (root, env, eng, spawner) = confined("h1nest");
        let mut child = spawner
            .command(
                Path::new("/usr/bin/sandbox-exec"),
                [
                    "-p",
                    "(version 1)(allow default)(deny file-write*)",
                    "/bin/sleep",
                    "30",
                ],
                &[],
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        // checked once sandbox-exec has applied its profile, i.e. exec'd /bin/sleep (or failed),
        // not after a fixed 300 ms: at load 27 that was too early (test-flakes2, 1 of 12 runs)
        let execd = || {
            let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: proc_pidpath writes at most `buf.len()` bytes into our buffer.
            let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
            n > 0 && buf[..n as usize] == *b"/bin/sleep"
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let exited = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break Some(st);
            }
            if execd() {
                break None;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "sandbox-exec neither ran sleep nor exited"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        match exited {
            Some(st) => assert!(!st.success(), "a nested sandbox_apply is refused"),
            None => {
                assert!(
                    sandboxed_pids_in(&env, &eng, Some(&root.join("server"))).contains(&pid),
                    "still found"
                );
                kill_sandboxed_in(&env, &eng, Some(&root.join("server")), |_| false);
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Review finding 4: a sandboxed process that may write the root and read the engine but
    /// not write the environment's server directory (a foreign app holding a folder extension
    /// for the root, the engine readable like anything in /Applications) is not the
    /// environment's.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a sandbox-exec of our own test profile, no guest input"
    )]
    fn a_foreign_sandbox_for_the_same_folder_is_not_matched() {
        let (root, env, eng, _spawner) = confined("h1foreign");
        let profile = format!(
            "(version 1)(deny default)(import \"system.sb\")(allow process-exec*)(allow file-read* (subpath \"/usr\") (subpath \"/bin\") (subpath \"/System\") (subpath \"{}\"))(allow file-write* (subpath \"{}\"))",
            eng.display(),
            env.display()
        );
        let mut child = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", &profile, "/bin/sleep", "30"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        // sandbox-exec applies the profile before its exec, whenever the host lets it run
        let t = std::time::Instant::now();
        while !sandboxed_pids_in(&env, &eng, None).contains(&pid)
            && t.elapsed() < std::time::Duration::from_secs(30)
        {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            sandboxed_pids_in(&env, &eng, None).contains(&pid),
            "root and engine alone would take it"
        );
        assert!(!sandboxed_pids_in(&env, &eng, Some(&root.join("server"))).contains(&pid));
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Third delta review: a guest that keeps deleting its server directory, or replaces it with
    /// a symlink to a directory it may not write, is still caught.
    #[test]
    fn swapping_the_server_directory_does_not_hide_a_process() {
        for swap in ["rm -rf \"$D\"", "rm -rf \"$D\"; ln -s /private/tmp \"$D\""] {
            let (root, env, eng, spawner) = confined("h1swap");
            let sd = root.join("server");
            let script = format!(
                "cd /; D='{}'; i=0; while [ $i -lt 200000 ]; do {swap}; i=$((i+1)); done",
                sd.display()
            );
            let mut child = spawner
                .command(Path::new("/bin/sh"), ["-c", script.as_str()], &[])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let pid = child.id() as i32;
            // the sweep runs once sandbox-exec has applied the profile, not after a fixed 300 ms
            // (too early at load: not yet sandboxed, so not caught), then the loop runs a while
            let t = std::time::Instant::now();
            while sandboxed(pid) != Some(true) && t.elapsed() < std::time::Duration::from_secs(30) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(sandboxed(pid), Some(true), "confined ({swap})");
            std::thread::sleep(std::time::Duration::from_millis(300));
            let _ = std::fs::create_dir(&sd); // the controller makes it before a sweep
            let n = kill_sandboxed_in(&env, &eng, Some(&sd), |_| false);
            let _ = child.kill(); // never leave the loop behind, caught or not
            let _ = child.wait();
            assert!(n >= 1, "caught ({swap})");
            assert!(!pid_exists(pid));
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Second delta review: a zombie of this user (sandbox_check cannot look it up) does not
    /// keep the sweep from finishing (three quiet passes, not the 10 s cap). The real kernel and
    /// the real probe, over a listing of the zombie alone: passes are counted instead of timed,
    /// since on the whole host any newcomer that exits before its check also restarts the count
    /// (3.2 s at load 8-11 with other lanes building, against a 2 s bound).
    #[test]
    fn a_zombie_does_not_stretch_the_sweep() {
        struct OnlyThis {
            pid: i32,
            passes: std::cell::Cell<usize>,
        }
        impl ProcOps for OnlyThis {
            fn start(&self, pid: i32) -> Option<(u64, u64)> {
                SysProcs.start(pid)
            }
            fn signal(&self, pid: i32, sig: i32) -> std::result::Result<(), i32> {
                SysProcs.signal(pid, sig)
            }
            fn list(&self) -> Vec<i32> {
                self.passes.set(self.passes.get() + 1);
                vec![self.pid]
            }
            fn children(&self, pid: i32) -> Vec<i32> {
                SysProcs.children(pid)
            }
            fn frozen(&self, pid: i32) -> bool {
                SysProcs.frozen(pid)
            }
            fn track(&self, pid: i32, held: Option<(u64, u64)>) {
                SysProcs.track(pid, held);
            }
        }
        let (root, env, eng, spawner) = confined("h1zombie");
        // confined like a guest's process: an exited one the sweep's own stops left unreaped
        let mut child = spawner
            .command(Path::new("/usr/bin/true"), [] as [&str; 0], &[])
            .spawn()
            .unwrap();
        // SAFETY: an all-zero siginfo_t is valid; WNOWAIT leaves the child a zombie.
        let waited = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(waited, 0, "{}", std::io::Error::last_os_error());
        let ops = OnlyThis {
            pid: child.id() as i32,
            passes: std::cell::Cell::new(0),
        };
        let probe = SandboxProbe::new(&env, &eng, Some(&root.join("server"))).unwrap();
        let sweep = kill_sandboxed_with(&ops, |p| probe.check(p), |_| false);
        assert_eq!(sweep.killed, 0);
        assert_eq!(ops.passes.get(), 3, "three quiet passes");
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}

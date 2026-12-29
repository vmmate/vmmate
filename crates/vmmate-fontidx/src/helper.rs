//! The client of the font metrics helper (docs/specs/font-metrics-helper.md sections 2, 3, 4, 6
//! and 7): finding it, asking its version, one batch of requests per index build, and checking
//! every response before the index uses it.
//!
//! The helper is a separate program of the engine class; this side only speaks its protocol and
//! never links its code.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::index::METRICS_SIZE;

/// The helper's file name, next to the controller's executable.
pub const NAME: &str = "vmmate-fontmetrics";
/// An absolute path that replaces the location (tests, the Mac operator's A/B).
pub const ENV: &str = "VMMATE_FONT_METRICS_HELPER";
/// The protocol this side speaks.
pub const PROTOCOL: u32 = 1;
/// Requests: a path of 1 to 4096 bytes.
pub const MAX_PATH: usize = 4096;
/// The largest type 2 or 3 payload.
pub const MAX_PAYLOAD: usize = 65_536;
/// A face record's fixed part: record length, type, declared faces, sfnt offset, has metrics,
/// metrics, payload length.
const FACE_FIXED: usize = 4 * 5 + METRICS_SIZE + 4;
/// The largest face record.
const MAX_RECORD: usize = MAX_PAYLOAD + 112;
/// Faces per response at most.
const MAX_FACES: u32 = 256;
/// How long the helper may take for one response after the previous one (section 4).
pub const PER_REQUEST: Duration = Duration::from_secs(2);
/// The allowance on top (IDX-6): the first response may take this long after the start.
pub const STARTUP: Duration = Duration::from_secs(10);
/// Standard error kept for the log.
const STDERR_KEEP: usize = 64 << 10;
/// Payload bytes of a whole batch at most: more could not fit an index anyway.
const MAX_BATCH_PAYLOAD: usize = crate::index::MAX_INDEX;

/// A helper that answered `--version` with protocol 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Helper {
    pub path: PathBuf,
    /// Its whole `--version` line, for the log (CACHE-2: not in the fingerprint).
    pub version: String,
}

/// What `--version` showed about the helper file (IDX-6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The file is missing: the index is built without it and kept.
    Missing,
    /// It answered in section 2's form with a protocol other than 1: built without it and kept.
    OtherProtocol,
    /// Any other failure (cannot be started, a failed or killed run, no line or a malformed one,
    /// too slow): built without it, degraded (CACHE-3), tried again later.
    Failed,
    Ready(Helper),
}

/// Where the helper is: `VMMATE_FONT_METRICS_HELPER` when it is an absolute path, else
/// [`NAME`] in the controller executable's directory.
pub fn locate(env: Option<&std::ffi::OsStr>, exe_dir: Option<&Path>) -> Option<PathBuf> {
    match env {
        Some(v) => Some(PathBuf::from(v)).filter(|p| p.is_absolute()),
        None => exe_dir.map(|d| d.join(NAME)),
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// `<spawn.h>` (Apple): descriptor `fd` stays open across `POSIX_SPAWN_CLOEXEC_DEFAULT`.
    fn posix_spawn_file_actions_addinherit_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        fd: libc::c_int,
    ) -> libc::c_int;
}

/// `<spawn.h>` `POSIX_SPAWN_CLOEXEC_DEFAULT` (Apple; not in `libc`).
#[cfg(target_os = "macos")]
const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_int = 0x4000;

/// Pre-built `posix_spawn(..., POSIX_SPAWN_SETEXEC | POSIX_SPAWN_CLOEXEC_DEFAULT, ...)` state
/// for [`spawn`] on macOS.
///
/// Built before the fork so `pre_exec` only calls `posix_spawn` and lets the kernel close every
/// descriptor except 0, 1 and 2 instead of looping `fcntl` up to `RLIMIT_NOFILE`.
#[cfg(target_os = "macos")]
struct CleanExec {
    attr: libc::posix_spawnattr_t,
    actions: libc::posix_spawn_file_actions_t,
    path: std::ffi::CString,
    _argv: Vec<std::ffi::CString>,
    argv_ptrs: Vec<*mut libc::c_char>,
    envp_ptrs: [*mut libc::c_char; 1],
}

// SAFETY: the pointers point into the CStrings this value owns, which never move or change;
// the attribute and file actions are only read (by posix_spawn) after they are set up.
#[cfg(target_os = "macos")]
unsafe impl Send for CleanExec {}
// SAFETY: as above; nothing is mutated through a shared reference.
#[cfg(target_os = "macos")]
unsafe impl Sync for CleanExec {}

#[cfg(target_os = "macos")]
impl CleanExec {
    fn new(path: &Path, args: &[&str]) -> std::io::Result<Self> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let path = CString::new(path.as_os_str().as_bytes())?;
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(path.clone());
        for a in args {
            argv.push(CString::new(*a)?);
        }
        let argv_ptrs: Vec<*mut libc::c_char> = argv
            .iter()
            .map(|s| s.as_ptr().cast_mut())
            .chain([std::ptr::null_mut()])
            .collect();
        let envp_ptrs = [std::ptr::null_mut()];

        let mut attr: libc::posix_spawnattr_t = std::ptr::null_mut();
        // SAFETY: attr is a valid out pointer; on success it is destroyed below or in Drop.
        let r = unsafe { libc::posix_spawnattr_init(&mut attr) };
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r));
        }

        let mut actions: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        // SAFETY: actions is a valid out pointer; on success it is destroyed in Drop.
        let r = unsafe { libc::posix_spawn_file_actions_init(&mut actions) };
        if r != 0 {
            // SAFETY: attr was initialised above.
            unsafe { libc::posix_spawnattr_destroy(&mut attr) };
            return Err(std::io::Error::from_raw_os_error(r));
        }

        // Owned from here so any later failure drops it and destroys both attr and actions.
        let mut me = Self {
            attr,
            actions,
            path,
            _argv: argv,
            argv_ptrs,
            envp_ptrs,
        };
        // SAFETY: attr was initialised above.
        let r = unsafe {
            libc::posix_spawnattr_setflags(
                &mut me.attr,
                (libc::POSIX_SPAWN_SETEXEC | POSIX_SPAWN_CLOEXEC_DEFAULT) as libc::c_short,
            )
        };
        if r != 0 {
            return Err(std::io::Error::from_raw_os_error(r));
        }
        for fd in 0..3 {
            // SAFETY: actions was initialised above.
            let r = unsafe { posix_spawn_file_actions_addinherit_np(&mut me.actions, fd) };
            if r != 0 {
                return Err(std::io::Error::from_raw_os_error(r));
            }
        }
        Ok(me)
    }

    /// Replace this (forked) process. Returns only on failure.
    fn exec(&self) -> std::io::Error {
        // SAFETY: every pointer is valid and NUL-terminated (arrays end with null), owned by self.
        let r = unsafe {
            libc::posix_spawn(
                std::ptr::null_mut(),
                self.path.as_ptr(),
                &self.actions,
                &self.attr,
                self.argv_ptrs.as_ptr(),
                self.envp_ptrs.as_ptr(),
            )
        };
        std::io::Error::from_raw_os_error(if r == 0 { libc::EIO } else { r })
    }
}

#[cfg(target_os = "macos")]
impl Drop for CleanExec {
    fn drop(&mut self) {
        // SAFETY: attr and actions were initialised in new and are destroyed once.
        unsafe {
            libc::posix_spawnattr_destroy(&mut self.attr);
            libc::posix_spawn_file_actions_destroy(&mut self.actions);
        }
    }
}

/// Start the helper with `args`: an empty environment, `/` as its directory, pipes for its
/// standard streams, and no other inherited descriptor (IDX-7).
fn spawn(path: &Path, args: &[&str]) -> std::io::Result<Child> {
    let mut cmd = Command::new(path);
    cmd.args(args)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "macos")]
    {
        let exec = CleanExec::new(path, args)?;
        // SAFETY: the closure runs in the forked child before exec and calls only posix_spawn
        // with pre-built structures; it allocates nothing and touches no lock.
        unsafe {
            cmd.pre_exec(move || Err(exec.exec()));
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // the soft limit on descriptors, read here: the child only marks them close-on-exec
        // SAFETY: a zeroed rlimit is a valid out-buffer for getrlimit.
        let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
        // SAFETY: lim is a valid, exclusive out-buffer.
        let max_fd = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
            lim.rlim_cur.min(1 << 20) as libc::c_int
        } else {
            1 << 20
        };
        // SAFETY: the closure runs in the forked child before exec and calls only close_range and
        // fcntl, which are async-signal-safe; it allocates nothing and touches no lock.
        unsafe {
            cmd.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if libc::syscall(
                    libc::SYS_close_range,
                    3u32,
                    u32::MAX,
                    libc::CLOSE_RANGE_CLOEXEC,
                ) == 0
                {
                    return Ok(());
                }
                for fd in 3..max_fd {
                    let fl = libc::fcntl(fd, libc::F_GETFD);
                    if fl >= 0 && fl & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
                    }
                }
                Ok(())
            });
        }
    }
    cmd.spawn()
}

/// Wait for `child` until `deadline`; its exit status, or `None` after killing it.
fn wait_until(child: &mut Child, deadline: Instant) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Drain a stream on its own thread, keeping its first `keep` bytes.
fn drain(mut r: impl Read + Send + 'static, keep: usize) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf) {
            if n == 0 {
                break;
            }
            let room = keep.saturating_sub(kept.len());
            kept.extend_from_slice(buf.get(..n.min(room)).unwrap_or(&[]));
        }
        let _ = tx.send(kept);
    });
    rx
}

/// Maximum bytes accepted from `--version` before treating the output as invalid.
const MAX_VERSION_LINE: usize = 256;

/// Ask the helper at `path` for its version (IDX-6, IDX-7): it must exit 0 within
/// [`PER_REQUEST`] after printing one line of section 2's form.
///
/// Once the process has exited its whole output is already in the pipe, so this reads
/// non-blocking and does not wait for end of file: a process another thread forks at that
/// moment holds a copy of the pipe until it execs, which would otherwise stall or fail the
/// probe.
pub fn probe(path: &Path) -> Probe {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Probe::Missing,
        Err(_) => return Probe::Failed,
        Ok(_) => {}
    }
    let Ok(mut child) = spawn(path, &["--version"]) else {
        return Probe::Failed;
    };
    drop(child.stdin.take());
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Probe::Failed;
    };
    let fd = stdout.as_raw_fd();
    // SAFETY: fd is our open stdout pipe descriptor.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: fl holds fd's current status flags; adding O_NONBLOCK is valid for a pipe.
    if fl < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) } < 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Probe::Failed;
    }
    let _err = drain(stderr, STDERR_KEEP);
    let Some(status) = wait_until(&mut child, Instant::now() + PER_REQUEST) else {
        return Probe::Failed;
    };
    if !status.success() {
        return Probe::Failed;
    }
    let mut line = Vec::new();
    let mut buf = [0u8; MAX_VERSION_LINE + 1];
    loop {
        match stdout.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let Some(chunk) = buf.get(..n) else {
                    return Probe::Failed;
                };
                line.extend_from_slice(chunk);
                if line.len() > MAX_VERSION_LINE {
                    return Probe::Failed;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => return Probe::Failed,
        }
    }
    let Ok(line) = String::from_utf8(line) else {
        return Probe::Failed;
    };
    let line = line.strip_suffix('\n').unwrap_or(&line);
    let decimal = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit());
    let words: Vec<&str> = line.split(' ').collect();
    match words.as_slice() {
        [name, protocol, revision] if *name == NAME && decimal(protocol) && decimal(revision) => {
            if protocol.parse::<u32>().ok() == Some(PROTOCOL) {
                Probe::Ready(Helper {
                    path: path.to_path_buf(),
                    version: line.to_string(),
                })
            } else {
                Probe::OtherProtocol
            }
        }
        _ => Probe::Failed,
    }
}

/// One face record of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Face {
    pub face_type: u32,
    pub declared: u32,
    pub sfnt_offset: u32,
    pub metrics: Option<[u8; METRICS_SIZE]>,
    pub payload: Vec<u8>,
}

/// A valid response: status 0, or status 1 with its faces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    InProcess,
    Faces(Vec<Face>),
}

/// The result of one batch.
#[derive(Debug, Default)]
pub struct Batch {
    /// Per request, its valid response; `None` after the batch broke off (IDX-6).
    pub answers: Vec<Option<Answer>>,
    /// The batch hit IDX-6 (a malformed or cut-off response, an exit before every answer, an exit
    /// status other than 0, a signal, a timeout), or the helper exited with status 5.
    pub degraded: bool,
    /// The batch's process started; one that cannot be started leaves the index to be built
    /// without the helper, degraded (IDX-6, CACHE-3).
    pub started: bool,
    /// The start of the helper's standard error, for the log.
    pub stderr: String,
}

fn read_u32(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

/// Read and check one response (section 4, IDX-6); `None` when it breaks the format. `budget`
/// is what is left of the batch's payload allowance.
fn read_answer(r: &mut impl Read, budget: &mut usize) -> Option<Answer> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    let status = read_u32(r)?;
    let count = read_u32(r)?;
    if &magic != b"MFM1" || status > 1 || count > MAX_FACES || (status == 0 && count != 0) {
        return None;
    }
    if status == 0 {
        return Some(Answer::InProcess);
    }
    let mut faces = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let len = read_u32(r)? as usize;
        if !len.is_multiple_of(4) || !(FACE_FIXED..=MAX_RECORD).contains(&len) {
            return None;
        }
        let mut rec = vec![0u8; len - 4];
        r.read_exact(&mut rec).ok()?;
        let w = |i: usize| crate::le::rd32(&rec, 4 * i);
        let (face_type, declared, sfnt_offset, has) = (w(0)?, w(1)?, w(2)?, w(3)?);
        let metrics: [u8; METRICS_SIZE] = rec.get(16..16 + METRICS_SIZE)?.try_into().ok()?;
        let plen = crate::le::rd32(&rec, 16 + METRICS_SIZE)? as usize;
        let payload_ok = match face_type {
            1 => plen == 0,
            2 | 3 => (1..=MAX_PAYLOAD).contains(&plen),
            _ => false,
        };
        if !payload_ok
            || has > 1
            || (FACE_FIXED + plen).next_multiple_of(4) != len
            || (face_type == 2 && sfnt_offset != 0)
            || (has == 0 && metrics.iter().any(|&b| b != 0))
        {
            return None;
        }
        *budget = budget.checked_sub(plen)?;
        let start = 20 + METRICS_SIZE;
        faces.push(Face {
            face_type,
            declared,
            sfnt_offset,
            metrics: (has == 1).then_some(metrics),
            payload: rec.get(start..start + plen)?.to_vec(),
        });
    }
    Some(Answer::Faces(faces))
}

enum Event {
    Answer(Answer),
    Broken,
    /// After the last answer: the helper's output ended (true) or went on (false).
    End(bool),
}

/// Run one batch: every path (absolute UTF-8, 1 to 4096 bytes; the caller sends nothing else)
/// in order, one response each, under the time limits of IDX-6.
pub fn run(helper: &Path, paths: &[&[u8]]) -> Batch {
    let mut batch = Batch {
        answers: vec![None; paths.len()],
        ..Batch::default()
    };
    let mut req = Vec::new();
    for p in paths {
        if p.is_empty()
            || p.len() > MAX_PATH
            || p.contains(&0)
            || p.first() != Some(&b'/')
            || std::str::from_utf8(p).is_err()
        {
            batch.degraded = true;
            return batch;
        }
        req.extend_from_slice(&(p.len() as u32).to_le_bytes());
        req.extend_from_slice(p);
    }
    let Ok(mut child) = spawn(helper, &["--batch", "1"]) else {
        return batch;
    };
    batch.started = true;
    let start = Instant::now();
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        batch.degraded = true;
        return batch;
    };
    // the requests are written from their own thread so that neither side blocks the other
    std::thread::spawn(move || {
        let _ = stdin.write_all(&req);
    });
    let errs = drain(stderr, STDERR_KEEP);
    let n = paths.len();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut r = std::io::BufReader::new(stdout);
        let mut budget = MAX_BATCH_PAYLOAD;
        for _ in 0..n {
            let ev = match read_answer(&mut r, &mut budget) {
                Some(a) => Event::Answer(a),
                None => Event::Broken,
            };
            let broken = matches!(ev, Event::Broken);
            if tx.send(ev).is_err() || broken {
                return;
            }
        }
        let mut one = [0u8; 1];
        let _ = tx.send(Event::End(matches!(r.read(&mut one), Ok(0))));
    });
    let total = start + STARTUP + PER_REQUEST * u32::try_from(n).unwrap_or(u32::MAX);
    let mut last = start;
    let mut clean = true;
    for (i, slot) in batch.answers.iter_mut().enumerate() {
        let allowance = if i == 0 { STARTUP } else { PER_REQUEST };
        let deadline = (last + allowance).min(total);
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Answer(a)) => {
                *slot = Some(a);
                last = Instant::now();
            }
            _ => {
                clean = false;
                break;
            }
        }
    }
    if clean {
        let deadline = last + PER_REQUEST;
        clean = matches!(
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Ok(Event::End(true))
        ) && wait_until(&mut child, deadline).is_some_and(|s| s.success());
    }
    if !clean {
        let _ = child.kill();
        let _ = child.wait();
        batch.degraded = true;
    }
    let err = errs.recv_timeout(PER_REQUEST).unwrap_or_default();
    batch.stderr = String::from_utf8_lossy(&err).into_owned();
    batch
}

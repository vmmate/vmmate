//! Agent-facing high-level helpers: the hand-in folder, automatic first-use Windows base
//! preparation, `run_windows_program`, and `installed_programs`.

use std::cell::Cell;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::apps::{Found, Kind};
use crate::error::{Error, Result};
use crate::runtime::Runtime;
use crate::setup::DEFAULT_WINDOWS_BASE;

/// Default wait for `run_windows_program` (both preparing Windows and running console programs).
const DEFAULT_TIMEOUT_MS: u64 = 45_000;
/// Longest wait `run_windows_program` allows for a command-line program.
const MAX_TIMEOUT_MS: u64 = 3_600_000;
/// Maximum time `run_windows_program` waits for first-use Windows preparation before returning
/// `state: "preparing"`.
const MAX_PREP_WAIT: Duration = Duration::from_secs(45);
/// Poll interval while waiting for the detached `setup windows` child.
const PREP_POLL: Duration = Duration::from_millis(200);
/// Minimum interval between forwarded `setup windows` step progress messages.
const PREP_SAY_EVERY: Duration = Duration::from_secs(2);
/// Interval between heartbeat progress messages while a console program runs.
const RUN_HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// Bytes read from an installed program for classification (matches `apps::SCAN`).
const CLASSIFY_HEAD_MAX: u64 = 8 << 20;
/// Maximum bytes read from `agent-setup.log` when checking progress or errors.
const LOG_READ_CAP: u64 = 1 << 20;

// ---- 1a. The hand-in folder ----

/// Path of the hand-in folder under `home`: `<home>/handin`.
pub fn handin_dir(home: &Path) -> PathBuf {
    home.join("handin")
}

/// Ensure `<home>/handin` exists with mode 0700 and is a real directory owned by this user (never
/// a symlink). Files placed here may be read for an agent without a separate grant.
pub fn ensure_handin(home: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    std::fs::create_dir_all(home).map_err(|e| Error::io_path("create", home, e))?;
    let dir = handin_dir(home);
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Error::io_path("create", &dir, e)),
    }
    let meta = std::fs::symlink_metadata(&dir).map_err(|e| Error::io_path("stat", &dir, e))?;
    if !meta.file_type().is_dir() {
        return Err(Error::PolicyViolation(format!(
            "{} is not a real directory",
            dir.display()
        )));
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    if meta.uid() != uid {
        return Err(Error::PolicyViolation(format!(
            "{} is not owned by this user",
            dir.display()
        )));
    }
    if meta.mode() & 0o077 != 0 {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::io_path("chmod", &dir, e))?;
    }
    Ok(dir)
}

// ---- 1b. Preparing Windows ----

/// Outcome of [`ensure_windows`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ready {
    /// The Windows base is on disk and ready to fork.
    Ready { base: String },
    /// A detached `setup windows` process is still preparing the base; call again later.
    Preparing { since_ms: u64 },
}

/// Abstracted child handle for [`Prep`] so unit tests can drive the state machine without
/// spawning a real subprocess.
trait SetupChild: Send {
    /// Non-blocking check: `Ok(Some(success))` once exited, `Ok(None)` while still running.
    fn try_wait(&mut self) -> std::io::Result<Option<bool>>;
}

impl SetupChild for std::process::Child {
    fn try_wait(&mut self) -> std::io::Result<Option<bool>> {
        std::process::Child::try_wait(self).map(|opt| opt.map(|s| s.success()))
    }
}

struct PrepJob {
    id: u64,
    child: Box<dyn SetupChild>,
    started: Instant,
    log: PathBuf,
}

#[derive(Default)]
struct PrepInner {
    next_id: u64,
    job: Option<PrepJob>,
    /// Last finished job id and its error message, so concurrent waiters that joined the same
    /// attempt see the failure instead of immediately re-spawning.
    last_error: Option<(u64, String)>,
}

/// Tracks a single in-flight `setup windows` child across calls on a borrowed [`Runtime`].
/// Dropping `Prep` when the server exits leaves the child running in its own process group so
/// first-use setup finishes cleanly.
#[derive(Default)]
pub struct Prep {
    inner: Mutex<PrepInner>,
}

/// Start this binary as detached `setup windows --json --base <base>` in its own process group,
/// writing stdout and stderr to `<home>/logs/agent-setup.log` (mode 0600).
#[allow(
    clippy::disallowed_methods,
    reason = "host-side start of our own `vmmate setup windows`, not a guest program; \
              every engine process it starts goes through ConfinedSpawner"
)]
fn spawn_setup_child(home: &Path, base: &str) -> Result<(Box<dyn SetupChild>, PathBuf)> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| Error::io("current_exe", e))?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs).map_err(|e| Error::io_path("create", &logs, e))?;
    let log_path = logs.join("agent-setup.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&log_path)
        .map_err(|e| Error::io_path("open", &log_path, e))?;
    let _ = log.set_permissions(std::fs::Permissions::from_mode(0o600));
    let err = log
        .try_clone()
        .map_err(|e| Error::io_path("dup", &log_path, e))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["setup", "windows", "--json", "--base", base]);
    cmd.env_remove(vmmate_switches::AGENT_INTERNET_TEST.vmmate_name());
    cmd.stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .process_group(0);
    let child = cmd
        .spawn()
        .map_err(|e| Error::io("spawn setup windows", e))?;
    Ok((Box::new(child), log_path))
}

/// Read at most [`LOG_READ_CAP`] bytes from `path` (regular file, no symlink).
fn read_log_text(path: &Path) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    f.take(LOG_READ_CAP).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Extract a human-readable progress phrase from the last `{"step": ...}` JSON line in the setup
/// log.
fn last_step_text(log: &Path) -> Option<String> {
    let text = read_log_text(log)?;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(step) = v.get("step").and_then(Value::as_str) else {
            continue;
        };
        let what = v.get("what").and_then(Value::as_str).unwrap_or("");
        return Some(match (step, what) {
            ("checking", "engine") => "checking the engine".into(),
            ("checking", w) if !w.is_empty() => format!("checking {w}"),
            ("preparing", "base_create") => "creating the Windows base".into(),
            ("preparing", "engine_warm") => "warming the engine".into(),
            ("preparing", w) if !w.is_empty() => format!("preparing {w}"),
            ("selftest", _) => "running the sandbox self-test".into(),
            (s, _) => s.to_string(),
        });
    }
    None
}

/// Extract the error message from the last `{"error": {"message": ...}}` line in the setup log,
/// falling back to the last non-empty line.
fn last_error_message(log: &Path) -> String {
    let Some(text) = read_log_text(log) else {
        return "Windows setup failed".into();
    };
    let mut fallback: Option<String> = None;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if fallback.is_none() {
            fallback = Some(trimmed.chars().take(240).collect());
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed)
            && let Some(msg) = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
            && !msg.is_empty()
        {
            return msg.to_string();
        }
    }
    fallback.unwrap_or_else(|| "Windows setup failed".into())
}

/// Ensure the default Windows base exists, spawning at most one detached `setup windows` child
/// across callers and waiting up to `wait` for it. Progress steps from the child's log are passed
/// to `say`.
pub fn ensure_windows(rt: &Runtime, wait: Duration, say: &dyn Fn(&str)) -> Result<Ready> {
    let home = rt.home().to_path_buf();
    ensure_windows_with(
        &rt.prep,
        DEFAULT_WINDOWS_BASE,
        wait,
        PREP_POLL,
        |b| rt.base_dir(b).is_ok(),
        |b| spawn_setup_child(&home, b),
        say,
    )
}

/// Testable state machine behind [`ensure_windows`].
///
/// While a `setup windows` child started by this controller is still running, this keeps waiting
/// (and returns [`Ready::Preparing`] on timeout) even if the base directory already exists,
/// because the child's warm-up and self-test are still in flight. When no child of ours is
/// running and the base already exists, it returns [`Ready::Ready`] at once.
fn ensure_windows_with(
    prep: &Prep,
    base: &str,
    wait: Duration,
    poll: Duration,
    base_ready: impl Fn(&str) -> bool,
    spawn: impl Fn(&str) -> Result<(Box<dyn SetupChild>, PathBuf)>,
    say: &dyn Fn(&str),
) -> Result<Ready> {
    let caller_started = Instant::now();
    let mut joined_id: Option<u64> = None;
    let mut last_announced: Option<String> = None;

    loop {
        enum Tick {
            Ready,
            Failed(String),
            Running { log: PathBuf, since_ms: u64 },
        }

        let tick = {
            let mut guard = prep.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(j) = guard.job.as_mut() {
                joined_id = Some(j.id);
                match j.child.try_wait() {
                    Ok(Some(success)) => {
                        let finished = guard.job.take();
                        if success && base_ready(base) {
                            Tick::Ready
                        } else if let Some(fin) = finished {
                            let msg = format!(
                                "{}; see {}",
                                last_error_message(&fin.log),
                                fin.log.display()
                            );
                            guard.last_error = Some((fin.id, msg.clone()));
                            Tick::Failed(msg)
                        } else {
                            Tick::Failed("Windows setup failed".into())
                        }
                    }
                    Ok(None) => Tick::Running {
                        log: j.log.clone(),
                        since_ms: j.started.elapsed().as_millis() as u64,
                    },
                    Err(e) => {
                        let finished = guard.job.take();
                        if base_ready(base) {
                            Tick::Ready
                        } else {
                            let msg = match finished {
                                Some(fin) => format!(
                                    "could not poll setup process ({e}); see {}",
                                    fin.log.display()
                                ),
                                None => format!("could not poll setup process: {e}"),
                            };
                            if let Some(id) = joined_id {
                                guard.last_error = Some((id, msg.clone()));
                            }
                            Tick::Failed(msg)
                        }
                    }
                }
            } else if let Some(id) = joined_id
                && let Some((err_id, msg)) = &guard.last_error
                && *err_id == id
            {
                Tick::Failed(msg.clone())
            } else if base_ready(base) {
                Tick::Ready
            } else {
                let (child, log) = spawn(base)?;
                guard.next_id = guard.next_id.wrapping_add(1);
                let id = guard.next_id;
                joined_id = Some(id);
                guard.job = Some(PrepJob {
                    id,
                    child,
                    started: Instant::now(),
                    log: log.clone(),
                });
                Tick::Running { log, since_ms: 0 }
            }
        };

        match tick {
            Tick::Ready => {
                return Ok(Ready::Ready {
                    base: base.to_string(),
                });
            }
            Tick::Failed(msg) => return Err(Error::HelperFailed(msg)),
            Tick::Running { log, since_ms } => {
                if let Some(step) = last_step_text(&log)
                    && last_announced.as_deref() != Some(step.as_str())
                {
                    say(&step);
                    last_announced = Some(step);
                }
                let elapsed = caller_started.elapsed();
                if elapsed >= wait {
                    return Ok(Ready::Preparing { since_ms });
                }
                let sleep_for = poll.min(wait.saturating_sub(elapsed));
                if !sleep_for.is_zero() {
                    std::thread::sleep(sleep_for);
                }
            }
        }
    }
}

// ---- 1c. run_windows_program ----

fn is_dos_path(p: &str) -> bool {
    p.len() >= 3 && (p.starts_with("C:\\") || p.starts_with("c:\\"))
}

fn is_zip_path(p: &str) -> bool {
    p.to_ascii_lowercase().ends_with(".zip")
}

fn zip_error() -> Error {
    Error::InvalidArgument(
        "unpack the archive on the Mac, copy the folder in, then pass the folder as path and the program as program"
            .into(),
    )
}

/// Validate a relative `program` path inside a folder and return its plain components.
fn parse_program_rel(program: &str) -> Result<Vec<String>> {
    if program.is_empty()
        || program.contains('\0')
        || program.contains(':')
        || program.starts_with(['/', '\\'])
        || program.ends_with(['/', '\\'])
    {
        return Err(Error::InvalidArgument(
            "program must be a relative path inside the folder (e.g. bin/app.exe), without a leading slash or drive prefix"
                .into(),
        ));
    }
    if is_zip_path(program) {
        return Err(zip_error());
    }
    let mut parts = Vec::new();
    for seg in program.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(Error::InvalidArgument(
                "program must be a plain relative path inside the folder without `.` or `..` segments"
                    .into(),
            ));
        }
        parts.push(seg.to_string());
    }
    if parts.is_empty() {
        return Err(Error::InvalidArgument(
            "program must name a file inside the folder".into(),
        ));
    }
    Ok(parts)
}

/// Refuse copying the person's home, Downloads, Desktop, or Documents folder itself.
/// Fails closed when the person's home folder cannot be determined, matching `grants::check_rules`.
/// VMMate's data under `home` is refused too, except a folder below its hand-in folder.
fn check_not_wide_folder(dir: &Path, home: &Path, homes: &crate::grants::Homes) -> Result<()> {
    if !homes.known {
        return Err(Error::PolicyViolation(format!(
            "{} cannot be copied as a folder: your home folder is unknown",
            dir.display()
        )));
    }
    let norm = |p: &Path| -> PathBuf {
        let stripped = crate::grants::strip_data_volume(p);
        let collapsed: PathBuf = stripped.components().collect();
        PathBuf::from(collapsed.to_string_lossy().to_ascii_lowercase())
    };
    let target = norm(dir);
    let user = norm(&homes.user);
    for wide in [
        user.clone(),
        user.join("downloads"),
        user.join("desktop"),
        user.join("documents"),
    ] {
        if target == wide {
            return Err(Error::PolicyViolation(
                "that would copy everything in it: put the program in a folder of its own".into(),
            ));
        }
    }
    let wide = |canon: &Path| {
        let data: &[PathBuf] = if is_below_handin(home, canon) {
            &[]
        } else {
            &homes.vmmate
        };
        vmmate_fscopy::folder::too_wide(canon, &homes.user, data)
    };
    match std::fs::canonicalize(dir) {
        Ok(canon) if wide(&canon) => {
            return Err(Error::PolicyViolation(
                "that would copy everything in it: put the program in a folder of its own".into(),
            ));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(Error::PolicyViolation(
                "that would copy everything in it: put the program in a folder of its own".into(),
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Whether canonical `dir` is below `<home>/handin`, not that folder itself. A link in place of
/// the hand-in folder is not followed.
fn is_below_handin(home: &Path, dir: &Path) -> bool {
    std::fs::canonicalize(home).is_ok_and(|h| {
        dir.strip_prefix(handin_dir(&h))
            .is_ok_and(|rest| rest.components().next().is_some())
    })
}

fn compact_verdict(ans: &vmmate_compatdb::Answer) -> Value {
    json!({
        "label": ans.label,
        "source": ans.source,
        "reasons": ans.reasons,
        "notes": ans.notes,
    })
}

fn is_blocking_verdict(ans: &vmmate_compatdb::Answer) -> bool {
    ans.verdict == vmmate_compatdb::Verdict::DoesntWorkYet
        && ans
            .reasons
            .iter()
            .any(|r| matches!(r.as_str(), "driver" | "anti_cheat" | "cpu" | "not_windows"))
}

fn non_empty_value(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn missing_dlls(report: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let lists = [
        report.get("gaps").and_then(Value::as_array),
        report.get("imports").and_then(Value::as_array),
        report
            .get("imports")
            .and_then(|i| i.get("gaps"))
            .and_then(Value::as_array),
    ];
    for list in lists.into_iter().flatten() {
        for g in list {
            if matches!(
                g.get("kind").and_then(Value::as_str),
                Some("missing_dll" | "missing_delay_dll")
            ) && let Some(subj) = g.get("subject").and_then(Value::as_str)
                && !subj.is_empty()
                && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(subj))
            {
                out.push(subj.to_string());
            }
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgKind {
    Console,
    Script,
    App,
    Installer,
}

impl ProgKind {
    fn as_str(self) -> &'static str {
        match self {
            ProgKind::Console => "console",
            ProgKind::Script => "script",
            ProgKind::App => "app",
            ProgKind::Installer => "installer",
        }
    }
}

/// Read the head of an installed file inside `env_dir` using `guestfs` (never following links).
fn read_guest_head(env_dir: &Path, exe_dos: &str) -> Result<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let host = crate::engine::dos_to_host(env_dir, exe_dos)?;
    let f = crate::guestfs::open_file(env_dir, &host)?;
    let m = f.metadata().map_err(|e| Error::io_path("stat", &host, e))?;
    if m.nlink() != 1 {
        return Err(Error::PolicyViolation(format!(
            "{} has {} names (hard links)",
            host.display(),
            m.nlink()
        )));
    }
    let mut head = Vec::new();
    f.take(CLASSIFY_HEAD_MAX)
        .read_to_end(&mut head)
        .map_err(|e| Error::io_path("read", &host, e))?;
    Ok(head)
}

fn classify_installed(exe_dos: &str, head: &[u8]) -> Result<ProgKind> {
    let name = exe_dos.rsplit('\\').next().unwrap_or(exe_dos);
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".bat") || lower.ends_with(".cmd") {
        return Ok(ProgKind::Script);
    }
    match crate::apps::classify(name, head).map_err(Error::InvalidArgument)? {
        Kind::Msi | Kind::Installer | Kind::MaybeInstaller => Ok(ProgKind::Installer),
        Kind::Program => {
            // PE subsystem 3 = IMAGE_SUBSYSTEM_WINDOWS_CUI (console).
            let is_console = vmmate_pe::Pe::parse(head).is_ok_and(|pe| pe.subsystem == 3);
            if is_console {
                Ok(ProgKind::Console)
            } else {
                Ok(ProgKind::App)
            }
        }
    }
}

/// Whether `exe_dos` inside `env_dir` is an installer (any error: false). A program that only asks
/// for administrator rights counts when its name says so.
pub(crate) fn is_installer(env_dir: &Path, exe_dos: &str) -> bool {
    let name = exe_dos.rsplit('\\').next().unwrap_or(exe_dos);
    let low = name.to_ascii_lowercase();
    read_guest_head(env_dir, exe_dos)
        .and_then(|head| crate::apps::classify(name, &head).map_err(Error::InvalidArgument))
        .is_ok_and(|k| match k {
            Kind::Msi | Kind::Installer => true,
            Kind::MaybeInstaller => low.contains("setup") || low.contains("install"),
            Kind::Program => false,
        })
}

fn parse_timeout_ms(a: &Value) -> Result<u64> {
    match a.get("timeout_ms") {
        None | Some(Value::Null) => Ok(DEFAULT_TIMEOUT_MS),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                Error::InvalidArgument(
                    "timeout_ms must be a positive integer (1 to 3600000)".into(),
                )
            })?;
            if n == 0 {
                return Err(Error::InvalidArgument(
                    "timeout_ms must be at least 1".into(),
                ));
            }
            Ok(n.min(MAX_TIMEOUT_MS))
        }
    }
}

fn parse_string_array(a: &Value, key: &str) -> Result<Vec<String>> {
    match a.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| Error::InvalidArgument(format!("`{key}` must be strings")))
            })
            .collect(),
        _ => Err(Error::InvalidArgument(format!(
            "`{key}` must be an array of strings"
        ))),
    }
}

/// Run `f` while a scoped heartbeat thread emits periodic progress updates on `sink`.
/// A `Drop` guard signals the heartbeat thread to stop even if `f` panics, so the scope never
/// hangs waiting for it.
fn with_run_heartbeat<T>(
    sink: Option<crate::mcp::ProgressSink>,
    interval: Duration,
    f: impl FnOnce() -> T,
) -> T {
    struct StopHeartbeat<'a>(&'a (Mutex<bool>, Condvar));
    impl Drop for StopHeartbeat<'_> {
        fn drop(&mut self) {
            *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
            self.0.1.notify_all();
        }
    }
    let done = (Mutex::new(false), Condvar::new());
    std::thread::scope(|sc| {
        if let Some(sink) = sink {
            let done = &done;
            sc.spawn(move || {
                let t0 = Instant::now();
                let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
                while !*finished {
                    let (g, _) = done
                        .1
                        .wait_timeout(finished, interval)
                        .unwrap_or_else(|e| e.into_inner());
                    finished = g;
                    if *finished {
                        break;
                    }
                    let secs = t0.elapsed().as_secs().max(1);
                    sink.emit(&format!("running ({secs} s)"));
                }
            });
        }
        let _stop = StopHeartbeat(&done);
        f()
    })
}

/// High-level entry point for running a Windows program on this Mac.
pub fn run_windows_program(rt: &Runtime, a: &Value) -> Result<Value> {
    let path = a
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::InvalidArgument("missing required string `path`".into()))?;
    if path.is_empty() {
        return Err(Error::InvalidArgument(
            "path must be an absolute Mac path or a C:\\ path with env".into(),
        ));
    }
    let program = a.get("program").and_then(Value::as_str);
    let folder = a.get("folder").and_then(Value::as_bool).unwrap_or(false);
    let args = parse_string_array(a, "args")?;
    let env_given = a.get("env").and_then(Value::as_str);
    let stdin = a.get("stdin").and_then(Value::as_str);
    let timeout_ms = parse_timeout_ms(a)?;
    let show = a.get("show").and_then(Value::as_bool).unwrap_or(false);
    let anyway = a.get("anyway").and_then(Value::as_bool).unwrap_or(false);

    // 1. Validate arguments.
    let is_dos = is_dos_path(path);
    if is_zip_path(path) {
        return Err(zip_error());
    }
    let prog_parts = program.map(parse_program_rel).transpose()?;
    if is_dos {
        if env_given.is_none() {
            return Err(Error::InvalidArgument(
                "a C:\\ path requires `env` (the environment it lives in); for a file on this Mac pass its absolute Mac path"
                    .into(),
            ));
        }
        if prog_parts.is_some() || folder {
            return Err(Error::InvalidArgument(
                "`program` and `folder` apply to a Mac path, not a C:\\ path".into(),
            ));
        }
    } else if !Path::new(path).is_absolute() {
        return Err(Error::InvalidArgument(format!(
            "path {path:?} must be an absolute Mac path (starting with /) or a C:\\ path with env"
        )));
    }

    // 2. Open the target program before anything slow happens (missing file / needed grant).
    crate::mcp::progress("checking the program");
    enum SourcePlan {
        Dos {
            dos_path: String,
        },
        MacFile {
            file_path: PathBuf,
        },
        MacFolder {
            folder_path: PathBuf,
            rel_parts: Vec<String>,
        },
    }

    let (plan, verdict_ans) = if is_dos {
        let env_id =
            env_given.ok_or_else(|| Error::InvalidArgument("a C:\\ path requires `env`".into()))?;
        let meta = rt.meta(env_id)?;
        rt.may_read(env_id, &meta.dir, false)?;
        let host = crate::engine::dos_to_host(&meta.dir, path)?;
        let f = crate::guestfs::open_file(&meta.dir, &host)?;
        let check = crate::mcp::check_opened_file(rt.home(), &host, f)?;
        (
            SourcePlan::Dos {
                dos_path: path.to_string(),
            },
            check.answer,
        )
    } else {
        let mac_path = Path::new(path);
        let (opened_fd, checked) = if rt.serves_agent() {
            crate::grants::Store::new(rt.home()).open_for_agent(mac_path, false)?
        } else {
            crate::grants::open_source(mac_path)?
        };
        let homes = crate::grants::Homes::current(rt.home());
        if checked.is_dir {
            let rel_parts = prog_parts.ok_or_else(|| {
                Error::InvalidArgument(
                    "path is a folder: pass `program` to name the program inside it (e.g. bin/app.exe)"
                        .into(),
                )
            })?;
            check_not_wide_folder(&checked.path, rt.home(), &homes)?;
            if rt.serves_agent()
                && let Some(hl) = crate::grants::find_hard_link(&opened_fd)?
            {
                return Err(Error::PolicyViolation(format!(
                    "{} has other hard links: not read for an agent",
                    checked.path.join(hl).display()
                )));
            }
            let mut target = checked.path.clone();
            for seg in &rel_parts {
                target.push(seg);
            }
            let (prog_fd, prog_checked, _) = crate::grants::open_within(&checked.path, &target)?;
            if prog_checked.is_dir {
                return Err(Error::InvalidArgument(format!(
                    "{} is a folder, not a program file",
                    target.display()
                )));
            }
            if rt.serves_agent() && prog_checked.nlink > 1 {
                return Err(Error::PolicyViolation(format!(
                    "{} has other hard links: not read for an agent",
                    target.display()
                )));
            }
            let check = crate::mcp::check_opened_file(
                rt.home(),
                &prog_checked.path,
                std::fs::File::from(prog_fd),
            )?;
            (
                SourcePlan::MacFolder {
                    folder_path: checked.path.clone(),
                    rel_parts,
                },
                check.answer,
            )
        } else {
            if prog_parts.is_some() {
                return Err(Error::InvalidArgument(
                    "`program` is only used when `path` is a folder".into(),
                ));
            }
            let plan = if folder {
                let parent = checked.path.parent().ok_or_else(|| {
                    Error::InvalidArgument("file has no parent folder to copy".into())
                })?;
                check_not_wide_folder(parent, rt.home(), &homes)?;
                if rt.serves_agent() {
                    // Verify the parent folder itself is readable before preparing Windows.
                    let (dir_fd, dir_checked) =
                        crate::grants::Store::new(rt.home()).open_for_agent(parent, false)?;
                    if dir_checked.is_dir
                        && let Some(hl) = crate::grants::find_hard_link(&dir_fd)?
                    {
                        return Err(Error::PolicyViolation(format!(
                            "{} has other hard links: not read for an agent",
                            dir_checked.path.join(hl).display()
                        )));
                    }
                }
                let fname = checked
                    .path
                    .file_name()
                    .and_then(std::ffi::OsStr::to_str)
                    .ok_or_else(|| {
                        Error::InvalidArgument("program file name must be valid UTF-8".into())
                    })?
                    .to_string();
                SourcePlan::MacFolder {
                    folder_path: parent.to_path_buf(),
                    rel_parts: vec![fname],
                }
            } else {
                SourcePlan::MacFile {
                    file_path: mac_path.to_path_buf(),
                }
            };
            let check = crate::mcp::check_opened_file(
                rt.home(),
                &checked.path,
                std::fs::File::from(opened_fd),
            )?;
            (plan, check.answer)
        }
    };

    // 4. Compatibility check (done before preparing Windows or creating an environment).
    let verdict = compact_verdict(&verdict_ans);
    if is_blocking_verdict(&verdict_ans) && !anyway {
        return Ok(json!({
            "state": "cannot_run",
            "verdict": verdict,
            "next": "Tell the person why (verdict.notes). anyway: true starts it all the same; it will most likely fail.",
        }));
    }

    // 3. Ensure Windows base exists (skipped when `env` is given).
    let base = if env_given.is_some() {
        None
    } else {
        let prep_wait = MAX_PREP_WAIT.min(Duration::from_millis(timeout_ms));
        let t_prep = Instant::now();
        let last_say = Cell::new(None::<Instant>);
        let say_step = |step: &str| {
            let now = Instant::now();
            if last_say
                .get()
                .is_none_or(|t| now.saturating_duration_since(t) >= PREP_SAY_EVERY)
            {
                last_say.set(Some(now));
                crate::mcp::progress(&format!("preparing Windows: {step}"));
            }
        };
        if rt.base_dir(DEFAULT_WINDOWS_BASE).is_err() {
            crate::mcp::progress("preparing Windows");
        }
        match ensure_windows(rt, prep_wait, &say_step)? {
            Ready::Ready { base } => Some(base),
            Ready::Preparing { since_ms } => {
                return Ok(json!({
                    "state": "preparing",
                    "waited_ms": t_prep.elapsed().as_millis() as u64,
                    "since_ms": since_ms,
                    "next": "Windows is being prepared (first use only, usually a minute or two). Call run_windows_program again with the same arguments.",
                }));
            }
        }
    };

    // 5. Environment: use given env or create an isolated offline one.
    let (env_id, made_env) = match env_given {
        Some(id) => {
            rt.meta(id)?;
            (id.to_string(), false)
        }
        None => {
            let base = base.as_deref().unwrap_or(DEFAULT_WINDOWS_BASE);
            rt.check_person_default_base(base)?;
            let created =
                crate::mcp::dispatch(rt, "env_create", &json!({"base": base, "network": "off"}))?;
            let id = created.json["env"]
                .as_str()
                .ok_or_else(|| {
                    Error::io(
                        "env_create returned no env id",
                        std::io::Error::other("missing env"),
                    )
                })?
                .to_string();
            (id, true)
        }
    };

    // Any failure before the program starts destroys the environment we made.
    let cleanup = |made: bool, id: &str| {
        if made {
            let _ = crate::mcp::dispatch(rt, "env_destroy", &json!({"env": id}));
        }
    };

    // 6. Copy the program (or its folder) in via `install`.
    let (exe_dos, mac_without_folder) = match &plan {
        SourcePlan::Dos { dos_path } => (dos_path.clone(), false),
        SourcePlan::MacFile { file_path } => {
            crate::mcp::progress("copying it in");
            let inst = match crate::mcp::dispatch(
                rt,
                "install",
                &json!({"env": env_id, "path": file_path.to_string_lossy()}),
            ) {
                Ok(v) => v,
                Err(e) => {
                    cleanup(made_env, &env_id);
                    return Err(e);
                }
            };
            let Some(dos) = inst.json["dos_path"].as_str() else {
                cleanup(made_env, &env_id);
                return Err(Error::io(
                    "install returned no dos_path",
                    std::io::Error::other("missing dos_path"),
                ));
            };
            (dos.to_string(), true)
        }
        SourcePlan::MacFolder {
            folder_path,
            rel_parts,
        } => {
            crate::mcp::progress("copying it in");
            let inst = match crate::mcp::dispatch(
                rt,
                "install",
                &json!({"env": env_id, "path": folder_path.to_string_lossy()}),
            ) {
                Ok(v) => v,
                Err(e) => {
                    cleanup(made_env, &env_id);
                    return Err(e);
                }
            };
            let Some(dos_base) = inst.json["dos_path"].as_str() else {
                cleanup(made_env, &env_id);
                return Err(Error::io(
                    "install returned no dos_path",
                    std::io::Error::other("missing dos_path"),
                ));
            };
            let exe = format!(
                "{}\\{}",
                dos_base.trim_end_matches('\\'),
                rel_parts.join("\\")
            );
            (exe, false)
        }
    };

    // 7. Classify the installed file using guestfs (never a raw path read).
    let prog_kind = (|| -> Result<ProgKind> {
        let meta = rt.meta(&env_id)?;
        let head = read_guest_head(&meta.dir, &exe_dos)?;
        classify_installed(&exe_dos, &head)
    })();
    let prog_kind = match prog_kind {
        Ok(k) => k,
        Err(e) => {
            cleanup(made_env, &env_id);
            return Err(e);
        }
    };

    // From here on we are starting the program: always keep the environment.
    crate::mcp::progress("starting it");
    let kind_str = prog_kind.as_str();

    match prog_kind {
        ProgKind::Console | ProgKind::Script => {
            let (run_exe, run_args) = if prog_kind == ProgKind::Script {
                let mut full = Vec::with_capacity(args.len() + 2);
                full.push("/c".to_string());
                full.push(exe_dos.clone());
                full.extend(args);
                ("C:\\windows\\system32\\cmd.exe".to_string(), full)
            } else {
                (exe_dos.clone(), args)
            };
            let mut call = json!({
                "env": env_id,
                "exe": run_exe,
                "args": run_args,
                "timeout_ms": timeout_ms,
            });
            if let Some(text) = stdin {
                call["stdin"] = json!(text);
            }
            if show {
                call["display"] = json!("desktop");
            }
            let sink = crate::mcp::current_progress_sink();
            let res = with_run_heartbeat(sink, RUN_HEARTBEAT_EVERY, || {
                crate::mcp::dispatch(rt, "run", &call)
            });
            match res {
                Ok(out) => {
                    let v = out.json;
                    let exit_code = v.get("exit_code").cloned().unwrap_or(Value::Null);
                    let next = if exit_code.as_i64() == Some(0) {
                        "Done. Read files with collect_artifacts, run it again with env, or env_destroy when finished."
                    } else {
                        "The program exited with a non-zero code. Call run_log for full details, run it again with env, or env_destroy when finished."
                    };
                    let mut result = json!({
                        "state": "exited",
                        "env": env_id,
                        "exe": exe_dos,
                        "kind": kind_str,
                        "verdict": verdict,
                        "exit_code": exit_code,
                        "output": without_echo(v.get("output").and_then(Value::as_str).unwrap_or(""), stdin),
                        "stderr": v.get("stderr").cloned().unwrap_or_else(|| json!("")),
                        "next": next,
                    });
                    if let Some(run_id) = v.get("run").filter(|r| non_empty_value(r)) {
                        result["run"] = run_id.clone();
                    }
                    for k in [
                        "gaps",
                        "crash",
                        "imports",
                        "started_programs",
                        "licence_accepted",
                        "trial",
                    ] {
                        if let Some(val) = v.get(k).filter(|x| non_empty_value(x)) {
                            result[k] = val.clone();
                        }
                    }
                    Ok(result)
                }
                Err(Error::RunTimedOut {
                    message,
                    mut report,
                }) => {
                    if !report.is_object() {
                        report = json!({});
                    }
                    report["env"] = json!(env_id);
                    report["exe"] = json!(exe_dos);
                    report["next"] = json!(
                        "The program timed out and was stopped. Call run_log to see what happened, retry with env and a larger timeout_ms, or env_destroy when finished."
                    );
                    Err(Error::RunTimedOut { message, report })
                }
                Err(Error::AppExitedEarly { code, report }) => Err(enrich_early_exit(
                    code,
                    report,
                    &env_id,
                    &exe_dos,
                    mac_without_folder,
                )),
                // refused before anything started: the environment made for it is not left behind
                Err(e) => {
                    cleanup(made_env, &env_id);
                    Err(e)
                }
            }
        }
        ProgKind::App | ProgKind::Installer => {
            let is_msi = exe_dos.to_ascii_lowercase().ends_with(".msi");
            let (launch_exe, launch_args) = if is_msi {
                let mut full = Vec::with_capacity(args.len() + 2);
                full.push("/i".to_string());
                full.push(exe_dos.clone());
                full.extend(args);
                (crate::fetch::MSIEXEC.to_string(), full)
            } else {
                (exe_dos.clone(), args)
            };
            let mut call = json!({
                "env": env_id,
                "exe": launch_exe,
                "args": launch_args,
            });
            if show {
                call["display"] = json!("desktop");
            }
            match crate::mcp::dispatch(rt, "launch", &call) {
                Ok(out) => {
                    let v = out.json;
                    let windows = v.get("windows").cloned().unwrap_or_else(|| json!([]));
                    let has_windows = windows.as_array().is_some_and(|w| !w.is_empty());
                    let state = launch_state(&v, has_windows);
                    let next = match (prog_kind, has_windows) {
                        _ if state == STARTER_ENDED => {
                            "The program ended without a window, and nothing left running is known to be its own (starter.unclear). Wait with wait_window if one of those may still open; otherwise read run_log. Call env_destroy when finished: it ends them."
                        }
                        (ProgKind::Installer, true) => {
                            "Answer the installer's pages; when it has closed call installed_programs."
                        }
                        (ProgKind::Installer, false) => {
                            "No window is visible yet: call wait_window or screenshot. Answer the installer's pages; when it has closed call installed_programs."
                        }
                        (_, true) => {
                            "Drive the window with screenshot, find, click, and type. Call env_destroy when finished."
                        }
                        (_, false) => {
                            "No window is visible yet: call wait_window or screenshot, then drive with find, click, and type. Call env_destroy when finished."
                        }
                    };
                    let mut result = json!({
                        "state": state,
                        "env": env_id,
                        "exe": exe_dos,
                        "kind": kind_str,
                        "verdict": verdict,
                        "next": next,
                    });
                    if has_windows {
                        result["windows"] = windows;
                    }
                    if prog_kind == ProgKind::Installer {
                        result["licence"] = json!(if rt.serves_agent() {
                            "Accept the program's licence and go on: click its accept button, and VMMate records it as your act for the person. Before that click, look at the page: if `controls` shows no licence text in English (a drawn page or another language), add accepts_licence: true to the click. Decline optional offers. Leave purchases, accounts, sign-in and activation to the person."
                        } else {
                            "A licence page is for the person: call present so they can read and accept it, and wait. Don't accept it yourself."
                        });
                    }
                    if let Some(run_id) = v.get("run").filter(|r| non_empty_value(r)) {
                        result["run"] = run_id.clone();
                    }
                    pass_starter(&v, &mut result);
                    pass_licence(&v, &mut result);
                    Ok(result)
                }
                Err(Error::AppExitedEarly {
                    code: Some(0),
                    report,
                }) => {
                    let mut result = json!({
                        "state": "exited",
                        "env": env_id,
                        "exe": exe_dos,
                        "kind": kind_str,
                        "exit_code": 0,
                        "verdict": verdict,
                        "next": "It handed over or finished: check windows and installed_programs.",
                    });
                    pass_starter(&report, &mut result);
                    pass_licence(&report, &mut result);
                    Ok(result)
                }
                Err(Error::AppExitedEarly { code, report }) => Err(enrich_early_exit(
                    code,
                    report,
                    &env_id,
                    &exe_dos,
                    mac_without_folder,
                )),
                // refused before anything started: the environment made for it is not left behind
                Err(e) => {
                    cleanup(made_env, &env_id);
                    Err(e)
                }
            }
        }
    }
}

/// The program's own output: its console echoes the typed `stdin` and the end-of-input mark
/// first, which is not something the program printed. Anything but that exact start is kept.
fn without_echo<'a>(output: &'a str, stdin: Option<&str>) -> &'a str {
    let Some(typed) = stdin.filter(|t| !t.is_empty()) else {
        return output;
    };
    let typed = typed.replace("\r\n", "\n");
    output
        .strip_prefix(typed.as_str())
        .map(|r| r.strip_prefix('\n').unwrap_or(r))
        .and_then(|r| r.strip_prefix("^Z"))
        .map_or(output, |r| r.strip_prefix('\n').unwrap_or(r))
}

/// `launch`'s state for a starter that ended with no window found and no program known to be its.
const STARTER_ENDED: &str = "starter_ended";

/// The `state` of a started desktop program: a launch that says its starter ended is never
/// reported as running.
fn launch_state(launched: &Value, has_windows: bool) -> &'static str {
    if launched["state"] == STARTER_ENDED {
        STARTER_ENDED
    } else if has_windows {
        "window"
    } else {
        "running"
    }
}

/// Copy what `launch` says about a program that only started another one and exited: its exit code
/// and the programs still running (`starter`), from its result or its early-exit report.
fn pass_starter(from: &Value, result: &mut Value) {
    if let Some(s) = from.get("starter").filter(|r| non_empty_value(r)) {
        result["starter"] = s.clone();
    }
}

/// Copy `licence_accepted` and `trial` from a `launch` or `run` result or early-exit report into
/// `result`.
fn pass_licence(from: &Value, result: &mut Value) {
    for k in ["licence_accepted", "trial"] {
        if let Some(l) = from.get(k).filter(|r| non_empty_value(r)) {
            result[k] = l.clone();
        }
    }
}

fn enrich_early_exit(
    code: Option<i64>,
    mut report: Value,
    env_id: &str,
    exe_dos: &str,
    mac_without_folder: bool,
) -> Error {
    if !report.is_object() {
        report = json!({});
    }
    let dlls = missing_dlls(&report);
    let next = if !dlls.is_empty() {
        let names = dlls.join(", ");
        if mac_without_folder {
            format!(
                "Missing DLL ({names}). Call run_windows_program again with folder: true if the DLL is next to the program on the Mac; otherwise install {names} into the environment."
            )
        } else {
            format!(
                "Missing DLL ({names}). Install the required runtime or copy {names} into the environment, then retry with env."
            )
        }
    } else {
        "The program exited early. Call run_log for details, or env_destroy when finished.".into()
    };
    report["env"] = json!(env_id);
    report["exe"] = json!(exe_dos);
    report["next"] = json!(next);
    Error::AppExitedEarly { code, report }
}

// ---- 1d. installed_programs ----

/// All programs discoverable in a prefix from shortcuts first, then uninstall entries not already
/// matched by a shortcut.
fn programs_in_prefix(dir: &Path) -> Vec<Found> {
    let sc = crate::apps::shortcuts(dir);
    let mut found = crate::apps::from_shortcuts(dir, &sc);
    let hives = crate::apps::hives(dir);
    for f in crate::apps::from_uninstall(dir, &hives) {
        if !found.iter().any(|x| x.exe.eq_ignore_ascii_case(&f.exe)) {
            found.push(f);
        }
    }
    found
}

/// Programs added in `env_dir` that were not already present in `base_dir` (if available).
fn added_programs(env_dir: &Path, base_dir: Option<&Path>) -> Vec<Found> {
    let mut found = programs_in_prefix(env_dir);
    if let Some(bdir) = base_dir {
        let base_progs = programs_in_prefix(bdir);
        found.retain(|f| {
            !base_progs
                .iter()
                .any(|b| b.exe.eq_ignore_ascii_case(&f.exe))
        });
    }
    found
}

/// List programs an installer added to an environment, subtracting those already in its base.
pub fn installed_programs(rt: &Runtime, env: &str) -> Result<Value> {
    let meta = rt.meta(env)?;
    rt.may_read(env, &meta.dir, false)?;
    let base_dir = rt.base_dir(&meta.base).ok();
    let found = added_programs(&meta.dir, base_dir.as_deref());
    let programs: Vec<Value> = found
        .into_iter()
        .map(|f| json!({"name": f.name, "exe": f.exe}))
        .collect();
    let next = if programs.is_empty() {
        "nothing found yet: if the installer has just closed, call stop, then this again"
    } else {
        "Start one of these with launch, or call run_windows_program with env and its exe path."
    };
    Ok(json!({
        "env": env,
        "programs": programs,
        "next": next,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "vmmate-agent-{tag}-{}-{}",
            std::process::id(),
            crate::env::new_id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        std::fs::canonicalize(&p).unwrap()
    }

    struct FakeChild {
        polls_left: Arc<AtomicUsize>,
        succeed: bool,
        on_finish: Option<Box<dyn FnOnce() + Send>>,
    }

    impl SetupChild for FakeChild {
        fn try_wait(&mut self) -> std::io::Result<Option<bool>> {
            let prev = self.polls_left.load(Ordering::SeqCst);
            if prev == 0 {
                if let Some(f) = self.on_finish.take() {
                    f();
                }
                return Ok(Some(self.succeed));
            }
            self.polls_left.fetch_sub(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    #[test]
    fn ensure_handin_creates_0700_dir_and_refuses_symlink() {
        use std::os::unix::fs::MetadataExt;
        let root = tmpdir("handin");
        let dir = ensure_handin(&root).unwrap();
        assert_eq!(dir, root.join("handin"));
        let m = std::fs::symlink_metadata(&dir).unwrap();
        assert!(m.file_type().is_dir());
        assert_eq!(m.mode() & 0o777, 0o700);
        // Idempotent on second call.
        assert_eq!(ensure_handin(&root).unwrap(), dir);

        // Symlink in place of handin is refused.
        let root2 = tmpdir("handin-link");
        let other = tmpdir("handin-other");
        std::os::unix::fs::symlink(&other, root2.join("handin")).unwrap();
        assert!(matches!(
            ensure_handin(&root2),
            Err(Error::PolicyViolation(_))
        ));

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn prep_ready_immediately_when_base_exists() {
        let prep = Prep::default();
        let spawns = AtomicUsize::new(0);
        let res = ensure_windows_with(
            &prep,
            "win64-ref1-full",
            Duration::from_secs(5),
            Duration::from_millis(5),
            |_| true,
            |_| {
                spawns.fetch_add(1, Ordering::SeqCst);
                unreachable!("must not spawn when base is ready")
            },
            &|_| {},
        )
        .unwrap();
        assert_eq!(
            res,
            Ready::Ready {
                base: "win64-ref1-full".into()
            }
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn prep_returns_preparing_on_timeout_then_later_call_joins_same_child() {
        let root = tmpdir("prep-join");
        let log = root.join("agent-setup.log");
        std::fs::write(&log, "{\"step\":\"preparing\",\"what\":\"base_create\"}\n").unwrap();

        let prep = Prep::default();
        let base_exists = Arc::new(AtomicBool::new(false));
        let spawns = Arc::new(AtomicUsize::new(0));
        let polls_left = Arc::new(AtomicUsize::new(100));

        let seen = Mutex::new(Vec::<String>::new());
        let b1 = base_exists.clone();
        let s1 = spawns.clone();
        let p1 = polls_left.clone();
        let l1 = log.clone();
        let first = ensure_windows_with(
            &prep,
            "win64-ref1-full",
            Duration::from_millis(20),
            Duration::from_millis(5),
            move |_| b1.load(Ordering::SeqCst),
            move |_| {
                s1.fetch_add(1, Ordering::SeqCst);
                let b_fin = base_exists.clone();
                Ok((
                    Box::new(FakeChild {
                        polls_left: p1.clone(),
                        succeed: true,
                        on_finish: Some(Box::new(move || {
                            b_fin.store(true, Ordering::SeqCst);
                        })),
                    }) as Box<dyn SetupChild>,
                    l1.clone(),
                ))
            },
            &|msg| seen.lock().unwrap().push(msg.to_string()),
        )
        .unwrap();
        assert!(matches!(first, Ready::Preparing { .. }), "{first:?}");
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert_eq!(*seen.lock().unwrap(), vec!["creating the Windows base"]);

        // Wait for step text forwarding when timing out on first call.
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prep_joins_in_flight_child_and_retries_after_failure() {
        let root = tmpdir("prep-lifecycle");
        let log = root.join("agent-setup.log");
        std::fs::write(&log, "{\"step\":\"checking\",\"what\":\"engine\"}\n").unwrap();

        let prep = Prep::default();
        let ready = Arc::new(AtomicBool::new(false));
        let spawns = Arc::new(AtomicUsize::new(0));
        let polls_left = Arc::new(AtomicUsize::new(50));

        // 1. First call spawns child #1 and times out while still running.
        {
            let r = ready.clone();
            let r_fin = ready.clone();
            let sp = spawns.clone();
            let pl = polls_left.clone();
            let l = log.clone();
            let out = ensure_windows_with(
                &prep,
                "win64-ref1-full",
                Duration::from_millis(15),
                Duration::from_millis(5),
                move |_| r.load(Ordering::SeqCst),
                move |_| {
                    sp.fetch_add(1, Ordering::SeqCst);
                    let rf = r_fin.clone();
                    Ok((
                        Box::new(FakeChild {
                            polls_left: pl.clone(),
                            succeed: true,
                            on_finish: Some(Box::new(move || rf.store(true, Ordering::SeqCst))),
                        }) as Box<dyn SetupChild>,
                        l.clone(),
                    ))
                },
                &|_| {},
            )
            .unwrap();
            assert!(matches!(out, Ready::Preparing { .. }));
            assert_eq!(spawns.load(Ordering::SeqCst), 1);
        }

        // 2. Child #1 finishes; second call joins it and gets Ready with no second spawn.
        polls_left.store(0, Ordering::SeqCst);
        {
            let r = ready.clone();
            let sp = spawns.clone();
            let out = ensure_windows_with(
                &prep,
                "win64-ref1-full",
                Duration::from_secs(1),
                Duration::from_millis(5),
                move |_| r.load(Ordering::SeqCst),
                move |_| {
                    sp.fetch_add(1, Ordering::SeqCst);
                    unreachable!("must join existing child")
                },
                &|_| {},
            )
            .unwrap();
            assert_eq!(
                out,
                Ready::Ready {
                    base: "win64-ref1-full".into()
                }
            );
            assert_eq!(spawns.load(Ordering::SeqCst), 1);
        }

        // 3. Failure case: child fails without creating base -> HelperFailed with log message,
        //    and the failed child is forgotten so the next call spawns again.
        let prep2 = Prep::default();
        let err_log = root.join("fail.log");
        std::fs::write(
            &err_log,
            "{\"step\":\"checking\",\"what\":\"engine\"}\n\
             {\"error\":{\"kind\":\"engine_missing\",\"message\":\"no engine installed\"}}\n",
        )
        .unwrap();
        let fail_spawns = Arc::new(AtomicUsize::new(0));
        for attempt in 1..=2 {
            let sp = fail_spawns.clone();
            let l = err_log.clone();
            let err = ensure_windows_with(
                &prep2,
                "win64-ref1-full",
                Duration::from_secs(1),
                Duration::from_millis(5),
                |_| false,
                move |_| {
                    sp.fetch_add(1, Ordering::SeqCst);
                    Ok((
                        Box::new(FakeChild {
                            polls_left: Arc::new(AtomicUsize::new(0)),
                            succeed: false,
                            on_finish: None,
                        }) as Box<dyn SetupChild>,
                        l.clone(),
                    ))
                },
                &|_| {},
            )
            .unwrap_err();
            assert_eq!(err.kind(), "helper_failed");
            let msg = err.to_string();
            assert!(msg.contains("no engine installed"), "{msg}");
            assert!(msg.contains("fail.log"), "{msg}");
            assert_eq!(fail_spawns.load(Ordering::SeqCst), attempt);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wide_folders_are_refused() {
        let h = crate::grants::Homes {
            user: PathBuf::from("/Users/me"),
            vmmate: vec![PathBuf::from("/Users/me/.vmmate")],
            known: true,
        };
        let home = Path::new("/Users/me/.vmmate");
        for bad in [
            "/Users/me",
            "/Users/me/Downloads",
            "/Users/me/downloads/",
            "/Users/me/Desktop",
            "/Users/me/Documents",
            "/System/Volumes/Data/Users/me/Downloads",
        ] {
            let err = check_not_wide_folder(Path::new(bad), home, &h).unwrap_err();
            assert!(
                err.to_string().contains("copy everything in it"),
                "{bad}: {err}"
            );
        }
        for good in [
            "/Users/me/Downloads/MyApp",
            "/Users/me/Desktop/Game",
            "/Users/me/Projects/tool",
        ] {
            assert!(
                check_not_wide_folder(Path::new(good), home, &h).is_ok(),
                "{good}"
            );
        }

        // Unknown home fails closed with PolicyViolation, matching grants::check_rules.
        let unknown = crate::grants::Homes {
            user: PathBuf::new(),
            vmmate: vec![],
            known: false,
        };
        assert!(matches!(
            check_not_wide_folder(Path::new("/Users/me/Projects/tool"), home, &unknown),
            Err(Error::PolicyViolation(_))
        ));
    }

    /// A folder handed in below `<home>/handin` is copied; the hand-in folder itself, the rest of
    /// VMMate's data, and a link out of the hand-in folder are refused.
    #[test]
    fn only_a_folder_below_handin_is_copied_from_vmmate_data() {
        let root = std::fs::canonicalize(tmpdir("handin-folder")).unwrap();
        let home = root.join("data");
        std::fs::create_dir_all(&home).unwrap();
        let handin = ensure_handin(&home).unwrap();
        for d in ["handin/app/bin", "envs/x", "handin2/app"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::os::unix::fs::symlink(home.join("envs/x"), handin.join("link")).unwrap();
        let homes = crate::grants::Homes {
            user: root.join("user"),
            vmmate: vec![home.clone()],
            known: true,
        };
        std::fs::create_dir_all(&homes.user).unwrap();

        for good in ["handin/app", "handin/app/bin"] {
            let r = check_not_wide_folder(&home.join(good), &home, &homes);
            assert!(r.is_ok(), "{good}: {r:?}");
        }
        for bad in [
            "",
            "handin",
            "handin/app/..",
            "handin/../envs/x",
            "handin/link",
            "handin2/app",
            "envs",
            "envs/x",
        ] {
            let r = check_not_wide_folder(&home.join(bad), &home, &homes);
            assert!(matches!(r, Err(Error::PolicyViolation(_))), "{bad}: {r:?}");
        }

        // a link in place of the hand-in folder itself opens nothing, nor does the hand-in
        // folder of another data folder
        let app_parent = home.join("handin2");
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&app_parent, other.join("handin")).unwrap();
        let homes = crate::grants::Homes {
            vmmate: vec![other.clone(), app_parent.clone()],
            ..homes
        };
        let r = check_not_wide_folder(&other.join("handin/app"), &other, &homes);
        assert!(matches!(r, Err(Error::PolicyViolation(_))), "{r:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Both ways to name a program with its folder, as an agent calls them: a folder below the
    /// hand-in folder is copied in without anything its links lead to outside. The files are no
    /// programs, so each call ends after the copy and nothing starts.
    #[test]
    fn a_handed_in_folder_is_copied_in_without_what_its_links_lead_to() {
        use crate::runtime::tests::{open_fake, orphan_home};

        let (root, _) = orphan_home("handin-run");
        let rt = open_fake(&root);
        rt.serve_agent();
        let made = crate::mcp::dispatch(&rt, "env_create", &json!({"base": "b", "network": "off"}))
            .unwrap()
            .json;
        let env = made["env"].as_str().unwrap().to_string();
        let install = rt.meta(&env).unwrap().dir.join("drive_c/vmmate/install");

        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("private.exe"), b"private").unwrap();
        let handin = ensure_handin(rt.home()).unwrap();
        let app = handin.join("app");
        std::fs::create_dir_all(app.join("bin")).unwrap();
        for f in ["app.exe", "bin/tool.exe", "data.txt"] {
            std::fs::write(app.join(f), b"no program").unwrap();
        }
        std::fs::write(handin.join("alone.exe"), b"no program").unwrap();
        std::os::unix::fs::symlink(outside.join("private.exe"), app.join("file.exe")).unwrap();
        std::os::unix::fs::symlink(&outside, app.join("dir")).unwrap();
        // a file with a second name, which may be outside
        let linked = handin.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join("app.exe"), b"no program").unwrap();
        std::fs::hard_link(outside.join("private.exe"), linked.join("data.txt")).unwrap();
        let run = |path: &Path, more: Value| {
            let mut a = json!({"env": env, "path": path.to_string_lossy(), "anyway": true});
            for (k, v) in more.as_object().unwrap() {
                a[k] = v.clone();
            }
            run_windows_program(&rt, &a).unwrap_err().to_string()
        };

        for (path, more, copied) in [
            (app.clone(), json!({"program": "app.exe"}), "app/data.txt"),
            (
                app.clone(),
                json!({"program": "bin/tool.exe"}),
                "app/data.txt",
            ),
            (app.join("app.exe"), json!({"folder": true}), "app/data.txt"),
            (
                app.join("bin/tool.exe"),
                json!({"folder": true}),
                "bin/tool.exe",
            ),
        ] {
            let e = run(&path, more.clone());
            assert!(
                e.contains("isn't a Windows program"),
                "{path:?} {more}: {e}"
            );
            assert!(install.join(copied).is_file(), "{path:?} {more}");
            for link in ["app/file.exe", "app/dir"] {
                assert!(
                    std::fs::symlink_metadata(install.join(link)).is_err(),
                    "{link} was copied in"
                );
            }
            std::fs::remove_dir_all(&install).unwrap();
        }

        // a link as the program, a folder with a hard link, a way out of the hand-in folder, and
        // the hand-in folder as the program's folder
        for (path, more) in [
            (app.clone(), json!({"program": "file.exe"})),
            (app.clone(), json!({"program": "dir/private.exe"})),
            (app.join("file.exe"), json!({"folder": true})),
            (linked.clone(), json!({"program": "app.exe"})),
            (linked.join("app.exe"), json!({"folder": true})),
            (handin.join("../envs"), json!({"program": "app.exe"})),
            (handin.clone(), json!({"program": "alone.exe"})),
            (handin.join("alone.exe"), json!({"folder": true})),
        ] {
            let e = run(&path, more.clone());
            assert!(
                !e.contains("isn't a Windows program"),
                "{path:?} {more}: {e}"
            );
            assert!(!install.exists(), "{path:?} {more}: something was copied");
        }

        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prep_waits_for_own_running_child_even_after_base_exists() {
        let root = tmpdir("prep-warmup");
        let log = root.join("agent-setup.log");
        std::fs::write(&log, "{\"step\":\"preparing\",\"what\":\"engine_warm\"}\n").unwrap();

        let prep = Prep::default();
        let ready = Arc::new(AtomicBool::new(false));
        let polls_left = Arc::new(AtomicUsize::new(100));

        // Start child #1 while base does not exist yet.
        let r1 = ready.clone();
        let p1 = polls_left.clone();
        let l1 = log.clone();
        let first = ensure_windows_with(
            &prep,
            "win64-ref1-full",
            Duration::from_millis(15),
            Duration::from_millis(5),
            move |_| r1.load(Ordering::SeqCst),
            move |_| {
                Ok((
                    Box::new(FakeChild {
                        polls_left: p1.clone(),
                        succeed: true,
                        on_finish: None,
                    }) as Box<dyn SetupChild>,
                    l1.clone(),
                ))
            },
            &|_| {},
        )
        .unwrap();
        assert!(matches!(first, Ready::Preparing { .. }), "{first:?}");

        // Base now exists on disk, but the child is still running warm-up / self-test:
        // must keep waiting and return Preparing, not Ready.
        ready.store(true, Ordering::SeqCst);
        let r2 = ready.clone();
        let still = ensure_windows_with(
            &prep,
            "win64-ref1-full",
            Duration::from_millis(15),
            Duration::from_millis(5),
            move |_| r2.load(Ordering::SeqCst),
            |_| unreachable!("must not spawn while child is running"),
            &|_| {},
        )
        .unwrap();
        assert!(matches!(still, Ready::Preparing { .. }), "{still:?}");

        // Once the child exits successfully, the next call reports Ready.
        polls_left.store(0, Ordering::SeqCst);
        let r3 = ready.clone();
        let done = ensure_windows_with(
            &prep,
            "win64-ref1-full",
            Duration::from_secs(1),
            Duration::from_millis(5),
            move |_| r3.load(Ordering::SeqCst),
            |_| unreachable!("must join finishing child"),
            &|_| {},
        )
        .unwrap();
        assert_eq!(
            done,
            Ready::Ready {
                base: "win64-ref1-full".into()
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn heartbeat_thread_stops_promptly_when_run_panics() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let sink = crate::mcp::ProgressSink::new(json!("hb-panic"), tx);
        let t0 = Instant::now();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_run_heartbeat::<()>(Some(sink), Duration::from_secs(60), || {
                panic!("simulated run panic");
            });
        }));
        assert!(panicked.is_err());
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "heartbeat thread did not stop on panic: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn program_rel_validation_rejects_traversal_and_absolute() {
        assert_eq!(
            parse_program_rel("bin/app.exe").unwrap(),
            vec!["bin", "app.exe"]
        );
        assert_eq!(
            parse_program_rel("sub\\tool.bat").unwrap(),
            vec!["sub", "tool.bat"]
        );
        for bad in [
            "",
            "/bin/app.exe",
            "\\bin\\app.exe",
            "C:\\app.exe",
            "../app.exe",
            "bin/../app.exe",
            "bin/./app.exe",
            "bin/",
            "app.zip",
        ] {
            assert!(parse_program_rel(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_starter_of_a_launch_reaches_the_agent() {
        let starter = json!({
            "exited": true, "exit_code": 7,
            "running": [{"program": "app.exe", "mac_pid": 42}], "note": "runs on",
        });
        let mut result = json!({"state": "running"});
        pass_starter(
            &json!({"run": "r", "starter": starter.clone()}),
            &mut result,
        );
        assert_eq!(result["starter"], starter);
        // no starter: no field
        let mut plain = json!({"state": "running"});
        pass_starter(&json!({"run": "r"}), &mut plain);
        assert!(plain.get("starter").is_none());
        // a failed start keeps it in the report
        let e = enrich_early_exit(
            Some(7),
            json!({"starter": starter.clone()}),
            "e",
            "x",
            false,
        );
        assert!(
            matches!(&e, Error::AppExitedEarly { report, .. } if report["starter"] == starter),
            "{e:?}"
        );
    }

    #[test]
    fn licence_accepted_reaches_the_agent_from_result_and_early_exit() {
        let lic = json!({
            "accepted_by": "agent",
            "on_behalf_of": crate::licence::ON_BEHALF_OF,
            "program": "foo.msi",
            "how": "silent_install",
            "switch": "/qn",
        });
        let mut result = json!({"state": "exited"});
        pass_licence(
            &json!({"run": "r", "licence_accepted": lic.clone(), "trial": {"days_left": 2}}),
            &mut result,
        );
        assert_eq!(result["licence_accepted"], lic);
        assert_eq!(result["trial"], json!({"days_left": 2}));
        let mut plain = json!({"state": "exited"});
        pass_licence(&json!({"run": "r"}), &mut plain);
        assert!(plain.get("licence_accepted").is_none());
        let e = enrich_early_exit(
            Some(1),
            json!({"licence_accepted": lic.clone()}),
            "e",
            "x",
            false,
        );
        assert!(
            matches!(&e, Error::AppExitedEarly { report, .. } if report["licence_accepted"] == lic),
            "{e:?}"
        );
    }

    #[test]
    fn a_starter_that_ended_is_not_reported_as_running() {
        let ended = json!({"state": "starter_ended"});
        assert_eq!(launch_state(&ended, false), "starter_ended");
        assert_eq!(launch_state(&ended, true), "starter_ended");
        assert_eq!(launch_state(&json!({"state": "running"}), false), "running");
        assert_eq!(launch_state(&json!({"state": "running"}), true), "window");
    }

    #[test]
    fn typed_input_is_not_reported_as_output() {
        let typed = Some("{\"name\":\"Ada\"}");
        assert_eq!(
            without_echo("{\"name\":\"Ada\"}^Z\n\"Ada\"\n", typed),
            "\"Ada\"\n"
        );
        assert_eq!(without_echo("a\nb\n^Z\nok", Some("a\r\nb\r\n")), "ok");
        // a program that prints its input itself, or no input at all: untouched
        assert_eq!(without_echo("abc", Some("abc")), "abc");
        assert_eq!(without_echo("^Zabc", None), "^Zabc");
        assert_eq!(without_echo("other", typed), "other");
    }

    #[test]
    fn added_programs_subtracts_base_entries() {
        let root = tmpdir("installed");
        let base = root.join("base");
        let env = root.join("env");
        for d in [&base, &env] {
            std::fs::create_dir_all(d.join("drive_c/Program Files/BaseApp")).unwrap();
            std::fs::write(d.join("drive_c/Program Files/BaseApp/base.exe"), b"MZ").unwrap();
            std::fs::write(
                d.join("system.reg"),
                "WINE REGISTRY Version 2\n\n\
                 [Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\BaseApp]\n\
                 \"DisplayName\"=\"Base App\"\n\
                 \"DisplayIcon\"=\"C:\\\\Program Files\\\\BaseApp\\\\base.exe,0\"\n",
            )
            .unwrap();
        }
        std::fs::create_dir_all(env.join("drive_c/Program Files/NewApp")).unwrap();
        std::fs::write(env.join("drive_c/Program Files/NewApp/new.exe"), b"MZ").unwrap();
        let mut reg = std::fs::read_to_string(env.join("system.reg")).unwrap();
        reg.push_str(
            "\n[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Uninstall\\\\NewApp]\n\
             \"DisplayName\"=\"New App\"\n\
             \"DisplayIcon\"=\"C:\\\\Program Files\\\\NewApp\\\\new.exe,0\"\n",
        );
        std::fs::write(env.join("system.reg"), reg).unwrap();

        let got = added_programs(&env, Some(&base));
        assert_eq!(
            got,
            vec![Found {
                name: "New App".into(),
                exe: "C:\\Program Files\\NewApp\\new.exe".into(),
            }]
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

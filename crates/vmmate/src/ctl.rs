//! `vmmate call` forwarding to a resident controller (docs/designs/call-forwarding.md).
//!
//! A shell call finds the controller through `<home>/run/controller.sock` (a private 0700
//! directory of ours, a 0600 socket, the peer's uid checked both ways, sandboxed peers refused),
//! proves it runs the same build with the same settings (the identity: executable, home and the
//! hashed environment) and sends its one tool call. Anything wrong before the call is sent runs it
//! in-process as before, with a note on stderr; after it is sent, a lost controller is an error,
//! never a second run. The resident controller is started detached by the first eligible call,
//! keeps warm sessions and launched apps between calls, and exits when idle.

use std::ffi::{CString, OsString};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::runtime::Runtime;

/// The internal argument that makes the binary the resident controller (not for users).
pub const SERVE_ARG: &str = "__controller";
/// Protocol version, part of the identity.
const PROTO: u64 = 1;
const SOCK: &str = "controller.sock";
const LOCK: &str = "controller.lock";
const LOG: &str = "controller.log";
/// A connection must say hello this soon after it is accepted, and a `call` must send its request
/// this soon after the hello: a hung client cannot keep the controller resident.
const HELLO_LIMIT: Duration = Duration::from_secs(2);
const REQUEST_LIMIT: Duration = Duration::from_secs(10);
/// How long a client waits for a controller to answer; for one it has just started, on an idle host
/// ([start_limit] scales that wait with the load).
const START_LIMIT: Duration = Duration::from_secs(5);
/// Default idle time before the controller exits (`VMMATE_CONTROLLER_IDLE_S`).
const IDLE_DEFAULT_S: u64 = 300;
/// The longest socket path `sockaddr_un` holds (104 bytes with the NUL).
const SUN_PATH_MAX: usize = 103;
/// Tool calls running at once in the controller (as `mcp::serve`).
const MAX_IN_FLIGHT: usize = 32;
/// Client-only settings, left out of the identity (a caller that sets them explicitly still
/// matches a controller started without them).
const CLIENT_KNOBS: &[&str] = &["VMMATE_CALL_FORWARD", "VMMATE_CONTROLLER_IDLE_S"];
/// Variables besides `VMMATE_*` the controller reads or passes to guests.
const PASSTHROUGH: &[&str] = &[
    "HOME",
    "TMPDIR",
    "PATH",
    "LANG",
    // the person's time zone and locale (LC_* below) reach the apps (ui-v1 review finding 3)
    "TZ",
    "USER",
    "LOGNAME",
    // fetch.rs reads the proxy settings
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    // MoltenVK's submit mode, an A/B knob (gate G-VK arm c, VK1a): policy.rs child_env forwards it
    "MVK_CONFIG_SYNCHRONOUS_QUEUE_SUBMITS",
    // the person's own choice for .NET, which wins over apps/compat/dotnet-wx.json (runtime.rs
    // dotnet_wx_for)
    "DOTNET_EnableWriteXorExecute",
];

/// A hashed variable that names a path but holds a relative one: it would resolve against the
/// controller's cwd (`/`), not the caller's, so such a caller runs in-process.
fn relative_path_var() -> Option<String> {
    std::env::vars_os().find_map(|(k, v)| {
        let k = k.to_str()?;
        let pathy = k == "HOME"
            || k == "TMPDIR"
            || [
                "_HOME", "_APP", "_DIR", "_BIN", "_RECIPES", "_SVCHOST", "_DESKTOP",
            ]
            .iter()
            .any(|s| k.ends_with(s))
            || k.contains("_HELPER");
        (hashed_var(k) && pathy && !v.is_empty() && !Path::new(&v).is_absolute())
            .then(|| k.to_string())
    })
}

fn knob(name: &str) -> Option<String> {
    std::env::var(format!("VMMATE_{name}")).ok()
}

/// Whether a call to the resident controller carries the variable `k` (its identity).
pub fn is_controller_var(k: &str) -> bool {
    hashed_var(k)
}

fn hashed_var(k: &str) -> bool {
    !CLIENT_KNOBS.contains(&k)
        && !crate::runtime::is_agent_internet_test_var(k)
        && (k.starts_with("VMMATE_") || k.starts_with("LC_") || PASSTHROUGH.contains(&k))
}

/// The environment the controller runs with: exactly the hashed set (plus the idle knob).
fn controller_env() -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| {
            k.to_str()
                .is_some_and(|k| hashed_var(k) || k == "VMMATE_CONTROLLER_IDLE_S")
        })
        .collect()
}

/// This process's identity: protocol, executable, home and the hashed environment. Two processes
/// with the same identity run a call the same way.
fn identity(home: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe().ok()?;
    let m = std::fs::metadata(&exe).ok()?;
    let mut vars: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| k.to_str().is_some_and(hashed_var))
        .collect();
    vars.sort();
    let mut key = format!(
        "proto {PROTO}\nsession {}\numask {:o}\nexe {}|{}|{}|{}|{}.{}\nhome {}\n",
        audit_session(),
        current_umask(),
        crate::policy::real_path(&exe).display(),
        m.dev(),
        m.ino(),
        m.size(),
        m.mtime(),
        m.mtime_nsec(),
        crate::policy::real_path(home).display()
    )
    .into_bytes();
    for (k, v) in vars {
        key.extend_from_slice(k.as_bytes());
        key.push(b'=');
        // Two spellings of one home (through a link or not) are one home.
        let v = if k == vmmate_brand::HOME_VAR {
            vmmate_brand::real_path(v.into()).into_os_string()
        } else {
            v
        };
        key.extend_from_slice(v.as_bytes());
        key.push(0);
    }
    Some(crate::util::sha256_hex(&key))
}

/// `struct auditinfo_addr` (<bsm/audit.h>).
#[repr(C)]
struct AuditInfoAddr {
    auid: u32,
    mask: [u32; 2],
    termid_port: i32,
    termid_type: u32,
    termid_addr: [u32; 4],
    asid: i32,
    flags: u64,
}

unsafe extern "C" {
    fn getaudit_addr(info: *mut AuditInfoAddr, len: libc::c_int) -> libc::c_int;
}

/// This process's audit session id: a GUI login, an ssh login and a background daemon each have
/// their own, and a controller started from one must not serve the others (part of the identity).
fn audit_session() -> i64 {
    // SAFETY: a zeroed struct is a valid out-buffer of the size passed.
    unsafe {
        let mut ai: AuditInfoAddr = std::mem::zeroed();
        if getaudit_addr(&mut ai, std::mem::size_of::<AuditInfoAddr>() as libc::c_int) == 0 {
            i64::from(ai.asid)
        } else {
            -1
        }
    }
}

/// This process's umask (part of the identity: the controller keeps its starter's, so files it
/// makes get the modes a caller's own in-process call would give them).
fn current_umask() -> u32 {
    // SAFETY: umask has no failure; the old mask is put back at once (read before any thread
    // creates files that depend on it: identity is computed early on every path).
    unsafe {
        let m = libc::umask(0o077);
        libc::umask(m);
        u32::from(m)
    }
}

/// The executable's (dev, ino, size, mtime): the controller retires when it changes.
fn exe_stamp() -> Option<(u64, u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some((m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
}

/// `<home>/run` (see [`private_run_dir`]) and the socket path in it if that fits `sockaddr_un`.
fn run_dir(home: &Path) -> Result<(PathBuf, PathBuf), &'static str> {
    let dir = private_run_dir(home)?;
    let sock = dir.join(SOCK);
    if sock.as_os_str().len() > SUN_PATH_MAX {
        return Err("socket path too long");
    }
    Ok((dir, sock))
}

/// `<home>/run`, made private if missing and checked (a real 0700 directory of ours outside every
/// movable write grant).
fn private_run_dir(home: &Path) -> Result<PathBuf, &'static str> {
    use std::os::unix::fs::MetadataExt;
    let dir = home.join("run");
    if !crate::policy::private_dir(&dir) {
        return Err("run directory not private");
    }
    // the directory opened without following a link must be the one checked
    let c = CString::new(dir.as_os_str().as_bytes()).map_err(|_| "run directory path")?;
    // SAFETY: a valid C string; the descriptor is closed below.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err("run directory open");
    }
    // SAFETY: a zeroed stat is a valid out-buffer; fd is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open (checked above); `st` is a local out-buffer
    let ok = unsafe { libc::fstat(fd, &mut st) } == 0;
    // SAFETY: closing our descriptor.
    unsafe { libc::close(fd) };
    let same = std::fs::symlink_metadata(&dir)
        .is_ok_and(|m| ok && m.dev() == st.st_dev as u64 && m.ino() == st.st_ino);
    if !same {
        return Err("run directory changed");
    }
    Ok(dir)
}

/// One line from a client (an app's launcher) into the resident controller's log, which
/// diagnostics collect: only into a log that is there (no run directory or log is made), a
/// regular file in the checked run directory, opened without following a link or waiting on a
/// FIFO, and written with one write.
pub(crate) fn log_line(home: &Path, line: &str) {
    use std::os::unix::fs::OpenOptionsExt;
    if !std::fs::symlink_metadata(home.join("run")).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(dir) = private_run_dir(home) else {
        return;
    };
    let Ok(mut f) = std::fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(LOG))
    else {
        return;
    };
    if f.metadata().is_ok_and(|m| m.is_file()) {
        let _ = f.write(format!("{line}\n").as_bytes());
    }
}

/// The peer's effective uid.
fn peer_uid(s: &UnixStream) -> Option<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: out-pointers to locals; s is a connected socket.
    (unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AuditToken([u32; 8]);

unsafe extern "C" {
    /// libsystem_sandbox, private API (not in the public headers): 1 when the process the token
    /// names is sandboxed (a null operation asks only that), 0 when not.
    fn sandbox_check_by_audit_token(
        token: AuditToken,
        operation: *const libc::c_char,
        filter: libc::c_int,
        ...
    ) -> libc::c_int;
}

/// The peer's audit token (`LOCAL_PEERTOKEN`).
fn peer_token(s: &UnixStream) -> Option<AuditToken> {
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERTOKEN: libc::c_int = 6;
    let mut tok = AuditToken([0; 8]);
    let mut len = std::mem::size_of::<AuditToken>() as libc::socklen_t;
    // SAFETY: tok is writable for len bytes; s is a connected Unix socket.
    let r = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            SOL_LOCAL,
            LOCAL_PEERTOKEN,
            (&mut tok as *mut AuditToken).cast(),
            &mut len,
        )
    };
    (r == 0 && len as usize == std::mem::size_of::<AuditToken>()).then_some(tok)
}

/// Whether the peer runs in a sandbox: Some(false) only when known not to (a failure refuses).
fn peer_sandboxed(s: &UnixStream) -> Option<bool> {
    let tok = peer_token(s)?;
    // SAFETY: a token from the kernel; a null operation takes no filter argument.
    match unsafe { sandbox_check_by_audit_token(tok, std::ptr::null(), 0) } {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Whether the peer is in this process's audit session (audit token word 6 is the asid).
fn peer_same_session(s: &UnixStream) -> bool {
    peer_token(s).is_some_and(|t| i64::from(t.0[6] as i32) == audit_session())
}

/// Why this process may not forward, if it may not: forwarding off, sandboxed, or niced or in the
/// background role (a controller it started would refuse to run at a lowered priority).
fn client_blocker() -> Option<&'static str> {
    if knob("CALL_FORWARD").is_some_and(|v| ["0", "off", "no", "false"].contains(&v.as_str())) {
        return Some("off");
    }
    // SAFETY: getpid has no preconditions.
    if crate::run::sandboxed(unsafe { libc::getpid() }) != Some(false) {
        return Some("sandboxed");
    }
    if lowered_priority() {
        return Some("lowered priority");
    }
    None
}

/// Niced, or in the darwin background role.
fn lowered_priority() -> bool {
    const PRIO_DARWIN_PROCESS: libc::c_int = 4;
    // SAFETY: plain queries of this process.
    unsafe {
        let nice = libc::getpriority(libc::PRIO_PROCESS, 0);
        let bg = libc::getpriority(PRIO_DARWIN_PROCESS, 0);
        nice > 0 || bg > 0
    }
}

/// What a forwarding attempt came to.
pub enum Forward {
    /// The controller ran the call; the process exits with this code (the output is printed).
    Done(u8),
    /// Not forwarded (the reason is printed): run in-process.
    InProcess,
}

/// Forward one tool call to the resident controller, starting it if needed.
pub fn forward(home: &Path, tool: &str, args: &Value) -> Forward {
    match try_forward(home, tool, args) {
        Ok(code) => Forward::Done(code),
        Err(Fallback::Quiet) => Forward::InProcess,
        Err(Fallback::Note(why)) => {
            eprintln!("vmmate: controller unavailable ({why}), running in-process");
            Forward::InProcess
        }
    }
}

enum Fallback {
    /// Forwarding is off: no note.
    Quiet,
    Note(String),
}

fn note(s: impl Into<String>) -> Fallback {
    Fallback::Note(s.into())
}

/// Tools that read macOS windows through the Screen Recording permission (window titles, host
/// captures): the resident controller is its own TCC-responsible process (disclaimed), so these
/// run in-process with the caller's grant. Reads work from any controller.
/// The Screen Recording reads, which run in the caller's process with the caller's grant (the
/// controller disclaimed it): `screenshot`, and `windows` with `host` (host window titles). A
/// plain `windows` reads the guest through the environment's helper and is forwarded, so it
/// never holds an environment the resident controller is about to open (ui-v1c). `host` with
/// `guest` false is forwarded too: an app's Mac windows are its presenter's, which only the
/// controller that started it knows; whoever brings an open app forward needs no titles. Unwraps
/// `more_tools` first so a wrapped Screen Recording read is handled identically.
fn screen_read(tool: &str, args: &Value) -> bool {
    let (tool, args) = crate::toolset::unwrap_call(tool, args);
    match tool.as_ref() {
        "screenshot" => true,
        "windows" => {
            let on = |k: &str, unset| args.get(k).and_then(Value::as_bool).unwrap_or(unset);
            on("host", false) && on("guest", true)
        }
        _ => false,
    }
}

fn try_forward(home: &Path, tool: &str, args: &Value) -> Result<u8, Fallback> {
    try_forward_reply(home, tool, args).map(print_reply)
}

/// One tool call through the resident controller, for a program of ours that makes several
/// (`vmmate apps install`): the result value, or the error's kind and message; None when the
/// call cannot be forwarded (run it in-process). Screen Recording reads are never forwarded.
pub fn call_value(
    home: &Path,
    tool: &str,
    args: &Value,
) -> Option<Result<Value, (String, String)>> {
    let reply = try_forward_reply(home, tool, args).ok()?;
    Some(match reply {
        Ok(r) if r.get("ok").is_some() => Ok(r["ok"].clone()),
        Ok(r) if r.get("error").is_some() => Err((
            r["error"]["kind"].as_str().unwrap_or("error").to_string(),
            r["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )),
        _ => Err((
            "controller_lost".into(),
            "the controller went away during the call; it may or may not have run (not retried)"
                .into(),
        )),
    })
}

fn try_forward_reply(
    home: &Path,
    tool: &str,
    args: &Value,
) -> Result<std::io::Result<Value>, Fallback> {
    if screen_read(tool, args) {
        return Err(Fallback::Quiet);
    }
    match client_blocker() {
        Some("off") => return Err(Fallback::Quiet),
        Some(why) => return Err(note(why)),
        None => {}
    }
    if let Some(k) = relative_path_var() {
        return Err(note(format!("{k} is a relative path")));
    }
    let (dir, sock) = run_dir(home).map_err(note)?;
    let me = identity(home).ok_or_else(|| note("no identity"))?;
    let args = absolute_host_paths(tool, args).map_err(note)?;
    let (stream, hello_limit) = match UnixStream::connect(&sock) {
        Ok(s) => (s, START_LIMIT),
        Err(_) => {
            let exited = start_controller(&dir).map_err(note)?;
            let limit = start_limit();
            let deadline = Instant::now() + limit;
            loop {
                if let Ok(s) = UnixStream::connect(&sock) {
                    break (s, limit);
                }
                // a start that failed (not one that found another controller starting): stop
                if Instant::now() >= deadline {
                    return Err(note("the controller did not start"));
                }
                if exited.load(Ordering::SeqCst) {
                    return Err(note(
                        "the controller failed to start (see run/controller.log)",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    // SAFETY: getuid has no preconditions.
    if peer_uid(&stream) != Some(unsafe { libc::getuid() }) {
        return Err(note("socket not ours"));
    }
    if peer_sandboxed(&stream) != Some(false) {
        return Err(note("the controller is sandboxed"));
    }
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| note(e.to_string()))?);
    let mut w = &stream;
    let hello = json!({"proto": PROTO, "kind": "call"});
    let _ = stream.set_read_timeout(Some(hello_limit));
    send(&mut w, &hello).map_err(|e| note(format!("hello: {e}")))?;
    let answer = recv(&mut reader).map_err(|e| note(format!("hello: {e}")))?;
    if let Some(r) = answer.get("refused").and_then(Value::as_str) {
        return Err(note(format!("refused: {r}")));
    }
    if answer.get("identity").and_then(Value::as_str) != Some(me.as_str()) {
        return Err(note("another build or other settings"));
    }
    // From here the call may run: no fallback, a lost controller is an error. No read timeout:
    // the call may queue behind others on its environment, and the controller ends with its
    // calls' own timeouts (a dead controller closes the connection).
    let _ = stream.set_read_timeout(None);
    Ok(send(&mut w, &json!({"tool": tool, "args": args})).and_then(|()| recv(&mut reader)))
}

/// Make host-path fields of `target` absolute against the caller's cwd.
fn absolutize_host_fields(tool: &str, target: &mut Value) -> Result<(), &'static str> {
    for key in HOST_PATHS
        .iter()
        .filter(|(t, _)| *t == tool)
        .map(|(_, k)| *k)
    {
        let Some(p) = target.get(key).and_then(Value::as_str) else {
            continue;
        };
        if !names_a_path(tool, key, p) {
            continue;
        }
        if !Path::new(p).is_absolute() {
            let cwd = std::env::current_dir().map_err(|_| "no current directory")?;
            target[key] = json!(cwd.join(p));
        }
    }
    Ok(())
}

/// Host-path arguments (e.g. `install.path`, `run_windows_program.path`, `recipe_run.file`) are
/// made absolute against the caller's cwd (the controller's cwd is `/`, and it refuses relative
/// ones on socket calls). Unwraps `more_tools` so wrapped calls get the same treatment.
fn absolute_host_paths(tool: &str, args: &Value) -> Result<Value, &'static str> {
    let mut a = args.clone();
    let (utool, _) = crate::toolset::unwrap_call(tool, args);
    if tool == "more_tools" && utool != "more_tools" {
        if let Some(inner) = a.get_mut("args") {
            absolutize_host_fields(&utool, inner)?;
        }
    } else {
        absolutize_host_fields(&utool, &mut a)?;
    }
    Ok(a)
}

/// Whether a host-path argument's value is a Mac path: a recipe given by name, an engine given
/// by name (under `<home>/engines`), and a `C:\` Windows path for `run_windows_program` are not;
/// a `.toml` recipe file and an engine value with a `/` are.
fn names_a_path(tool: &str, key: &str, v: &str) -> bool {
    match (tool, key) {
        (_, "recipe") => v.ends_with(".toml"),
        (_, "previous_engine") => v.contains('/'),
        ("run_windows_program", "path") => {
            !v.is_empty() && !(v.starts_with("C:\\") || v.starts_with("c:\\"))
        }
        _ => true,
    }
}

/// Host paths must be absolute on the controller (the clients make them so): its cwd is `/`.
/// Unwraps `more_tools` so a wrapped call cannot bypass the check.
fn check_host_paths(tool: &str, args: &Value) -> crate::error::Result<()> {
    let (tool, args) = crate::toolset::unwrap_call(tool, args);
    for key in HOST_PATHS
        .iter()
        .filter(|(t, _)| *t == tool.as_ref())
        .map(|(_, k)| *k)
    {
        if let Some(p) = args.get(key).and_then(Value::as_str)
            && names_a_path(&tool, key, p)
            && !Path::new(p).is_absolute()
        {
            return Err(crate::error::Error::InvalidArgument(format!(
                "{key} must be an absolute host path"
            )));
        }
    }
    Ok(())
}

/// The tool arguments that name host paths.
const HOST_PATHS: &[(&str, &str)] = &[
    ("install", "path"),
    ("run_windows_program", "path"),
    ("recipe_run", "file"),
    ("recipe_run", "recipe"),
    ("recipe_run", "session_output"),
    ("base_refresh", "previous_engine"),
];

/// Print a controller's reply as `run_tool` prints an in-process result; the exit code.
fn print_reply(reply: std::io::Result<Value>) -> u8 {
    let (value, code) = match reply {
        Ok(r) if r.get("ok").is_some() => {
            let mut v = r["ok"].clone();
            if let Some(png) = r.get("png").and_then(Value::as_str).and_then(unhex) {
                let path = std::env::temp_dir()
                    .join(format!("vmmate-screenshot-{}.png", crate::run::now_ms()));
                if std::fs::write(&path, png).is_ok() {
                    v["png_path"] = json!(path);
                }
            }
            (v, 0)
        }
        Ok(r) if r.get("error").is_some() => (json!({"error": r["error"]}), 1),
        Ok(_) | Err(_) => (
            json!({"error": {"kind": "controller_lost", "message": "the controller went away during the call; it may or may not have run (not retried)"}}),
            1,
        ),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&value).unwrap_or_default()
    );
    code
}

fn send(w: &mut impl Write, v: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *w, v)?;
    w.write_all(b"\n")?;
    w.flush()
}

fn recv(r: &mut impl BufRead) -> std::io::Result<Value> {
    let mut line = String::new();
    if r.by_ref().take(LINE_LIMIT as u64).read_line(&mut line)? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "closed",
        ));
    }
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

/// The longest line either side reads (a screenshot reply is the largest: hex PNG).
const LINE_LIMIT: usize = 64 << 20;

/// The longest hello.
const HELLO_LINE_LIMIT: usize = 4096;

/// One line, read before `deadline` in total (a peer that trickles bytes cannot hold the
/// connection past it), at most `LINE_LIMIT` bytes.
fn recv_until(
    s: &UnixStream,
    r: &mut impl BufRead,
    deadline: Instant,
    limit: usize,
) -> std::io::Result<Value> {
    let mut buf = Vec::new();
    loop {
        // checked before every read: read_until would go on while bytes keep coming
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "deadline",
            ));
        }
        // XNU refuses socket options (EINVAL) once the peer has closed; what it sent is still
        // buffered and a read no longer waits (egress::net::recv_line)
        if let Err(e) = s.set_read_timeout(Some(left))
            && e.raw_os_error() != Some(libc::EINVAL)
        {
            return Err(e);
        }
        let avail = match r.fill_buf() {
            Ok(a) => a,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "closed",
            ));
        }
        let (take, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(at) => (at + 1, true),
            None => (avail.len(), false),
        };
        buf.extend_from_slice(&avail[..take]);
        r.consume(take);
        if done {
            break;
        }
        if buf.len() >= limit {
            return Err(std::io::Error::other("line too long"));
        }
    }
    serde_json::from_slice(&buf).map_err(std::io::Error::other)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    let d = |c: u8| (c as char).to_digit(16).map(|v| v as u8);
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    b.chunks(2)
        .map(|p| Some(d(p[0])? << 4 | d(p[1])?))
        .collect()
}

unsafe extern "C" {
    fn posix_spawn_file_actions_addchdir_np(
        actions: *mut libc::posix_spawn_file_actions_t,
        path: *const libc::c_char,
    ) -> libc::c_int;
    /// libquarantine (in libSystem), private: the child is its own TCC-responsible process, not
    /// the caller that happened to start it (a caller's Documents or Screen Recording grant must
    /// not become every later caller's).
    fn responsibility_spawnattrs_setdisclaim(
        attr: *mut libc::posix_spawnattr_t,
        disclaim: libc::c_int,
    ) -> libc::c_int;
}

/// How long a call waits for the controller it just started: [START_LIMIT] times the 1-minute load
/// per CPU, from 1x (idle) to 4x, since on a loaded host a controller takes longer than 5 s to start
/// and answer (4 of 7 call_forwarding starts at load 15-20). Only that wait: a controller
/// that was already running gets [START_LIMIT].
fn start_limit() -> Duration {
    let mut l = [0f64; 1];
    // SAFETY: `l` holds the one sample asked for.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 1) };
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    scaled_start_limit(if n == 1 { l[0] } else { 0.0 }, cpus)
}

fn scaled_start_limit(load: f64, cpus: usize) -> Duration {
    let f = load / cpus.max(1) as f64;
    START_LIMIT.mul_f64(if f > 1.0 { f.min(4.0) } else { 1.0 })
}

/// Start the resident controller detached: its own session, every descriptor above 2 closed,
/// every signal at its default action and none blocked, its own TCC responsibility, stdin from
/// /dev/null, output to `<run>/controller.log`, cwd `/`, and exactly the hashed environment. It
/// exits at once (status 0) if another one holds the lock. The flag turns true when it failed.
fn start_controller(dir: &Path) -> Result<std::sync::Arc<AtomicBool>, String> {
    const POSIX_SPAWN_SETSIGDEF: libc::c_short = 0x0004;
    const POSIX_SPAWN_SETSIGMASK: libc::c_short = 0x0008;
    const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;
    const POSIX_SPAWN_CLOEXEC_DEFAULT: libc::c_short = 0x4000;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // the resident controller is this program: still checked, as every helper (helpersig)
    crate::helpersig::verify(&exe, crate::helpersig::Helper::Controller)
        .map_err(|e| e.to_string())?;
    let cs = |b: &[u8]| CString::new(b).map_err(|_| "a NUL in a path".to_string());
    let exe_c = cs(exe.as_os_str().as_bytes())?;
    let arg0 = cs(b"vmmate")?;
    let arg1 = cs(SERVE_ARG.as_bytes())?;
    let log = cs(dir.join(LOG).as_os_str().as_bytes())?;
    let null = cs(b"/dev/null")?;
    let root = cs(b"/")?;
    let env: Vec<CString> = controller_env()
        .into_iter()
        .filter_map(|(k, v)| {
            let mut b = k.as_bytes().to_vec();
            b.push(b'=');
            b.extend_from_slice(v.as_bytes());
            CString::new(b).ok()
        })
        .collect();
    let mut envp: Vec<*mut libc::c_char> = env.iter().map(|c| c.as_ptr() as *mut _).collect();
    envp.push(std::ptr::null_mut());
    let argv = [
        arg0.as_ptr() as *mut libc::c_char,
        arg1.as_ptr() as *mut libc::c_char,
        std::ptr::null_mut(),
    ];
    // SAFETY: attributes and file actions are initialised before use and destroyed after; every
    // string outlives the call.
    unsafe {
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        if libc::posix_spawnattr_init(&mut attr) != 0 {
            return Err("spawn attributes".into());
        }
        if libc::posix_spawn_file_actions_init(&mut fa) != 0 {
            libc::posix_spawnattr_destroy(&mut attr);
            return Err("spawn file actions".into());
        }
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::sigemptyset(&mut none);
        let setup = [
            libc::posix_spawnattr_setflags(
                &mut attr,
                POSIX_SPAWN_SETSID
                    | POSIX_SPAWN_CLOEXEC_DEFAULT
                    | POSIX_SPAWN_SETSIGDEF
                    | POSIX_SPAWN_SETSIGMASK,
            ),
            libc::posix_spawnattr_setsigdefault(&mut attr, &all),
            libc::posix_spawnattr_setsigmask(&mut attr, &none),
            responsibility_spawnattrs_setdisclaim(&mut attr, 1),
            libc::posix_spawn_file_actions_addopen(&mut fa, 0, null.as_ptr(), libc::O_RDONLY, 0),
            libc::posix_spawn_file_actions_addopen(
                &mut fa,
                1,
                log.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                0o600,
            ),
            libc::posix_spawn_file_actions_adddup2(&mut fa, 1, 2),
            posix_spawn_file_actions_addchdir_np(&mut fa, root.as_ptr()),
        ];
        if setup.iter().any(|&r| r != 0) {
            libc::posix_spawn_file_actions_destroy(&mut fa);
            libc::posix_spawnattr_destroy(&mut attr);
            return Err("spawn setup".into());
        }
        let mut pid: libc::pid_t = 0;
        let r = libc::posix_spawn(
            &mut pid,
            exe_c.as_ptr(),
            &fa,
            &attr,
            argv.as_ptr(),
            envp.as_ptr(),
        );
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::posix_spawnattr_destroy(&mut attr);
        if r != 0 {
            return Err(format!("spawn: {}", std::io::Error::from_raw_os_error(r)));
        }
        // the controller is in its own session; reap it if it exits (lost the lock race, could
        // not start), and say so
        let failed = std::sync::Arc::new(AtomicBool::new(false));
        let flag = failed.clone();
        std::thread::spawn(move || {
            let mut st = 0;
            libc::waitpid(pid, &mut st, 0);
            // exit 0: another controller holds the lock (it may still be starting: keep
            // waiting for it); anything else: this start failed
            if !(libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0) {
                flag.store(true, Ordering::SeqCst);
            }
        });
        Ok(failed)
    }
}

// ---- the resident controller ----

/// Block the termination signals in this (still single-threaded) process, before any thread
/// starts: one thread takes them with `sigwait` (blocked, not ignored, so children keep the
/// default action). The mask survives fork and exec and `Command` does not clear it: every
/// child resets it (`policy::clean_signal_mask`, `DisclaimedExec`'s SETSIGMASK; a wineserver
/// that inherited it never took the controller's SIGINT).
pub fn block_termination_signals() -> libc::sigset_t {
    // SAFETY: a sigset on the stack, initialised by sigemptyset.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

struct Shared<'a> {
    rt: &'a Runtime,
    me: String,
    sock: PathBuf,
    gates: crate::gate::Gates,
    slots: (Mutex<usize>, Condvar),
    conns: AtomicUsize,
    calls: AtomicU64,
    stop: std::sync::Arc<AtomicBool>,
    retiring: AtomicBool,
    exe: Option<(u64, u64, u64, i64, i64)>,
    /// The socket's (dev, ino) as bound: gone or replaced (a test home deleted) ends the
    /// controller at its next timer.
    sock_id: Option<(u64, u64)>,
    last: Mutex<Instant>,
}

fn file_id(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p)
        .ok()
        .map(|m| (m.dev(), m.ino()))
}

/// Remove the socket at `sock` only if it is still the file this controller bound (`id`): after
/// the data folder was deleted and made again, a newer controller's socket is at the same path.
fn remove_own_socket(sock: &Path, id: Option<(u64, u64)>) {
    if id.is_some() && file_id(sock) == id {
        let _ = std::fs::remove_file(sock);
    }
}

/// The resident controller's main: `open` builds the runtime once the lock is ours.
pub fn serve_main(
    signals: libc::sigset_t,
    open: impl FnOnce() -> crate::error::Result<Runtime>,
) -> i32 {
    const PRIO_DARWIN_PROCESS: libc::c_int = 4;
    // SAFETY: plain process settings, before any thread.
    unsafe {
        libc::setpriority(PRIO_DARWIN_PROCESS, 0, 0);
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            rl.rlim_cur = rl.rlim_max.min(10_240);
            libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
        }
    }
    if lowered_priority() {
        eprintln!("vmmate controller: started at a lowered priority, not serving");
        return 0;
    }
    let home = crate::default_home();
    let (dir, sock) = match run_dir(&home) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("vmmate controller: {e}");
            return 1;
        }
    };
    let lock = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(LOCK))
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("vmmate controller: lock: {e}");
            return 1;
        }
    };
    if lock.try_lock().is_err() {
        return 0; // another controller serves this home
    }
    // ours now: a fresh log (output is appended, so a losing racer never truncated it)
    // SAFETY: fd 2 is the log or /dev/null; truncating either is harmless.
    unsafe { libc::ftruncate(2, 0) };
    let Some(me) = identity(&home) else {
        eprintln!("vmmate controller: no identity");
        return 1;
    };
    let rt = match open() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("vmmate controller: {e}");
            return 1;
        }
    };
    rt.prewarm();
    let _ = std::fs::remove_file(&sock);
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("vmmate controller: bind: {e}");
            return 1;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }
    let sh = Shared {
        rt: &rt,
        me,
        sock: sock.clone(),
        gates: crate::gate::Gates::default(),
        slots: (Mutex::new(0), Condvar::new()),
        conns: AtomicUsize::new(0),
        calls: AtomicU64::new(0),
        stop: std::sync::Arc::new(AtomicBool::new(false)),
        retiring: AtomicBool::new(false),
        exe: exe_stamp(),
        sock_id: file_id(&sock),
        last: Mutex::new(Instant::now()),
    };
    let idle = Duration::from_secs(
        knob("CONTROLLER_IDLE_S")
            .and_then(|v| v.parse().ok())
            .unwrap_or(IDLE_DEFAULT_S),
    );
    eprintln!(
        "vmmate controller: serving {} (pid {})",
        sock.display(),
        std::process::id()
    );
    // termination signals: stop accepting and wake the accept loop (a thread of its own, outside
    // the scope: it stays blocked in sigwait when the controller exits idle)
    {
        let (stop, sock) = (sh.stop.clone(), sock.clone());
        std::thread::spawn(move || {
            let mut sig = 0;
            // SAFETY: the set holds the signals main blocked.
            unsafe { libc::sigwait(&signals, &mut sig) };
            eprintln!("vmmate controller: signal {sig}, exiting after the calls in flight");
            stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&sock); // wake accept
            // a second signal: do not wait for the drain
            // SAFETY: as above; _exit ends the process at once.
            unsafe {
                libc::sigwait(&signals, &mut sig);
                eprintln!("vmmate controller: signal {sig} again, exiting now");
                libc::_exit(1);
            }
        });
    }
    // Orderly exit: no new connections (the listener closed and the socket gone at once), then
    // the calls in flight finish (the scope's end), then the runtime's own end (apps, warm
    // sessions), then the lock.
    // Crash notice (crashnotice.rs, VMMATE_CRASH_NOTICE=1): the watcher that decides the armed
    // launches' notices, announced before the first call is accepted.
    let watch_stop = AtomicBool::new(false);
    let watcher = crate::crashnotice::on().then(crate::runtime::CrashWatcher::announce);
    std::thread::scope(|sc| {
        if let Some(w) = watcher {
            let (sh, watch_stop) = (&sh, &watch_stop);
            sc.spawn(move || {
                w.run(
                    sh.rt,
                    // as a `windows` call: a read on the environment's gate
                    &|env: &str, timeout| {
                        let _pass = sh.gates.ticket(Some(env), crate::gate::Kind::Read).enter();
                        sh.rt.crash_windows(env, timeout)
                    },
                    &|| watch_stop.load(Ordering::SeqCst),
                )
            });
        }
        // Pre-launch shader replay (VMMATE_SHADER_REPLAY=1, default off; shader_replay.rs): returns at
        // once with the switch off.
        {
            let (sh, watch_stop) = (&sh, &watch_stop);
            sc.spawn(move || {
                sh.rt.shader_replay_loop(&|| {
                    watch_stop.load(Ordering::SeqCst) || sh.stop.load(Ordering::SeqCst)
                })
            });
        }
        accept_loop(sc, &sh, &listener, idle);
        watch_stop.store(true, Ordering::SeqCst);
        drop(sh.rt.stop_shader_replays(None));
        crate::crashnotice::wake();
        drop(listener);
        remove_own_socket(&sock, sh.sock_id);
    });
    drop(sh);
    drop(rt);
    drop(lock);
    0
}

/// Most connections at once (each has a thread); beyond it a connection is refused.
const MAX_CONNECTIONS: usize = 256;

fn accept_loop<'s, 'e>(
    sc: &'s std::thread::Scope<'s, 'e>,
    sh: &'s Shared<'e>,
    listener: &UnixListener,
    idle: Duration,
) {
    let fd = listener.as_raw_fd();
    // when the timer's work is due (also while connections keep arriving: frequent `status`
    // calls must not postpone it)
    let mut due = Instant::now() + idle;
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return;
        }
        // One timer. While calls or connections are open, or an app or a warm session lives:
        // every 30 s (nothing can exit or be let go mid-call; warm sessions expire by the clock,
        // apps exit by themselves). Otherwise the idle deadline from the last call, or 5 s while
        // an environment's lock is still held (one that could not be let go yet, its wineserver
        // still exiting, is tried again soon).
        let wait = if !sh.rt.is_idle() || sh.conns.load(Ordering::SeqCst) > 0 {
            Duration::from_secs(30)
        } else {
            let left = idle.saturating_sub(lk(&sh.last).elapsed());
            if sh.rt.holds_env_locks() {
                left.min(Duration::from_secs(5))
            } else {
                left
            }
        };
        // a store client's start being checked, or the person's answer to its question (store
        // guard, VMMATE_STORE_GUARD): its next look (never a busy loop)
        let guard = crate::runtime::store_guard_due_in();
        let wait = match guard {
            Some(g) => wait.min(g.max(Duration::from_millis(250))),
            None => wait,
        };
        // never later than what the state now asks for (a call may have left a lock, started an
        // app or set retiring since the timer was set); never postponed by connections
        due = due.min(Instant::now() + wait);
        let timeout = due
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;
        let mut p = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut p, 1, timeout) };
        if sh.stop.load(Ordering::SeqCst) {
            return;
        }
        if n < 0 {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if n == 0 || due <= Instant::now() {
            due = Instant::now() + idle;
            if guard.is_some() {
                // its own thread: a look asks the environment's helper, a rollback clones
                sc.spawn(move || {
                    sh.rt.store_guard_tick(|id| sh.gates.try_exclusive(id));
                });
            }
            retire_check(sh);
            if file_id(&sh.sock) != sh.sock_id {
                eprintln!("vmmate controller: the socket is gone, exiting");
                return;
            }
            if sh.conns.load(Ordering::SeqCst) == 0 {
                // apps that closed, sessions that expired, locks nothing uses
                release_locks(sh);
                let retiring = sh.retiring.load(Ordering::SeqCst);
                if sh.rt.is_idle() && (retiring || lk(&sh.last).elapsed() >= idle) {
                    eprintln!("vmmate controller: idle, exiting");
                    return;
                }
            }
            if n == 0 {
                continue;
            }
        }
        let Ok((s, _)) = listener.accept() else {
            // out of descriptors or the like: do not spin
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        retire_check(sh);
        // retiring and nothing to finish: refuse this one (it runs in-process) and make way for
        // a fresh controller
        if sh.retiring.load(Ordering::SeqCst)
            && sh.conns.load(Ordering::SeqCst) == 0
            && sh.rt.is_idle()
        {
            let _ = send(&mut &s, &json!({"refused": "retiring"}));
            eprintln!("vmmate controller: retiring, exiting");
            return;
        }
        if sh.conns.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            let _ = send(&mut &s, &json!({"refused": "too many connections"}));
            continue;
        }
        sh.conns.fetch_add(1, Ordering::SeqCst);
        sc.spawn(move || {
            // the count drops even if the connection panics
            struct Done<'a, 'b>(&'a Shared<'b>);
            impl Drop for Done<'_, '_> {
                fn drop(&mut self) {
                    self.0.conns.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _done = Done(sh);
            connection(sh, s);
        });
    }
}

/// Between calls (no call holds a slot, and none can take one meanwhile): let go of the
/// environments nothing here uses any more, so another controller does not get Busy for them.
fn release_locks(sh: &Shared) {
    let n = lk(&sh.slots.0);
    if *n == 0 {
        // an app the person force-quit in its presenter: its environment stops
        sh.rt.reap_present_quits(|id| sh.gates.try_exclusive(id));
        sh.rt.reap_finished_all();
        sh.rt.warm_end_expired();
        sh.rt.release_idle_locks();
    }
    drop(n);
}

/// The binary was rebuilt: serve no new calls, exit once idle.
fn retire_check(sh: &Shared) {
    if !sh.retiring.load(Ordering::SeqCst) && exe_stamp() != sh.exe {
        eprintln!("vmmate controller: the executable changed, retiring");
        sh.retiring.store(true, Ordering::SeqCst);
    }
}

/// Refusal text for a non-forced `controller stop` while the controller is not idle.
fn stop_refused_message(programs: &[String]) -> String {
    if programs.is_empty() {
        return "an app or warm session is live (another caller's, perhaps): stop --force stops them"
            .to_string();
    }
    const MAX_SHOWN: usize = 5;
    let list = if programs.len() > MAX_SHOWN {
        format!(
            "{}, and {} more",
            programs[..MAX_SHOWN].join(", "),
            programs.len() - MAX_SHOWN
        )
    } else {
        programs.join(", ")
    };
    format!("still running: {list}; stop --force ends them")
}

/// Refusal message when `stop` without `force` must not end live work, else `None`.
pub(crate) fn refuse_stop(rt: &Runtime, force: bool) -> Option<String> {
    (!force && !rt.is_idle()).then(|| stop_refused_message(&rt.running_programs()))
}

fn lk<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One connection: peer checks, hello, then one call (or status / stop).
fn connection(sh: &Shared, s: UnixStream) {
    let mut w = &s;
    // SAFETY: getuid has no preconditions.
    if peer_uid(&s) != Some(unsafe { libc::getuid() }) {
        return;
    }
    if peer_sandboxed(&s) != Some(false) {
        let _ = send(&mut w, &json!({"refused": "sandboxed caller"}));
        return;
    }
    if !peer_same_session(&s) {
        let _ = send(&mut w, &json!({"refused": "another login session"}));
        return;
    }
    let Ok(rc) = s.try_clone() else { return };
    let mut r = BufReader::new(rc);
    let Ok(hello) = recv_until(&s, &mut r, Instant::now() + HELLO_LIMIT, HELLO_LINE_LIMIT) else {
        return;
    };
    if hello.get("proto").and_then(Value::as_u64) != Some(PROTO) {
        let _ = send(&mut w, &json!({"refused": "protocol"}));
        return;
    }
    let kind = hello.get("kind").and_then(Value::as_str);
    // a retiring controller (its executable changed) takes no new calls; status and stop work
    if sh.retiring.load(Ordering::SeqCst) && kind == Some("call") {
        let _ = send(&mut w, &json!({"refused": "retiring"}));
        return;
    }
    match kind {
        Some("status") => {
            let _ = send(
                &mut w,
                &json!({"identity": sh.me, "pid": std::process::id(), "connections": sh.conns.load(Ordering::SeqCst), "calls": sh.calls.load(Ordering::SeqCst), "idle": sh.rt.is_idle(), "retiring": sh.retiring.load(Ordering::SeqCst)}),
            );
        }
        Some("stop") => {
            let force = hello.get("force").and_then(Value::as_bool).unwrap_or(false);
            if !force {
                let deadline = Instant::now() + Duration::from_secs(2);
                let refused = loop {
                    let slots = lk(&sh.slots.0);
                    if *slots == 0 {
                        let refused = refuse_stop(sh.rt, false);
                        if refused.is_none() {
                            sh.stop.store(true, Ordering::SeqCst);
                        }
                        break refused;
                    }
                    drop(slots);
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break Some("a command is still running; stop --force ends it".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(50).min(left));
                };
                if let Some(msg) = refused {
                    let _ = send(&mut w, &json!({"refused": msg}));
                    return;
                }
            } else {
                sh.stop.store(true, Ordering::SeqCst);
            }
            let _ = send(&mut w, &json!({"stopping": true}));
            let _ = UnixStream::connect(&sh.sock);
        }
        Some("call") => {
            if send(&mut w, &json!({"identity": sh.me})).is_err() {
                return;
            }
            let Ok(req) = recv_until(&s, &mut r, Instant::now() + REQUEST_LIMIT, LINE_LIMIT) else {
                return;
            };
            let _ = s.set_read_timeout(None);
            // only calls count as activity for the idle time (status and stop do not)
            *lk(&sh.last) = Instant::now();
            let reply = call(sh, &s, &req);
            *lk(&sh.last) = Instant::now();
            // a fresh environment's session starts behind an ordered place taken before the
            // reply (mcp::serve_with_arrival does the same): its next call waits for it
            let follow = reply.get("ok").and_then(|ok| {
                let params = json!({"name": req["tool"], "arguments": req["args"]});
                crate::mcp::preboot_target(
                    &params,
                    &json!({"isError": false, "structuredContent": ok}),
                )
            });
            let follow =
                follow.map(|env| (sh.gates.ticket(Some(&env), crate::gate::Kind::Ordered), env));
            // a stopped client must not hold the connection (and the controller) for good
            let _ = s.set_write_timeout(Some(Duration::from_secs(30)));
            let _ = send(&mut w, &reply);
            if let Some((t, env)) = follow {
                let pass = t.enter();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if sh.rt.agent_use_allowed(&env) {
                        sh.rt.preboot(&env);
                    }
                }));
                drop(pass);
            }
            // after the reply: what may wait (ending expired sessions, killing helpers) is not
            // the caller's time
            release_locks(sh);
        }
        _ => {
            let _ = send(&mut w, &json!({"refused": "unknown kind"}));
        }
    }
}

/// Run one forwarded tool call through the process-wide gates and slots, as `mcp::serve` runs a
/// `tools/call`.
fn call(sh: &Shared, s: &UnixStream, req: &Value) -> Value {
    let tool = req["tool"].as_str().unwrap_or("");
    let args = req.get("args").cloned().unwrap_or_else(|| json!({}));
    let (utool, uargs) = crate::toolset::unwrap_call(tool, &args);
    // the Screen Recording reads run in the caller's process (this one disclaimed the grant)
    if screen_read(&utool, &uargs) {
        return json!({"error": crate::mcp::error_json(&crate::error::Error::InvalidArgument(format!("{utool} runs in the caller's process, not through the resident controller")))});
    }
    if let Err(e) = check_host_paths(&utool, &uargs) {
        return json!({"error": crate::mcp::error_json(&e)});
    }
    let n = sh.calls.fetch_add(1, Ordering::SeqCst);
    // a request id of this connection's own (recipe cancellation keys runs by it)
    let rid = json!(format!("conn{n}"));
    if utool == "env_destroy"
        && let Some(id) = uargs.get("env").and_then(Value::as_str)
        && sh.rt.agent_use_allowed(id)
    {
        sh.rt.doom(id);
    }
    if utool == "stop"
        && let Some(id) = uargs.get("env").and_then(Value::as_str)
        && sh.rt.agent_use_allowed(id)
    {
        sh.rt.update_cancel(id);
    }
    // a slot first, then the place in line: a call holding a ticket never waits for a slot
    // while the slots are held by calls waiting behind that ticket
    {
        let mut n = lk(&sh.slots.0);
        while *n >= MAX_IN_FLIGHT {
            n = sh.slots.1.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        if sh.stop.load(Ordering::SeqCst) {
            drop(n);
            sh.slots.1.notify_one();
            return json!({"error": crate::mcp::error_json(&crate::error::Error::Busy(
                "the controller is stopping; try again".into(),
            ))});
        }
        *n += 1;
    }
    let (key, kind) = crate::mcp::access(tool, &args);
    let ticket = sh.gates.ticket(key.as_deref(), kind);
    let pass = ticket.enter();
    // the caller going away (Ctrl-C) cancels a recipe run it started
    let done = AtomicBool::new(false);
    let result = std::thread::scope(|sc| {
        let (done, rid) = (&done, &rid);
        let fd = s.as_raw_fd();
        sc.spawn(move || watch_hangup(fd, done, rid));
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::recipe::with_request(rid, || crate::mcp::dispatch(sh.rt, tool, &args))
        }));
        done.store(true, Ordering::SeqCst);
        // wake the watcher
        let _ = s.shutdown(std::net::Shutdown::Read);
        r
    });
    drop(pass);
    *lk(&sh.slots.0) -= 1;
    sh.slots.1.notify_one();
    // a sandbox that stopped working (its self-test result is kept for this process's life):
    // retire, so the next caller gets a fresh controller (or runs in-process meanwhile)
    if let Ok(Err(crate::error::Error::SandboxUnavailable(_))) = &result {
        eprintln!("vmmate controller: the sandbox is unavailable, retiring");
        sh.retiring.store(true, Ordering::SeqCst);
        let _ = UnixStream::connect(&sh.sock); // wake the accept loop
    }
    match result {
        Ok(Ok(o)) => {
            let mut v = json!({"ok": o.json});
            if let Some(png) = o.image_png {
                v["png"] = json!(hex(&png));
            }
            v
        }
        Ok(Err(e)) => json!({"error": crate::mcp::error_json(&e)}),
        Err(_) => json!({"error": {"kind": "internal", "message": "the call panicked"}}),
    }
}

/// Until `done`: if the caller hangs up, cancel the recipe run serving its request.
fn watch_hangup(fd: i32, done: &AtomicBool, rid: &Value) {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one valid pollfd on a socket that outlives this thread (the scope).
        let n = unsafe { libc::poll(&mut p, 1, -1) };
        if done.load(Ordering::SeqCst) {
            return;
        }
        if n > 0 {
            let mut b = [0u8; 1];
            // SAFETY: a one-byte peek into a local buffer.
            let r = unsafe { libc::recv(fd, b.as_mut_ptr().cast(), 1, libc::MSG_PEEK) };
            if r == 0 || p.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                crate::recipe::cancel_request(rid);
                return;
            }
            // unexpected bytes: nothing more is read from this connection
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// A connect error that means no controller is listening: no socket, or nobody behind it.
/// Anything else (EACCES, a path too long) is an error, not "not running".
fn not_running(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

/// `vmmate controller status|stop [--force]`: ask the resident controller over its socket.
pub fn control(home: &Path, what: &str, force: bool) -> i32 {
    // no run folder: nothing ever ran here, and none is made
    if std::fs::symlink_metadata(home.join("run"))
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        println!("{}", json!({"running": false}));
        return 0;
    }
    let (_, sock) = match run_dir(home) {
        Ok(p) => p,
        Err(e) => {
            println!("{}", json!({"running": false, "unavailable": e}));
            return i32::from(what != "status");
        }
    };
    let s = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(e) if not_running(&e) => {
            println!("{}", json!({"running": false}));
            return 0;
        }
        Err(e) => {
            eprintln!("vmmate: controller socket {}: {e}", sock.display());
            return 1;
        }
    };
    // SAFETY: getuid has no preconditions.
    if peer_uid(&s) != Some(unsafe { libc::getuid() }) {
        eprintln!("vmmate: the socket is not ours");
        return 1;
    }
    let _ = s.set_read_timeout(Some(START_LIMIT));
    let Ok(rc) = s.try_clone() else { return 1 };
    let mut r = BufReader::new(rc);
    let mut w = &s;
    let hello = json!({"proto": PROTO, "kind": what, "force": force});
    match send(&mut w, &hello).and_then(|()| recv(&mut r)) {
        Ok(v) => {
            let refused = v.get("refused").is_some();
            let mut v = v;
            if what == "status" {
                v["running"] = json!(true);
            }
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            i32::from(refused)
        }
        Err(e) => {
            eprintln!("vmmate: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_wait_scales_with_the_load_per_cpu_up_to_4x() {
        assert_eq!(scaled_start_limit(0.5, 8), START_LIMIT);
        assert_eq!(scaled_start_limit(20.0, 8), START_LIMIT.mul_f64(2.5));
        assert_eq!(scaled_start_limit(1000.0, 8), START_LIMIT * 4);
        assert_eq!(scaled_start_limit(f64::NAN, 8), START_LIMIT);
        assert_eq!(scaled_start_limit(3.0, 0), START_LIMIT * 3);
        assert!(start_limit() >= START_LIMIT && start_limit() <= START_LIMIT * 4);
    }

    #[test]
    fn the_identity_leaves_out_client_knobs_and_covers_the_rest() {
        assert!(!hashed_var("VMMATE_CALL_FORWARD"));
        assert!(!hashed_var("VMMATE_CONTROLLER_IDLE_S"));
        assert!(hashed_var("VMMATE_WINE_APP"));
        // off for web links and for paste: from the menu-bar app and from a launcher alike
        assert!(is_controller_var(crate::urlbroker::SWITCH));
        assert!(is_controller_var("VMMATE_PRESENT_PASTE"));
        // the store guard's switch is the controller's own: kept and part of its identity
        assert!(is_controller_var(vmmate_storeguard::SWITCH));
        assert!(hashed_var("VMMATE_WARM_SESSION_S"));
        assert!(hashed_var("LANG"));
        assert!(hashed_var("LC_ALL"));
        assert!(hashed_var("MVK_CONFIG_SYNCHRONOUS_QUEUE_SUBMITS"));
        assert!(!hashed_var("MVK_CONFIG_LOG_LEVEL"));
        assert!(!hashed_var("DYLD_INSERT_LIBRARIES"));
        assert!(!hashed_var("RUST_BACKTRACE"));
    }

    #[test]
    fn host_paths_are_made_absolute_against_the_cwd() {
        let a = absolute_host_paths("install", &json!({"env": "e", "path": "x.exe"})).unwrap();
        let p = a["path"].as_str().unwrap();
        assert!(Path::new(p).is_absolute() && p.ends_with("/x.exe"), "{p}");
        let b = absolute_host_paths("menu", &json!({"path": "File/Open"})).unwrap();
        assert_eq!(b["path"], "File/Open", "not a host path");
    }

    #[test]
    fn the_controller_refuses_relative_host_paths() {
        assert!(check_host_paths("install", &json!({"path": "x.exe"})).is_err());
        assert!(check_host_paths("install", &json!({"path": "/tmp/x.exe"})).is_ok());
        assert!(check_host_paths("recipe_run", &json!({"recipe": "sample-set"})).is_ok());
        assert!(check_host_paths("recipe_run", &json!({"recipe": "r.toml"})).is_err());
        assert!(check_host_paths("recipe_run", &json!({"session_output": "out"})).is_err());
        assert!(
            check_host_paths("base_refresh", &json!({"previous_engine": "e"})).is_ok(),
            "a name"
        );
        assert!(check_host_paths("base_refresh", &json!({"previous_engine": "./e"})).is_err());
        let a = absolute_host_paths("base_refresh", &json!({"previous_engine": "vmm5-backup"}))
            .unwrap();
        assert_eq!(a["previous_engine"], "vmm5-backup", "a name stays a name");
        assert!(check_host_paths("menu", &json!({"path": "File/Open"})).is_ok());
    }

    /// A peer that trickles bytes cannot hold a read past its total deadline.
    #[test]
    fn a_trickling_peer_hits_the_total_deadline() {
        let (a, b) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            let mut b = b;
            for _ in 0..20 {
                if b.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let mut r = BufReader::new(a.try_clone().unwrap());
        let t = Instant::now();
        let e = recv_until(
            &a,
            &mut r,
            Instant::now() + Duration::from_millis(500),
            LINE_LIMIT,
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            t.elapsed() < Duration::from_millis(900),
            "{:?}",
            t.elapsed()
        );
        drop((a, r));
        let _ = writer.join();
        // a whole line in time is read
        let (a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"{\"k\": 1}\n").unwrap();
        let mut r = BufReader::new(a.try_clone().unwrap());
        let v = recv_until(
            &a,
            &mut r,
            Instant::now() + Duration::from_secs(1),
            LINE_LIMIT,
        )
        .unwrap();
        assert_eq!(v["k"], 1);
    }

    #[test]
    fn only_screen_recording_reads_stay_in_the_callers_process() {
        assert!(screen_read("screenshot", &json!({"env": "e"})));
        assert!(screen_read("windows", &json!({"env": "e", "host": true})));
        // guest windows go through the resident controller (no exclusive hold of their own)
        assert!(!screen_read("windows", &json!({"env": "e"})));
        assert!(!screen_read("windows", &json!({"env": "e", "host": false})));
        // bringing an open app forward: only the resident controller knows its presenter
        let forward = json!({"env": "e", "host": true, "guest": false});
        assert!(!screen_read("windows", &forward));
        assert!(!screen_read(
            "more_tools",
            &json!({"tool": "windows", "args": forward})
        ));
        assert!(!screen_read("controls", &json!({"env": "e"})));
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])).unwrap(),
            vec![0, 1, 0xab, 0xff]
        );
        assert!(unhex("abc").is_none());
    }

    #[test]
    fn a_clients_log_line_makes_nothing_and_never_waits() {
        let home = std::env::temp_dir().join(format!("vmm-ctl-{}", crate::env::new_id()));
        std::fs::create_dir_all(&home).unwrap();
        // no run directory: none is made
        log_line(&home, "x");
        assert!(!home.join("run").exists());
        let (dir, _) = run_dir(&home).unwrap();
        // no log: none is made
        log_line(&home, "x");
        assert!(!dir.join(LOG).exists());
        // a FIFO in its place: not opened for a wait, nothing written
        let c = CString::new(dir.join(LOG).as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        log_line(&home, "x");
        std::fs::remove_file(dir.join(LOG)).unwrap();
        // the log: one line each
        std::fs::write(dir.join(LOG), "start\n").unwrap();
        log_line(&home, "one");
        log_line(&home, "two");
        assert_eq!(
            std::fs::read_to_string(dir.join(LOG)).unwrap(),
            "start\none\ntwo\n"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_run_dir_that_is_not_private_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("vmm-ctl-{}", crate::env::new_id()));
        std::fs::create_dir_all(&home).unwrap();
        assert!(run_dir(&home).is_ok());
        std::fs::set_permissions(home.join("run"), std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(run_dir(&home).is_err(), "group-readable");
        std::fs::remove_dir_all(home.join("run")).unwrap();
        std::os::unix::fs::symlink(std::env::temp_dir(), home.join("run")).unwrap();
        assert!(run_dir(&home).is_err(), "a link");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// An ending controller leaves a newer controller's socket alone when the run folder was
    /// replaced under it.
    #[test]
    fn an_ending_controller_leaves_a_newer_ones_socket() {
        let home = std::env::temp_dir().join(format!("vmm-ctl-{}", crate::env::new_id()));
        let run = home.join("run");
        let sock = run.join(SOCK);
        std::fs::create_dir_all(&run).unwrap();

        let old = UnixListener::bind(&sock).unwrap();
        let old_id = file_id(&sock);
        std::fs::remove_dir_all(&run).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        let new = UnixListener::bind(&sock).unwrap();
        let new_id = file_id(&sock);
        assert!(old_id.is_some() && new_id.is_some() && old_id != new_id);

        remove_own_socket(&sock, old_id);
        assert_eq!(file_id(&sock), new_id);
        assert!(UnixStream::connect(&sock).is_ok());

        remove_own_socket(&sock, None);
        assert_eq!(file_id(&sock), new_id);

        remove_own_socket(&sock, new_id);
        assert!(!sock.exists());

        remove_own_socket(&sock, new_id);
        assert!(!sock.exists());

        drop(old);
        drop(new);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn stop_and_status_with_no_controller_running_succeed() {
        let home = std::env::temp_dir().join(format!("vmm-ctl-{}", crate::env::new_id()));
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(control(&home, "stop", false), 0);
        assert_eq!(control(&home, "stop", true), 0);
        assert_eq!(control(&home, "status", false), 0);
        std::fs::remove_dir_all(&home).unwrap();
        // a home that does not exist: no run folder, nothing running, and nothing is made
        assert_eq!(control(&home, "stop", false), 0);
        assert_eq!(control(&home, "status", false), 0);
        assert!(!home.exists());
    }

    #[test]
    fn only_no_socket_and_refused_read_as_not_running() {
        use std::io::{Error, ErrorKind};
        assert!(not_running(&Error::from(ErrorKind::NotFound)));
        assert!(not_running(&Error::from(ErrorKind::ConnectionRefused)));
        assert!(not_running(&Error::from_raw_os_error(libc::ENOENT)));
        assert!(not_running(&Error::from_raw_os_error(libc::ECONNREFUSED)));
        assert!(!not_running(&Error::from_raw_os_error(libc::EACCES)));
        assert!(!not_running(&Error::from_raw_os_error(libc::ENAMETOOLONG)));
        assert!(!not_running(&Error::from(ErrorKind::PermissionDenied)));
    }

    #[test]
    fn this_process_is_not_sandboxed_and_a_peer_is_checked() {
        let (a, b) = UnixStream::pair().unwrap();
        // SAFETY: getuid has no preconditions.
        assert_eq!(peer_uid(&a), Some(unsafe { libc::getuid() }));
        assert_eq!(peer_sandboxed(&b), Some(false));
    }

    #[test]
    fn more_tools_and_run_windows_program_paths_are_unwrapped_and_checked() {
        let wrapped_shot = json!({"tool": "screenshot", "args": {"env": "e"}});
        let wrapped_host_win = json!({"tool": "windows", "args": {"env": "e", "host": true}});
        let wrapped_guest_win = json!({"tool": "windows", "args": {"env": "e"}});
        assert!(screen_read("more_tools", &wrapped_shot));
        assert!(screen_read("more_tools", &wrapped_host_win));
        assert!(!screen_read("more_tools", &wrapped_guest_win));
        // Forwarding a wrapped Screen Recording read stays in-process quietly.
        assert!(matches!(
            forward(Path::new("/nonexistent"), "more_tools", &wrapped_shot),
            Forward::InProcess
        ));

        // Relative Mac path for run_windows_program is absolutized and refused on controller,
        // while C:\ paths are left alone and accepted.
        let rwp_rel = json!({"path": "tool.exe"});
        let abs = absolute_host_paths("run_windows_program", &rwp_rel).unwrap();
        let p = abs["path"].as_str().unwrap();
        assert!(
            Path::new(p).is_absolute() && p.ends_with("/tool.exe"),
            "{p}"
        );
        assert!(check_host_paths("run_windows_program", &rwp_rel).is_err());
        assert!(check_host_paths("run_windows_program", &json!({"path": "/tmp/tool.exe"})).is_ok());

        for dos in ["C:\\Tools\\app.exe", "c:\\app.exe"] {
            let v = json!({"env": "e", "path": dos});
            assert_eq!(
                absolute_host_paths("run_windows_program", &v).unwrap()["path"],
                dos
            );
            assert!(check_host_paths("run_windows_program", &v).is_ok());
        }

        // Wrapped inside more_tools: relative host path is absolutized and refused if left relative.
        let wrapped_rwp = json!({"tool": "run_windows_program", "args": {"path": "sub/app.exe"}});
        assert!(check_host_paths("more_tools", &wrapped_rwp).is_err());
        let fixed = absolute_host_paths("more_tools", &wrapped_rwp).unwrap();
        let fp = fixed["args"]["path"].as_str().unwrap();
        assert!(
            Path::new(fp).is_absolute() && fp.ends_with("/sub/app.exe"),
            "{fp}"
        );
        assert!(check_host_paths("more_tools", &fixed).is_ok());

        let wrapped_dos =
            json!({"tool": "run_windows_program", "args": {"env": "e", "path": "C:\\app.exe"}});
        assert_eq!(
            absolute_host_paths("more_tools", &wrapped_dos).unwrap()["args"]["path"],
            "C:\\app.exe"
        );
        assert!(check_host_paths("more_tools", &wrapped_dos).is_ok());
    }

    #[test]
    fn stop_refused_message_names_up_to_five_programs_or_falls_back() {
        assert_eq!(
            stop_refused_message(&[]),
            "an app or warm session is live (another caller's, perhaps): stop --force stops them"
        );
        assert_eq!(
            stop_refused_message(&["app.exe".into()]),
            "still running: app.exe; stop --force ends them"
        );
        assert_eq!(
            stop_refused_message(&[
                "a.exe".into(),
                "b.exe".into(),
                "c.exe".into(),
                "d.exe".into(),
                "e.exe".into(),
            ]),
            "still running: a.exe, b.exe, c.exe, d.exe, e.exe; stop --force ends them"
        );
        assert_eq!(
            stop_refused_message(&[
                "a.exe".into(),
                "b.exe".into(),
                "c.exe".into(),
                "d.exe".into(),
                "e.exe".into(),
                "f.exe".into(),
                "g.exe".into(),
            ]),
            "still running: a.exe, b.exe, c.exe, d.exe, e.exe, and 2 more; stop --force ends them"
        );
    }

    /// A `stop` cancels a running update of the Windows files the moment it arrives, but an
    /// agent's `stop` of the person's environment only once the person has allowed its use: on
    /// both servers, called directly and through `more_tools`.
    #[test]
    fn an_agents_refused_stop_leaves_a_running_windows_update_alone() {
        use crate::runtime::tests::{open_fake, orphan_home};

        let (root, _) = orphan_home("stop-update");
        let person = open_fake(&root);
        let made = person.env_create("b", None).unwrap();
        let id = made["env"].as_str().unwrap().to_string();
        drop(person);
        let rt = open_fake(&root);
        rt.serve_agent();
        let sh = Shared {
            rt: &rt,
            me: "test-id".into(),
            sock: root.join("no-listener.sock"),
            gates: crate::gate::Gates::default(),
            slots: (Mutex::new(0), Condvar::new()),
            conns: AtomicUsize::new(0),
            calls: AtomicU64::new(0),
            stop: std::sync::Arc::new(AtomicBool::new(false)),
            retiring: AtomicBool::new(false),
            exe: None,
            sock_id: None,
            last: Mutex::new(Instant::now()),
        };
        // (cancelled the update, was refused) of one `stop`
        let resident = |tool: &str, args: &Value| {
            let mut refused = false;
            let cancelled = rt.cancelled_during_update(&id, || {
                let (s, _client) = UnixStream::pair().unwrap();
                let r = call(&sh, &s, &json!({"tool": tool, "args": args}));
                refused = r.get("error").is_some();
            });
            (cancelled, refused)
        };
        let stdio = |tool: &str, args: &Value| {
            let mut out = Vec::new();
            let cancelled = rt.cancelled_during_update(&id, || {
                let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                  "params": {"name": tool, "arguments": args}});
                crate::mcp::serve(&rt, format!("{line}\n").as_bytes(), &mut out).unwrap();
            });
            let r: Value = serde_json::from_slice(&out).unwrap();
            (cancelled, r["result"]["isError"] == true)
        };
        let direct = json!({"env": id});
        let wrapped = json!({"tool": "stop", "args": {"env": id}});
        let calls = [("stop", &direct), ("more_tools", &wrapped)];

        for (tool, args) in calls {
            assert_eq!(resident(tool, args), (false, true), "refused: {tool}");
            assert_eq!(stdio(tool, args), (false, true), "refused, stdio: {tool}");
        }
        let store = crate::grants::Store::new(rt.home());
        let asked = store.requests().unwrap();
        assert_eq!(asked.len(), 1, "{asked:?}");
        store.approve(&asked[0].id).unwrap();
        for (tool, args) in calls {
            assert_eq!(resident(tool, args), (true, false), "allowed: {tool}");
            assert_eq!(stdio(tool, args), (true, false), "allowed, stdio: {tool}");
        }

        drop(sh);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stop_waits_for_in_flight_calls_and_blocks_new_calls_once_stopping() {
        struct StubEngine(PathBuf);
        impl crate::engine::Engine for StubEngine {
            fn name(&self) -> &'static str {
                "none"
            }
            fn install_root(&self) -> &Path {
                &self.0
            }
            fn z_drive(&self) -> Option<PathBuf> {
                None
            }
            fn base_dir(&self, _base: &str) -> crate::error::Result<PathBuf> {
                Err(crate::error::Error::NotFound("no base".into()))
            }
            fn env_dir(&self, id: &str) -> PathBuf {
                self.0.join(id)
            }
            fn run_cmd(
                &self,
                _: &str,
                _: &Path,
                _: &str,
                _: &[OsString],
            ) -> crate::engine::EngineCmd {
                crate::engine::EngineCmd {
                    program: PathBuf::from("/usr/bin/true"),
                    args: vec![],
                    env: vec![],
                }
            }
            fn exec_cmd(&self, _: &Path, _: &str, _: &[OsString]) -> crate::engine::EngineCmd {
                self.run_cmd("", Path::new(""), "", &[])
            }
            fn blocking_dialog(&self, _: &Value) -> Option<String> {
                None
            }
            fn stop_cmd(&self, _: &Path) -> crate::engine::EngineCmd {
                self.run_cmd("", Path::new(""), "", &[])
            }
            fn check(&self) -> crate::error::Result<()> {
                Ok(())
            }
        }

        let root = std::env::temp_dir().join(format!("vmm-ctl-stop-{}", crate::env::new_id()));
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let rt = Runtime::open(
            home,
            Box::new(StubEngine(root.join("engine"))),
            crate::runtime::Helpers::default(),
        )
        .unwrap();
        let sh = Shared {
            rt: &rt,
            me: "test-id".into(),
            sock: root.join("no-listener.sock"),
            gates: crate::gate::Gates::default(),
            slots: (Mutex::new(0), Condvar::new()),
            conns: AtomicUsize::new(0),
            calls: AtomicU64::new(0),
            stop: std::sync::Arc::new(AtomicBool::new(false)),
            retiring: AtomicBool::new(false),
            exe: None,
            sock_id: None,
            last: Mutex::new(Instant::now()),
        };

        let talk = |sh: &Shared<'_>, hello: Value, req: Option<Value>| -> Value {
            let (mut client, server) = UnixStream::pair().unwrap();
            std::thread::scope(|sc| {
                sc.spawn(|| connection(sh, server));
                send(&mut client, &hello).unwrap();
                let mut r = BufReader::new(client.try_clone().unwrap());
                let first = recv(&mut r).unwrap();
                match req {
                    Some(body) => {
                        assert_eq!(first["identity"], "test-id");
                        send(&mut client, &body).unwrap();
                        recv(&mut r).unwrap()
                    }
                    None => first,
                }
            })
        };

        // Non-forced stop while a call slot stays held past 2 s is refused.
        *lk(&sh.slots.0) = 1;
        let refused = talk(
            &sh,
            json!({"proto": PROTO, "kind": "stop", "force": false}),
            None,
        );
        assert_eq!(
            refused["refused"],
            "a command is still running; stop --force ends it"
        );
        assert!(!sh.stop.load(Ordering::SeqCst));

        // Non-forced stop waits for the slot to clear, then marks the controller stopping.
        let stopping = std::thread::scope(|sc| {
            sc.spawn(|| {
                std::thread::sleep(Duration::from_millis(120));
                *lk(&sh.slots.0) = 0;
            });
            talk(
                &sh,
                json!({"proto": PROTO, "kind": "stop", "force": false}),
                None,
            )
        });
        assert_eq!(stopping["stopping"], true);
        assert!(sh.stop.load(Ordering::SeqCst));

        // A call arriving once stopping gets Busy without taking a slot.
        let busy = talk(
            &sh,
            json!({"proto": PROTO, "kind": "call"}),
            Some(json!({"tool": "status", "args": {}})),
        );
        assert_eq!(busy["error"]["kind"], "busy");
        assert_eq!(
            busy["error"]["message"],
            "busy: the controller is stopping; try again"
        );
        assert_eq!(*lk(&sh.slots.0), 0);

        drop(sh);
        drop(rt);
        let _ = std::fs::remove_dir_all(&root);
    }
}

//! Mac file grants, stage 1 (docs/designs/mac-file-grants.md): **sources**, the Mac folders and
//! files the controller itself may read for an agent's `install` and `recipe_run`, and the
//! requests through which an agent asks for one.
//!
//! An agent (the MCP surface) can only ask (`share_request`), list and revoke; the person adds or
//! approves through the CLI (`vmmate share ...`; the status-bar app in stage 3). A source is kept
//! in `<home>/sources.json` and a request in `<home>/share-requests/<id>.json`, outside every
//! environment and every sandbox profile.
//!
//! A source is bound to its folder's volume (UUID) and file id when added: a different folder
//! later at the same path is not that source ("suspended"), and a path is inside a source only
//! when its canonical path, taken from an open descriptor (`F_GETPATH`), is below the source's.

use std::ffi::{CString, OsStr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// How long an agent's request waits for the person.
pub const REQUEST_TTL_MS: u64 = 10 * 60 * 1000;

/// A folder (or file) the controller may read for agents' copies into environments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Source {
    pub id: String,
    /// Canonical path (from `F_GETPATH` of an open descriptor).
    pub path: PathBuf,
    /// Volume UUID of the path's file system ("" when the volume has none).
    pub volume: String,
    /// File id (inode) on that volume.
    pub file_id: u64,
    /// `recipe_run` may write its verified copy here.
    #[serde(default)]
    pub outputs: bool,
    pub added_ms: u64,
    /// "cli" (the person) or "request <id>" (an agent's request the person approved).
    pub via: String,
}

/// An agent's pending request for a source.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: String,
    pub kind: String,
    /// What the agent asked for, and its canonical form when checked.
    pub asked: String,
    pub path: PathBuf,
    pub volume: String,
    pub file_id: u64,
    #[serde(default)]
    pub outputs: bool,
    /// The agent's words: shown to the person as quoted, untrusted text.
    #[serde(default)]
    pub reason: String,
    pub requested_ms: u64,
    pub expires_ms: u64,
    /// A device request's environment (kind "microphone" or "camera"), or a mapped folder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// A mapped folder: read-write (else read-only).
    #[serde(default)]
    pub rw: bool,
    /// A mapped folder: where the environment sees it ("D:".."Y:", or a profile folder name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount: Option<String>,
    /// A clipboard request: "in" (Mac to Windows only) or "both" (design 1.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// An internet request scoped to one launcher vendor's fixed address list (`gog`, `epic`,
    /// `ea`, `battlenet`, `rockstar`, `ubisoft`). `None` means whole internet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SourceFile {
    sources: Vec<Source>,
}

/// A device or capability one environment may use: the microphone or the camera (design 1.4),
/// the Mac clipboard or game controllers (design 1.5), local-network or inbound UDP access,
/// the internet for an agent-created environment (docs/designs/network.md), or letting AI agents
/// use a person-made environment (`"use"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeviceGrant {
    pub id: String,
    pub env: String,
    /// "microphone", "camera", "clipboard", "controllers", "lan", "inbound", "internet", or "use".
    pub kind: String,
    /// The clipboard: "in" (Mac to Windows only; also when missing) or "both".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    /// An internet grant scoped to one launcher vendor (`gog`, `epic`, `ea`, `battlenet`,
    /// `rockstar`, `ubisoft`); never turns on whole internet or another vendor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    pub added_ms: u64,
    /// "cli", "the person", or "request <id>" (an agent's request the person approved).
    pub via: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DeviceFile {
    devices: Vec<DeviceGrant>,
}

/// File next to `device-grants.json` remembering denied `"internet"` and `"use"` requests per
/// environment so agents do not re-prompt after the person said no.
pub const DEVICE_DENIALS_FILE: &str = "device-denials.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DeviceDenial {
    env: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vendor: Option<String>,
    denied_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DenialFile {
    denials: Vec<DeviceDenial>,
}

/// File holding the person's "all agent environments can use the internet" setting
/// (`{"allow": true}`). Absent or unreadable means false (fail closed).
pub const AGENT_NETWORK_FILE: &str = "agent-network.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AgentNetworkFile {
    allow: bool,
}

/// Whether the person has enabled automatic internet access for all agent-created environments
/// (`<home>/agent-network.json`). Absent or unreadable fails closed (`false`).
pub fn agent_internet_setting(home: &Path) -> bool {
    std::fs::read(home.join(AGENT_NETWORK_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<AgentNetworkFile>(&b).ok())
        .is_some_and(|f| f.allow)
}

/// Durably write the person's "all agent environments can use the internet" setting and refresh
/// the policy files of existing agent-created internet environments so running brokers apply
/// the change within a second.
pub fn set_agent_internet_setting(home: &Path, allow: bool) -> Result<bool> {
    Store::new(home).locked(|| {
        let bytes = serde_json::to_vec_pretty(&AgentNetworkFile { allow })
            .map_err(|e| Error::io("serialize agent-network", e.into()))?;
        crate::policy::write_durable(&home.join(AGENT_NETWORK_FILE), &bytes)
    })?;
    crate::runtime::agent_internet_setting_changed(home);
    Ok(allow)
}

/// Which way the Mac clipboard goes in an environment (design 1.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Clipboard {
    /// No Mac clipboard: copy and paste only between the environment's own apps.
    #[default]
    Off,
    /// Windows apps paste what was copied on the Mac; nothing goes back.
    In,
    /// Both ways.
    Both,
}

/// The devices of one environment, computed by the controller for each spawn: the profile
/// allows only these, and the engine gets them as `VMMATE_CAPTURE` (microphone, camera: design
/// 1.4) and `VMMATE_DEVICES` (clipboard, game controllers: design 1.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capture {
    pub mic: bool,
    pub camera: bool,
    pub clipboard: Clipboard,
    pub controllers: bool,
    /// The controller's explicit `VMMATE_GAMEMODE=1` (Game Mode itself is on by default):
    /// with
    /// `controllers`, the game's own process may reach GameController's services, so it can hand
    /// the Home button to the game (policy.rs `GAMEMODE_MACH_NAMES`). Not a grant: the switch, and
    /// only on an engine that ships the game loader (`Engine::game_loader_gate`).
    pub gamemode: bool,
}

impl Capture {
    /// The engine's `VMMATE_DEVICES`: a comma list of "clipboard-in" or "clipboard" (both ways)
    /// and "controllers"; empty for none.
    pub fn devices_value(&self) -> String {
        let mut v = Vec::new();
        match self.clipboard {
            Clipboard::Off => {}
            Clipboard::In => v.push("clipboard-in"),
            Clipboard::Both => v.push("clipboard"),
        }
        if self.controllers {
            v.push("controllers");
        }
        v.join(",")
    }

    /// The engine's value: a comma list of "mic", "camera"; empty for none.
    pub fn env_value(&self) -> String {
        let mut v = Vec::new();
        if self.mic {
            v.push("mic");
        }
        if self.camera {
            v.push("camera");
        }
        v.join(",")
    }
}

/// The device kinds a grant can name.
pub const DEVICE_KINDS: &[&str] = &[
    "microphone",
    "camera",
    "clipboard",
    "controllers",
    "lan",
    "inbound",
    "internet",
    "use",
];

/// The direction a device grant stores: the clipboard's "in" (the default) or "both"; no
/// other kind takes one.
pub(crate) fn device_direction(kind: &str, asked: Option<&str>) -> Result<Option<String>> {
    match (kind, asked) {
        ("clipboard", None | Some("in")) => Ok(Some("in".into())),
        ("clipboard", Some("both")) => Ok(Some("both".into())),
        ("clipboard", Some(d)) => Err(Error::InvalidArgument(format!(
            "clipboard direction {:?}: in (Mac to Windows only) or both",
            untrusted_text(d, 32)
        ))),
        (_, None) => Ok(None),
        (k, Some(_)) => Err(Error::InvalidArgument(format!(
            "{k}: only the clipboard takes a direction"
        ))),
    }
}

/// The vendor a device grant stores: only kind `"internet"` takes a vendor (`epic`, `rockstar`,
/// `ea`, `battlenet`, `gog`, `ubisoft`). `None` on `"internet"` means whole internet.
pub(crate) fn device_vendor(kind: &str, asked: Option<&str>) -> Result<Option<String>> {
    match (kind, asked) {
        ("internet", None) => Ok(None),
        ("internet", Some(v)) => crate::egress::Mode::parse(v)
            .filter(|m| m.is_vendor())
            .map(|m| Some(m.name().to_string()))
            .ok_or_else(|| {
                Error::InvalidArgument(format!(
                    "vendor {:?}: epic, rockstar, ea, battlenet, gog or ubisoft",
                    untrusted_text(v, 32)
                ))
            }),
        (_, None) => Ok(None),
        (k, Some(_)) => Err(Error::InvalidArgument(format!(
            "{k}: only internet takes a vendor"
        ))),
    }
}

/// Whether every byte of `s` is a lower-case ASCII hex digit (`0-9` or `a-f`).
pub(crate) fn is_lower_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

pub(crate) fn valid_env_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && is_lower_hex(id)
}

/// Who asks: the person (CLI) gets the hard rules only; an agent's request also the strict ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    Person,
    Agent,
}

/// What a checked path is.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    pub path: PathBuf,
    pub volume: String,
    pub file_id: u64,
    pub is_dir: bool,
    /// On a network file system (smbfs, nfs, afpfs, webdav, ...).
    pub network: bool,
    /// On a case-sensitive volume.
    pub case_sensitive: bool,
    /// Size in bytes (a regular file; 0 for a folder).
    pub size: u64,
    /// Hard links to it (a regular file with more than one may also live elsewhere).
    pub nlink: u64,
}

/// The places the rules protect: the user's home (from the password database, not `$HOME`)
/// and every vmmate data folder.
#[derive(Debug, Clone)]
pub struct Homes {
    pub user: PathBuf,
    pub vmmate: Vec<PathBuf>,
    /// The password database named the home folder (else every check refuses).
    pub known: bool,
}

impl Homes {
    pub fn current(data_home: &Path) -> Self {
        let found = user_home();
        let known = found.is_some();
        let user = found.unwrap_or_else(|| PathBuf::from("/var/empty"));
        let mut vmmate = vec![canonical_or(data_home), canonical_or(&user.join(".vmmate"))];
        if let Some(v) = std::env::var_os("VMMATE_HOME").filter(|v| !v.is_empty()) {
            vmmate.push(canonical_or(Path::new(&v)));
        }
        vmmate.sort();
        vmmate.dedup();
        Self {
            user: canonical_or(&user),
            vmmate,
            known,
        }
    }
}

fn canonical_or(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The user's home directory from the password database.
pub(crate) fn user_home() -> Option<PathBuf> {
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: zeroed passwd is a valid out buffer.
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: pw, buf (with its length) and out are valid for the call; the strings in pw point
    // into buf, which outlives their use below.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir is a NUL-terminated string inside buf.
    let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
    Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes())))
}

#[cfg(test)]
thread_local! {
    /// Calls of `open_source` on this thread (a test proves a path never got that far).
    static OPEN_SOURCE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Runs once inside this thread's next [`open_source`] that resolves a link, between
    /// the resolution and the open (the race window, deterministically).
    static AFTER_RESOLVE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Open `p` read-only (a person's or an agent's spelling, which may go through links: what
/// counts is what the descriptor names, from `F_GETPATH`), refusing anything but a directory or a
/// regular file.
///
/// A path without links is opened as it is ([`open_plain`]: nothing is resolved). Only when a link
/// (or a `.`/`..`) is on the way is the path resolved (`realpath`, no open), and the resolved path
/// opened the same way: a component swapped for a link after the resolution makes that open
/// fail instead of reaching something else.
pub fn open_source(p: &Path) -> Result<(OwnedFd, Checked)> {
    #[cfg(test)]
    OPEN_SOURCE_CALLS.with(|n| n.set(n.get() + 1));
    let c = CString::new(p.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    if !p.is_absolute() {
        return Err(Error::PolicyViolation(format!(
            "{} is not an absolute path of a folder or a file",
            p.display()
        )));
    }
    if plain(p)
        && let Plain::Opened(fd, checked) = open_plain(p)?
    {
        return Ok((fd, checked));
    }
    let mut buf = vec![0 as libc::c_char; libc::PATH_MAX as usize + 1];
    // SAFETY: c is NUL-terminated; buf holds PATH_MAX + 1 bytes, as realpath requires.
    if unsafe { libc::realpath(c.as_ptr(), buf.as_mut_ptr()) }.is_null() {
        return Err(Error::io_path(
            "resolve",
            p,
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: realpath wrote a NUL-terminated string into buf.
    let real = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) };
    let real = PathBuf::from(OsStr::from_bytes(real.to_bytes()));
    #[cfg(test)]
    if let Some(f) = AFTER_RESOLVE.with(std::cell::Cell::take) {
        f();
    }
    match open_plain(&real)? {
        Plain::Opened(fd, checked) => Ok((fd, checked)),
        Plain::Link => Err(Error::PolicyViolation(format!(
            "{} changed while it was opened (a link appeared on its way)",
            p.display()
        ))),
    }
}

/// Open a stored canonical path (a source's, a request's, a mapped grant's) without resolving
/// anything: a link in any component now (the folder or a parent swapped for one) is refused
/// before it is followed, so it can never lead the controller, or a privacy prompt, elsewhere.
pub(crate) fn open_canonical(p: &Path) -> Result<(OwnedFd, Checked)> {
    if !p.is_absolute() || !plain(p) {
        return Err(Error::PolicyViolation(format!(
            "{} is not a canonical path",
            p.display()
        )));
    }
    match open_plain(p)? {
        Plain::Opened(fd, checked) => Ok((fd, checked)),
        Plain::Link => Err(Error::PolicyViolation(format!(
            "{} has a link on its way: it is no longer the folder or file that was shared",
            p.display()
        ))),
    }
}

/// Only a root and plain names (no `.` or `..`).
fn plain(p: &Path) -> bool {
    p.components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

/// What opening a link-free path found.
enum Plain {
    Opened(OwnedFd, Checked),
    /// A link in some component: nothing was resolved or opened through it.
    Link,
}

/// Open the absolute, plain path `p` without following a link anywhere: its folder with
/// `O_SEARCH | O_NOFOLLOW_ANY`, then its name relative to that descriptor, checked with
/// `fstatat(AT_SYMLINK_NOFOLLOW)` first, so a device or a FIFO (a serial node's open asserts DTR,
/// a tty can become the controlling terminal) is never opened, and opened `O_NOFOLLOW`.
fn open_plain(p: &Path) -> Result<Plain> {
    let low = PathBuf::from(strip_data_volume(p).to_string_lossy().to_ascii_lowercase());
    if low.starts_with("/dev") || low.starts_with("/private/var/run") {
        return Err(Error::PolicyViolation(format!(
            "{} is not an absolute path of a folder or a file",
            p.display()
        )));
    }
    let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
        return open_dir_nofollow_any(p).map(|(fd, c)| Plain::Opened(fd, c));
    };
    let dir = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let n =
        CString::new(name.as_bytes()).map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // O_SEARCH: the folder needs only search permission, as a lookup by path does (a folder
    // the person cannot list may still hold what they share).
    // SAFETY: dir is NUL-terminated.
    let dfd = unsafe {
        libc::open(
            dir.as_ptr(),
            libc::O_SEARCH | libc::O_CLOEXEC | O_NOFOLLOW_ANY,
        )
    };
    if dfd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ELOOP) {
            return Ok(Plain::Link);
        }
        return Err(Error::io_path("open", parent, e));
    }
    // SAFETY: just opened, owned here.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: dfd is an open directory, n NUL-terminated, st a local out-buffer.
    if unsafe {
        libc::fstatat(
            dfd.as_raw_fd(),
            n.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(Error::io_path("stat", p, std::io::Error::last_os_error()));
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFLNK => return Ok(Plain::Link),
        libc::S_IFDIR | libc::S_IFREG => {}
        _ => {
            return Err(Error::PolicyViolation(format!(
                "{} is neither a folder nor a regular file",
                p.display()
            )));
        }
    }
    // SAFETY: dfd is an open directory, n NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dfd.as_raw_fd(),
            n.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ELOOP) {
            return Ok(Plain::Link);
        }
        return Err(Error::io_path("open", p, e));
    }
    // SAFETY: fd was just opened and is owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let checked = describe(&fd)?;
    Ok(Plain::Opened(fd, checked))
}

/// Open source `s` by its canonical path (no link in any component), check it is still the
/// folder or file that was shared, then walk `rest` below it with `openat(O_NOFOLLOW)`.
fn open_in_source(s: &Source, rest: &[&OsStr]) -> Result<(OwnedFd, Checked)> {
    let c = CString::new(s.path.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
    // SAFETY: c is NUL-terminated.
    let fd = unsafe { libc::open(c.as_ptr(), flags | O_NOFOLLOW_ANY) };
    if fd < 0 {
        return Err(Error::io_path(
            "open",
            &s.path,
            std::io::Error::last_os_error(),
        ));
    }
    // SAFETY: just opened, owned here.
    let cur = unsafe { OwnedFd::from_raw_fd(fd) };
    let root = describe(&cur)?;
    if root.path != s.path || root.volume != s.volume || root.file_id != s.file_id {
        return Err(Error::NeedsGrant(format!(
            "{} is no longer the folder that was shared",
            s.path.display()
        )));
    }
    let cur = walk_below(cur, &s.path, rest)?;
    let checked = describe(&cur)?;
    Ok((cur, checked))
}

/// Walk `rest` below the open folder `cur` with `fstatat` + `openat(O_NOFOLLOW)`: a link, a
/// device or a FIFO on the way is refused (`base` names `cur` in messages).
fn walk_below(mut cur: OwnedFd, base: &Path, rest: &[&OsStr]) -> Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
    for name in rest {
        let n = CString::new(name.as_bytes())
            .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
        // SAFETY: zeroed stat is a valid out buffer; cur is an open directory, n NUL-terminated.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `cur` is an open directory, `n` NUL-terminated, `st` a local out-buffer
        if unsafe {
            libc::fstatat(
                cur.as_raw_fd(),
                n.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(Error::io_path(
                "stat",
                Path::new(name),
                std::io::Error::last_os_error(),
            ));
        }
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            return Err(Error::PolicyViolation(format!(
                "{} is a link inside {}: an agent's path never goes through one",
                Path::new(name).display(),
                base.display()
            )));
        }
        if kind != libc::S_IFDIR && kind != libc::S_IFREG {
            return Err(Error::PolicyViolation(format!(
                "{} is neither a folder nor a regular file",
                Path::new(name).display()
            )));
        }
        // SAFETY: cur is an open directory; n NUL-terminated.
        let next = unsafe { libc::openat(cur.as_raw_fd(), n.as_ptr(), flags | libc::O_NOFOLLOW) };
        if next < 0 {
            return Err(Error::io_path(
                "open",
                Path::new(name),
                std::io::Error::last_os_error(),
            ));
        }
        // SAFETY: just opened, owned here.
        cur = unsafe { OwnedFd::from_raw_fd(next) };
    }
    Ok(cur)
}

/// Open `src` strictly inside the folder `root` (bottle import's `within`): `root` itself is
/// opened without following a link in any component (O_NOFOLLOW_ANY, so it is never resolved
/// by path first), then `src`'s components below it are opened one at a time from that
/// descriptor with O_NOFOLLOW. A component swapped for a link at any point after the caller's
/// check makes the open fail. Returns the source and the folder as their descriptors name them.
pub fn open_within(root: &Path, src: &Path) -> Result<(OwnedFd, Checked, Checked)> {
    use std::path::Component;
    let (rfd, rc) = open_dir_nofollow_any(root)?;
    let rel = src.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!(
            "{} is not inside {}",
            src.display(),
            root.display()
        ))
    })?;
    let mut rest: Vec<&OsStr> = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => rest.push(n),
            _ => {
                return Err(Error::PolicyViolation(format!(
                    "{}: only plain names below {}",
                    src.display(),
                    root.display()
                )));
            }
        }
    }
    let fd = if rest.is_empty() {
        rfd.try_clone().map_err(|e| Error::io("dup", e))?
    } else {
        walk_below(rfd, root, &rest)?
    };
    let checked = describe(&fd)?;
    Ok((fd, checked, rc))
}

/// Open the folder `p` (absolute) without following a link in any of its components.
pub fn open_dir_nofollow_any(p: &Path) -> Result<(OwnedFd, Checked)> {
    if !p.is_absolute() {
        return Err(Error::PolicyViolation(format!(
            "{} is not an absolute path",
            p.display()
        )));
    }
    let c = CString::new(p.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // SAFETY: c is NUL-terminated.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK
                | O_NOFOLLOW_ANY,
        )
    };
    if fd < 0 {
        return Err(Error::PolicyViolation(format!(
            "{} could not be opened as a folder without following a link: {}",
            p.display(),
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: just opened, owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let d = describe(&fd)?;
    Ok((fd, d))
}
/// The first regular file with more than one hard link in the folder open as `dir` (walked
/// without following links), if any: a folder an agent installs may not carry one (each may
/// also live outside the source, a key file linked in).
pub fn find_hard_link(dir: &OwnedFd) -> Result<Option<PathBuf>> {
    fn walk(dir: &OwnedFd, at: &Path, budget: &mut u32, depth: u32) -> Result<Option<PathBuf>> {
        // fail closed: anything the walk cannot look at is refused, never skipped
        let refuse = |what: &Path, e: std::io::Error| -> Result<Option<PathBuf>> {
            Err(Error::PolicyViolation(format!(
                "{} could not be checked for hard links: {e}",
                what.display()
            )))
        };
        if depth > 64 {
            return Err(Error::PolicyViolation(format!(
                "{} is nested more than 64 folders deep",
                at.display()
            )));
        }
        for n in crate::guestfs::list_at(dir, at)? {
            *budget = budget.saturating_sub(1);
            if *budget == 0 {
                return Err(Error::PolicyViolation(format!(
                    "{} has too many entries to check",
                    at.display()
                )));
            }
            let here = at.join(OsStr::from_bytes(n.as_bytes()));
            // SAFETY: zeroed stat is a valid out buffer; dir open; n NUL-terminated.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `dir` is open, `n` NUL-terminated, `st` a local out-buffer
            let rc = unsafe {
                libc::fstatat(
                    dir.as_raw_fd(),
                    n.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc != 0 {
                return refuse(&here, std::io::Error::last_os_error());
            }
            match st.st_mode & libc::S_IFMT {
                libc::S_IFREG if st.st_nlink > 1 => return Ok(Some(here)),
                libc::S_IFDIR => {
                    // SAFETY: dir open; n NUL-terminated.
                    let fd = unsafe {
                        libc::openat(
                            dir.as_raw_fd(),
                            n.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    };
                    if fd < 0 {
                        return refuse(&here, std::io::Error::last_os_error());
                    }
                    // SAFETY: just opened, owned here.
                    let sub = unsafe { OwnedFd::from_raw_fd(fd) };
                    if let Some(found) = walk(&sub, &here, budget, depth + 1)? {
                        return Ok(Some(found));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }
    let mut budget = 2_000_000;
    walk(dir, Path::new(""), &mut budget, 0)
}

/// (device, inode) of an open descriptor.
pub fn fd_id(fd: &OwnedFd) -> Result<(u64, u64)> {
    // SAFETY: zeroed stat is a valid out buffer; fd is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; `st` a local out-buffer
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(Error::io("fstat", std::io::Error::last_os_error()));
    }
    Ok((st.st_dev as u64, st.st_ino))
}

/// <sys/fcntl.h> O_NOFOLLOW_ANY (macOS 11): no symbolic link in any component of the path.
pub(crate) const O_NOFOLLOW_ANY: libc::c_int = 0x2000_0000;

/// `p` without the `/System/Volumes/Data` firmlink prefix (F_GETPATH may name the data volume).
pub fn strip_data_volume(p: &Path) -> PathBuf {
    match p.strip_prefix("/System/Volumes/Data") {
        Ok(r) if p != Path::new("/System/Volumes/Data") => Path::new("/").join(r),
        _ => p.to_path_buf(),
    }
}

/// Whether `p` is `root` or below it, both canonical; the data-volume firmlink prefix ignored, and
/// ASCII case too unless the volume is case-sensitive.
pub fn path_within(p: &Path, root: &Path, case_sensitive: bool) -> bool {
    let (p, root) = (strip_data_volume(p), strip_data_volume(root));
    if case_sensitive {
        return p.starts_with(&root);
    }
    let lc = |x: &Path| PathBuf::from(x.to_string_lossy().to_ascii_lowercase());
    lc(&p).starts_with(lc(&root))
}

/// Canonical path, volume and file id of an open descriptor.
pub fn describe(fd: &OwnedFd) -> Result<Checked> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: F_GETPATH writes at most MAXPATHLEN bytes into buf, which is larger.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
        return Err(Error::io("F_GETPATH", std::io::Error::last_os_error()));
    }
    let n = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let path = PathBuf::from(OsStr::from_bytes(&buf[..n]));
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; st is a valid out pointer.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(Error::io("fstat", std::io::Error::last_os_error()));
    }
    let kind = st.st_mode & libc::S_IFMT;
    if kind != libc::S_IFDIR && kind != libc::S_IFREG {
        return Err(Error::PolicyViolation(format!(
            "{} is neither a folder nor a regular file",
            path.display()
        )));
    }
    // SAFETY: zeroed statfs is a valid out buffer; fd is open.
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; `sf` a local out-buffer
    let network = if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut sf) } == 0 {
        // SAFETY: f_fstypename is NUL-terminated.
        let t = unsafe { std::ffi::CStr::from_ptr(sf.f_fstypename.as_ptr()) };
        (sf.f_flags & libc::MNT_LOCAL as u32) == 0
            || matches!(
                t.to_bytes(),
                b"smbfs" | b"nfs" | b"afpfs" | b"webdav" | b"ftp" | b"cifs"
            )
    } else {
        true
    };
    // SAFETY: fd is open.
    // (an error or "unknown" counts as case-sensitive: refused for agents)
    let case_sensitive = unsafe { libc::fpathconf(fd.as_raw_fd(), libc::_PC_CASE_SENSITIVE) } != 0;
    Ok(Checked {
        volume: volume_uuid(fd).unwrap_or_default(),
        file_id: st.st_ino,
        is_dir: kind == libc::S_IFDIR,
        size: if kind == libc::S_IFREG {
            st.st_size as u64
        } else {
            0
        },
        nlink: st.st_nlink as u64,
        network,
        case_sensitive,
        path,
    })
}

/// The UUID of the volume holding `fd` (getattrlist ATTR_VOL_UUID on its mount point).
fn volume_uuid(fd: &OwnedFd) -> Option<String> {
    // SAFETY: zeroed statfs is a valid out buffer; fd is open.
    let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; `sf` a local out-buffer
    if unsafe { libc::fstatfs(fd.as_raw_fd(), &mut sf) } != 0 {
        return None;
    }
    #[repr(C)]
    struct Out {
        len: u32,
        uuid: [u8; 16],
    }
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_VOL_INFO: u32 = 0x8000_0000;
    const ATTR_VOL_UUID: u32 = 0x0004_0000;
    let mut al = libc::attrlist {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: ATTR_VOL_INFO | ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut out = Out {
        len: 0,
        uuid: [0; 16],
    };
    // SAFETY: f_mntonname is NUL-terminated; al and out are valid for the call.
    let rc = unsafe {
        libc::getattrlist(
            sf.f_mntonname.as_ptr(),
            (&mut al as *mut libc::attrlist).cast(),
            (&mut out as *mut Out).cast(),
            std::mem::size_of::<Out>(),
            0,
        )
    };
    if rc != 0 || (out.len as usize) < std::mem::size_of::<Out>() {
        return None;
    }
    Some(out.uuid.iter().map(|b| format!("{b:02x}")).collect())
}

/// Is `inner` `outer` or below it (component-wise, exact): containment in a source, which
/// fails closed if the case differs.
fn within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer)
}

/// [`within`] ignoring ASCII case, for the refusal rules: on a case-insensitive volume
/// `~/library` is `~/Library`, so a refusal must not depend on the spelling.
pub(crate) fn within_ci(inner: &Path, outer: &Path) -> bool {
    let low = |p: &Path| PathBuf::from(p.to_string_lossy().to_ascii_lowercase());
    low(inner).starts_with(low(outer))
}

/// The rules of docs/designs/mac-file-grants.md 2.2 for a canonical path. Hard rules for
/// everyone; an agent's request (and later, mapped grants) also gets the strict ones.
pub fn check_rules(c: &Checked, asker: Asker, homes: &Homes) -> Result<()> {
    // The data volume's spelling of a path is the same place (firmlinks): judge one form.
    let stripped = c
        .path
        .strip_prefix("/System/Volumes/Data")
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
        .map(|r| Path::new("/").join(r));
    let p = stripped.as_ref().unwrap_or(&c.path);
    let refuse = |why: &str| {
        Err(Error::PolicyViolation(format!(
            "{} cannot be shared: {why}",
            p.display()
        )))
    };
    if p.components().any(|x| x == Component::ParentDir) || !p.is_absolute() {
        return refuse("not a canonical path");
    }
    if !homes.known {
        return refuse("your home folder is unknown");
    }
    // Hard: never the whole disk, all users, the home folder, or anything holding a vmmate
    // data folder (other environments, keys, the grant stores).
    for top in [
        "/",
        "/users",
        "/volumes",
        "/system",
        "/private",
        "/library",
        "/applications",
    ] {
        if p.to_string_lossy().to_ascii_lowercase() == top {
            return refuse("too wide");
        }
    }
    // The home folder also lives at /System/Volumes/Data/<home>.
    let data_home =
        Path::new("/System/Volumes/Data").join(homes.user.strip_prefix("/").unwrap_or(&homes.user));
    if within_ci(&homes.user, p) || within_ci(&data_home, p) {
        return refuse("it is (or holds) your home folder");
    }
    if p.components().count() == 3 && within_ci(p, Path::new("/Volumes")) {
        return refuse("it is a whole volume");
    }
    for v in &homes.vmmate {
        if within_ci(v, p) {
            return refuse("it holds VMMate's data folder");
        }
        // Other environments, the grant stores and run records: never, for anyone.
        if within_ci(p, v) {
            return refuse("it is inside VMMate's data folder");
        }
    }
    // Hard: secrets anywhere.
    let secret = p.components().any(|x| match x {
        Component::Normal(n) => {
            let n = n.to_string_lossy().to_ascii_lowercase();
            matches!(n.as_str(), ".ssh" | ".gnupg" | ".aws" | "keychains")
        }
        _ => false,
    });
    if secret {
        return refuse("it is or is inside a folder of keys");
    }
    if asker == Asker::Person {
        return Ok(());
    }
    // Strict (agents): only below the home folder or on an external volume's folder, never
    // ~/Library or a dot folder of the home; not on a network or case-sensitive volume in v1
    // (the sandbox's case-insensitive matching could over-grant a sibling there).
    if c.network {
        return refuse("it is on a network volume (not in this version)");
    }
    if c.case_sensitive {
        return refuse("it is on a case-sensitive volume (not in this version)");
    }
    if within_ci(p, &homes.user) {
        let rest: PathBuf = p
            .components()
            .skip(homes.user.components().count())
            .collect();
        let first = rest.components().next();
        return match first {
            Some(Component::Normal(n)) if n.eq_ignore_ascii_case("Library") => {
                refuse("it is inside ~/Library")
            }
            Some(Component::Normal(n)) if n.as_bytes().starts_with(b".") => {
                refuse("it is inside a hidden folder of your home")
            }
            Some(Component::Normal(_)) => Ok(()),
            _ => refuse("too wide"),
        };
    }
    if within_ci(p, Path::new("/Volumes")) {
        let mut it = p.components().skip(2);
        let vol = it.next();
        let below = it.next();
        return match (vol, below) {
            (Some(Component::Normal(v)), Some(_))
                if !v
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .contains("timemachine")
                    && !v.as_bytes().starts_with(b".")
                    && !Path::new("/Volumes")
                        .join(v)
                        .join("Backups.backupdb")
                        .exists() =>
            {
                Ok(())
            }
            _ => refuse("only a folder on an external volume, not a volume or a backup"),
        };
    }
    refuse("only something in your home folder or on an external volume can be shared")
}

/// Text an agent wrote, made safe to show the person: control, bidi, invisible characters and
/// double quotes become `\u{..}` escapes so quoted untrusted text cannot close its quote or spoof
/// layout, at most `max` characters.
pub fn untrusted_text(s: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in s.chars().take(max) {
        let c = ch as u32;
        let hidden = ch.is_control()
            || ch == '"'
            || c == 0x00AD
            || c == 0x061C
            || (0x200B..=0x200F).contains(&c)
            || (0x2028..=0x202E).contains(&c)
            || (0x2060..=0x2069).contains(&c)
            || c == 0xFEFF;
        if hidden {
            out.push_str(&format!("\\u{{{c:04x}}}"));
        } else {
            out.push(ch);
        }
    }
    out
}

/// What an agent may ask for, by spelling alone: absolute, no `..`, inside the home folder (not
/// `~/Library` or a dot folder) or below a volume under /Volumes; never /dev, /net or /Network.
pub(crate) fn agent_spelling_ok(p: &Path, homes: &Homes) -> bool {
    if !homes.known || !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let norm: PathBuf = p.components().collect();
    if within_ci(&norm, &homes.user) {
        return match norm.components().nth(homes.user.components().count()) {
            Some(Component::Normal(n)) => {
                !n.eq_ignore_ascii_case("Library") && !n.as_bytes().starts_with(b".")
            }
            _ => false,
        };
    }
    if within_ci(&norm, Path::new("/Volumes")) {
        return matches!(
            (norm.components().nth(2), norm.components().nth(3)),
            (Some(Component::Normal(v)), Some(_)) if !v.as_bytes().starts_with(b".")
        );
    }
    false
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn new_id(prefix: &str) -> String {
    let mut b = [0u8; 8];
    // SAFETY: b is valid for 8 bytes.
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    format!(
        "{prefix}-{}",
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    )
}

/// The stores under a vmmate data folder.
pub struct Store {
    pub(crate) home: PathBuf,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
        }
    }

    fn sources_path(&self) -> PathBuf {
        self.home.join("sources.json")
    }

    fn requests_dir(&self) -> PathBuf {
        self.home.join("share-requests")
    }

    /// Hold the store lock (`<home>/sources.lock`, flock) around a read-modify-write, so a
    /// revoke racing an add or an approval in another process is never lost.
    pub(crate) fn locked<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        std::fs::create_dir_all(&self.home).map_err(|e| Error::io_path("create", &self.home, e))?;
        let lp = self.home.join("sources.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lp)
            .map_err(|e| Error::io_path("open", &lp, e))?;
        // SAFETY: the descriptor is open for the duration; the lock goes with it on drop.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(Error::io_path("lock", &lp, std::io::Error::last_os_error()));
        }
        f()
    }

    /// For an agent, before the path is opened at all: is `p` (absolute, as the agent wrote it,
    /// without `..`) inside an active source by its spelling? Nothing outside what the person
    /// shared is opened or even looked up, so an agent can neither probe Mac paths (exists,
    /// symlink targets, true case) nor make the controller touch them. The full check on the
    /// opened descriptor ([`Store::require`]) follows.
    pub fn agent_pregate(&self, p: &Path, need_outputs: bool) -> Result<()> {
        let lexical_ok =
            p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir));
        if lexical_ok {
            let norm: PathBuf = p.components().collect();
            for s in self.sources()? {
                if (!need_outputs || s.outputs) && within_ci(&norm, &s.path) {
                    return Ok(());
                }
            }
        }
        Err(self.needs_grant(p, need_outputs))
    }

    /// Open `p` for an agent: absolute, without `..`, and either inside `<home>/handin` (when
    /// `!need_outputs`) or inside an active source by its spelling. The hand-in folder and every
    /// source folder are opened without following a link in any component, and components below
    /// are walked one at a time with `openat(O_NOFOLLOW)`, so a link anywhere is refused rather
    /// than followed, and nothing outside hand-in or a source is ever opened or looked up. A
    /// component is never opened unless it is a folder or a regular file (`fstatat` without
    /// following). A file with other hard links is refused (it may also live outside).
    pub fn open_for_agent(&self, p: &Path, need_outputs: bool) -> Result<(OwnedFd, Checked)> {
        let lexical_ok =
            p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir));
        if !lexical_ok {
            return Err(self.needs_grant(p, need_outputs));
        }
        let norm: PathBuf = p.components().collect();
        if !need_outputs {
            let handin_given: PathBuf = crate::agent::handin_dir(&self.home).components().collect();
            let handin_canon: PathBuf = canonical_or(&self.home)
                .join("handin")
                .components()
                .collect();
            let matched_root = if within_ci(&norm, &handin_canon) {
                Some(&handin_canon)
            } else if within_ci(&norm, &handin_given) {
                Some(&handin_given)
            } else {
                None
            };
            if let Some(root) = matched_root {
                let rest: Vec<&OsStr> = norm
                    .components()
                    .skip(root.components().count())
                    .filter_map(|c| match c {
                        Component::Normal(n) => Some(n),
                        _ => None,
                    })
                    .collect();
                if rest.is_empty() {
                    return Err(Error::PolicyViolation(format!(
                        "{} is the hand-in folder itself: name a file or folder inside it",
                        p.display()
                    )));
                }
                let mut rebased = handin_canon.clone();
                for name in rest {
                    rebased.push(name);
                }
                let (fd, c, root_checked) = open_within(&handin_canon, &rebased)?;
                if c.path == root_checked.path {
                    return Err(Error::PolicyViolation(format!(
                        "{} is the hand-in folder itself: name a file or folder inside it",
                        p.display()
                    )));
                }
                if !c.is_dir && c.nlink > 1 {
                    return Err(Error::PolicyViolation(format!(
                        "{} has other hard links: not read for an agent",
                        p.display()
                    )));
                }
                return Ok((fd, c));
            }
        }
        let homes = Homes::current(&self.home);
        let mut refused: Option<Error> = None;
        for s in self.sources()? {
            if (need_outputs && !s.outputs) || !within_ci(&norm, &s.path) {
                continue;
            }
            let rest: Vec<&OsStr> = norm
                .components()
                .skip(s.path.components().count())
                .filter_map(|c| match c {
                    Component::Normal(n) => Some(n),
                    _ => None,
                })
                .collect();
            match open_in_source(&s, &rest) {
                Ok((fd, c)) => {
                    // The object must be exactly the path the agent named (its real spelling):
                    // recipe_run later reads and writes by that path, so a case variant on a
                    // case-sensitive volume, or any other spelling, could name something else.
                    if c.path != norm {
                        return Err(Error::PolicyViolation(format!(
                            "{} is not the real path of what it names ({}): give the real path",
                            p.display(),
                            c.path.display()
                        )));
                    }
                    check_rules(&c, Asker::Person, &homes)?;
                    if !c.is_dir && c.nlink > 1 {
                        return Err(Error::PolicyViolation(format!(
                            "{} has other hard links: not read for an agent",
                            p.display()
                        )));
                    }
                    return Ok((fd, c));
                }
                Err(e @ Error::PolicyViolation(_)) => refused = refused.or(Some(e)),
                Err(_) => {}
            }
        }
        Err(refused.unwrap_or_else(|| self.needs_grant(p, need_outputs)))
    }

    fn needs_grant(&self, p: &Path, need_outputs: bool) -> Error {
        if need_outputs {
            Error::NeedsGrant(format!(
                "{} is not inside a folder the user has shared with VMMate for outputs (give its \
                 real path, not one through a link). Ask with share_request {{\"kind\": \"source\", \
                 \"path\": \"<folder>\", \"outputs\": true, \"reason\": \"...\"}} and wait: only \
                 the user can approve it, agents must not run `vmmate share` themselves",
                p.display(),
            ))
        } else {
            Error::NeedsGrant(format!(
                "{} is not inside a folder the user has shared with VMMate (give its real path, \
                 not one through a link). Either copy it into the hand-in folder {} (that is \
                 allowed) and use that path, or ask with share_request {{\"kind\": \"source\", \
                 \"path\": \"<folder>\", \"reason\": \"...\"}} and wait: only the user can \
                 approve it, agents must not run `vmmate share` themselves",
                p.display(),
                crate::agent::handin_dir(&self.home).display(),
            ))
        }
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        match std::fs::read(self.sources_path()) {
            Ok(b) => Ok(serde_json::from_slice::<SourceFile>(&b)
                .map_err(|e| Error::io("parse sources.json", e.into()))?
                .sources),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(Error::io_path("read", &self.sources_path(), e)),
        }
    }

    fn save_sources(&self, s: Vec<Source>) -> Result<()> {
        std::fs::create_dir_all(&self.home).map_err(|e| Error::io_path("create", &self.home, e))?;
        let bytes = serde_json::to_vec_pretty(&SourceFile { sources: s })
            .map_err(|e| Error::io("serialize sources", e.into()))?;
        crate::policy::write_durable(&self.sources_path(), &bytes)
    }

    /// The person adds a source (CLI). Returns it, or the existing one for that folder.
    pub fn add_source(&self, p: &Path, outputs: bool, via: &str) -> Result<Source> {
        let (_fd, c) = open_source(p)?;
        check_rules(&c, Asker::Person, &Homes::current(&self.home))?;
        self.insert(c, outputs, via)
    }

    fn insert(&self, c: Checked, outputs: bool, via: &str) -> Result<Source> {
        self.locked(|| self.insert_locked(c, outputs, via))
    }

    fn insert_locked(&self, c: Checked, outputs: bool, via: &str) -> Result<Source> {
        let mut all = self.sources()?;
        if let Some(s) = all.iter_mut().find(|s| s.path == c.path) {
            s.volume = c.volume;
            s.file_id = c.file_id;
            s.outputs |= outputs;
            let s = s.clone();
            self.save_sources(all)?;
            return Ok(s);
        }
        let s = Source {
            id: new_id("src"),
            path: c.path,
            volume: c.volume,
            file_id: c.file_id,
            outputs,
            added_ms: now_ms(),
            via: via.into(),
        };
        all.push(s.clone());
        self.save_sources(all)?;
        Ok(s)
    }

    fn devices_path(&self) -> PathBuf {
        self.home.join("device-grants.json")
    }

    fn denials_path(&self) -> PathBuf {
        self.home.join(DEVICE_DENIALS_FILE)
    }

    /// Every device grant.
    pub fn devices(&self) -> Result<Vec<DeviceGrant>> {
        match std::fs::read(self.devices_path()) {
            Ok(b) => Ok(serde_json::from_slice::<DeviceFile>(&b)
                .map_err(|e| Error::io("parse device-grants.json", e.into()))?
                .devices),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(Error::io_path("read", &self.devices_path(), e)),
        }
    }

    fn save_devices(&self, d: Vec<DeviceGrant>) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&DeviceFile { devices: d })
            .map_err(|e| Error::io("serialize device grants", e.into()))?;
        crate::policy::write_durable(&self.devices_path(), &bytes)
    }

    fn denials(&self) -> Result<Vec<DeviceDenial>> {
        match std::fs::read(self.denials_path()) {
            Ok(b) => Ok(serde_json::from_slice::<DenialFile>(&b)
                .map_err(|e| Error::io("parse device-denials.json", e.into()))?
                .denials),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(Error::io_path("read", &self.denials_path(), e)),
        }
    }

    fn save_denials(&self, denials: Vec<DeviceDenial>) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&DenialFile { denials })
            .map_err(|e| Error::io("serialize device denials", e.into()))?;
        crate::policy::write_durable(&self.denials_path(), &bytes)
    }

    fn record_denial_locked(&self, env: &str, kind: &str, vendor: Option<&str>) -> Result<()> {
        let mut all = self.denials()?;
        if let Some(d) = all
            .iter_mut()
            .find(|d| d.env == env && d.kind == kind && d.vendor.as_deref() == vendor)
        {
            d.denied_ms = now_ms();
        } else {
            all.push(DeviceDenial {
                env: env.into(),
                kind: kind.into(),
                vendor: vendor.map(str::to_string),
                denied_ms: now_ms(),
            });
        }
        self.save_denials(all)
    }

    fn clear_denial_locked(&self, env: &str, kind: &str, vendor: Option<&str>) -> Result<()> {
        let mut all = self.denials()?;
        let n = all.len();
        all.retain(|d| !(d.env == env && d.kind == kind && d.vendor.as_deref() == vendor));
        if all.len() != n {
            self.save_denials(all)?;
        }
        Ok(())
    }

    /// Whether environment `env` holds a device grant of `kind` (for `"internet"`, whole-internet
    /// only, never a vendor-scoped grant). An unreadable store grants none (fail closed).
    pub fn has_device(&self, env: &str, kind: &str) -> bool {
        self.devices()
            .unwrap_or_default()
            .iter()
            .any(|d| d.env == env && d.kind == kind && d.vendor.is_none())
    }

    /// Whether environment `env` holds an `"internet"` grant scoped specifically to `vendor`.
    /// A whole-internet grant or another vendor's grant never counts.
    pub fn has_vendor_grant(&self, env: &str, vendor: &str) -> bool {
        self.devices()
            .unwrap_or_default()
            .iter()
            .any(|d| d.env == env && d.kind == "internet" && d.vendor.as_deref() == Some(vendor))
    }

    /// Remove any device grant of `kind` (with no vendor) for environment `env` (used when the
    /// person turns an agent-created environment's internet off). Returns whether a grant was
    /// removed.
    pub fn remove_device(&self, env: &str, kind: &str) -> Result<bool> {
        self.remove_device_vendor(env, kind, None)
    }

    /// Remove any device grant matching `(env, kind, vendor)`. Returns whether a grant was removed.
    pub(crate) fn remove_device_vendor(
        &self,
        env: &str,
        kind: &str,
        vendor: Option<&str>,
    ) -> Result<bool> {
        self.locked(|| {
            let mut all = self.devices()?;
            let n = all.len();
            all.retain(|d| !(d.env == env && d.kind == kind && d.vendor.as_deref() == vendor));
            let removed = all.len() != n;
            if removed {
                self.save_devices(all)?;
            }
            Ok(removed)
        })
    }

    /// Verify that `env` is eligible for an `"internet"` (or vendor-scoped `"internet"`) grant:
    /// never on the always-offline list (or when the list is unreadable), created by an agent,
    /// and matching the environment's egress / wanted egress mode. A person-made environment is
    /// refused with [`Error::PolicyViolation`] (agents ask with kind `"use"` instead), and
    /// incompatible egress modes are refused with [`Error::InvalidArgument`].
    fn check_internet_grant_env(&self, env: &str, vendor: Option<&str>) -> Result<()> {
        if !valid_env_id(env) {
            return Err(Error::NotFound(format!("environment {env:?}")));
        }
        let p = self.home.join("envs").join(format!("{env}.json"));
        let bytes =
            std::fs::read(&p).map_err(|_| Error::NotFound(format!("environment {env:?}")))?;
        let meta: Value = serde_json::from_slice(&bytes)
            .map_err(|e| Error::io_path("parse", &p, std::io::Error::other(e)))?;
        let base = meta.get("base").and_then(Value::as_str).unwrap_or("");
        let recipe = meta.get("recipe").and_then(Value::as_str);
        if crate::runtime::always_offline_at(&self.home, base, recipe) {
            return Err(crate::runtime::always_offline_refused(&self.home, base));
        }
        let agent_created = meta
            .get("agent_created")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !agent_created {
            return Err(Error::PolicyViolation(format!(
                "environment {env} is the person's; the internet grant applies only to agent-created environments (use kind \"use\" to ask to use a person's environment)"
            )));
        }
        let egress = meta.get("egress").and_then(Value::as_str);
        let wanted = meta.get("wanted_egress").and_then(Value::as_str);
        match vendor {
            None => match egress {
                None | Some("internet") => Ok(()),
                Some(other) => Err(Error::InvalidArgument(format!(
                    "environment {env} uses egress {other:?}, which has no internet grant"
                ))),
            },
            Some(v) => match (egress, wanted) {
                (Some(e), _) if e == v => Ok(()),
                (None, None) => Ok(()),
                (None, Some(w)) if w == v => Ok(()),
                (Some(other), _) => Err(Error::InvalidArgument(format!(
                    "environment {env} uses egress {other:?}, not {v:?}"
                ))),
                (None, Some(other)) => Err(Error::InvalidArgument(format!(
                    "environment {env} wants egress {other:?}, not {v:?}"
                ))),
            },
        }
    }

    /// Verify that `env` is eligible for a `"use"` grant: only person-made environments need one.
    /// An agent-created environment is refused with [`Error::InvalidArgument`] because agents may
    /// already use environments they created.
    fn check_use_grant_env(&self, env: &str) -> Result<()> {
        if !valid_env_id(env) {
            return Err(Error::NotFound(format!("environment {env:?}")));
        }
        let p = self.home.join("envs").join(format!("{env}.json"));
        let bytes =
            std::fs::read(&p).map_err(|_| Error::NotFound(format!("environment {env:?}")))?;
        let meta: Value = serde_json::from_slice(&bytes)
            .map_err(|e| Error::io_path("parse", &p, std::io::Error::other(e)))?;
        let agent_created = meta
            .get("agent_created")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if agent_created {
            return Err(Error::InvalidArgument(format!(
                "environment {env} was created by an agent; the \"use\" grant is not needed for it"
            )));
        }
        Ok(())
    }

    /// The capture devices environment `env` holds. A store that cannot be read grants none.
    pub fn capture_for(&self, env: &str) -> Capture {
        let mut c = Capture::default();
        for d in self.devices().unwrap_or_default() {
            if d.env == env {
                match d.kind.as_str() {
                    "microphone" => c.mic = true,
                    "camera" => c.camera = true,
                    // anything but "both" is the narrower direction
                    "clipboard" => {
                        c.clipboard = if d.direction.as_deref() == Some("both") {
                            Clipboard::Both
                        } else {
                            Clipboard::In
                        }
                    }
                    "controllers" => c.controllers = true,
                    _ => {}
                }
            }
        }
        c
    }

    /// The network grants of an `internet` environment (docs/designs/network.md "Grants"):
    /// (LAN, inbound). A store that cannot be read grants neither.
    pub fn net_grants_for(&self, env: &str) -> (bool, bool) {
        let all = self.devices().unwrap_or_default();
        let has = |k: &str| all.iter().any(|d| d.env == env && d.kind == k);
        (has("lan"), has("inbound"))
    }

    /// The person grants environment `env` a device (CLI, after confirming at a terminal; the
    /// status-bar app in stage 3). Never reachable over MCP. `direction` is the clipboard's
    /// ("in" when None); granting the clipboard again with the other direction changes it.
    pub fn add_device(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        via: &str,
    ) -> Result<DeviceGrant> {
        self.add_device_narrowing(env, kind, direction, via)
            .map(|(d, _)| d)
    }

    /// [`Store::add_device`], also saying whether it narrowed a grant the environment held (the
    /// clipboard from both ways to Mac to Windows only), decided under the store's lock: then
    /// access ends now, as with a revoke (the caller stops the environment).
    pub fn add_device_narrowing(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        via: &str,
    ) -> Result<(DeviceGrant, bool)> {
        self.add_device_narrowing_inner(env, kind, direction, None, via, true)
    }

    /// [`Store::add_device_narrowing`] with an optional launcher `vendor` (for kind `"internet"`).
    pub(crate) fn add_device_narrowing_vendor(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        vendor: Option<&str>,
        via: &str,
    ) -> Result<(DeviceGrant, bool)> {
        self.add_device_narrowing_inner(env, kind, direction, vendor, via, true)
    }

    /// Record a device grant without calling [`crate::runtime::net_grants_changed_locked`]. Used by
    /// `network_set`, which already holds the per-environment network lock and writes the broker
    /// policy itself right after, preventing a nested lock on the same file.
    pub(crate) fn add_device_without_net_sync(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        via: &str,
    ) -> Result<DeviceGrant> {
        self.add_device_narrowing_inner(env, kind, direction, None, via, false)
            .map(|(d, _)| d)
    }

    /// [`Store::add_device_without_net_sync`] with an optional launcher `vendor`.
    pub(crate) fn add_device_without_net_sync_vendor(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        vendor: Option<&str>,
        via: &str,
    ) -> Result<DeviceGrant> {
        self.add_device_narrowing_inner(env, kind, direction, vendor, via, false)
            .map(|(d, _)| d)
    }

    fn add_device_narrowing_inner(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        vendor: Option<&str>,
        via: &str,
        notify_net: bool,
    ) -> Result<(DeviceGrant, bool)> {
        if !valid_env_id(env) || !self.home.join("envs").join(format!("{env}.json")).is_file() {
            return Err(Error::NotFound(format!("environment {env:?}")));
        }
        if !DEVICE_KINDS.contains(&kind) {
            return Err(Error::InvalidArgument(format!(
                "device {kind:?}: microphone, camera, clipboard, controllers, lan, inbound, internet or use"
            )));
        }
        let vendor = device_vendor(kind, vendor)?;
        let direction = device_direction(kind, direction)?;
        let net_locked = notify_net && matches!(kind, "lan" | "inbound" | "internet" | "use");
        let work = || {
            if kind == "internet" {
                self.check_internet_grant_env(env, vendor.as_deref())?;
            } else if kind == "use" {
                self.check_use_grant_env(env)?;
            }
            let r = self.locked(|| {
                if matches!(kind, "internet" | "use") {
                    self.clear_denial_locked(env, kind, vendor.as_deref())?;
                }
                let mut all = self.devices()?;
                if let Some(i) = all
                    .iter()
                    .position(|d| d.env == env && d.kind == kind && d.vendor == vendor)
                {
                    if all[i].direction != direction {
                        let narrowed = all[i].direction.as_deref() == Some("both");
                        all[i].direction = direction;
                        all[i].via = via.into();
                        all[i].added_ms = now_ms();
                        let d = all[i].clone();
                        self.save_devices(all)?;
                        return Ok((d, narrowed));
                    }
                    return Ok((all[i].clone(), false));
                }
                let d = DeviceGrant {
                    id: new_id("dev"),
                    env: env.into(),
                    kind: kind.into(),
                    direction,
                    vendor: vendor.clone(),
                    added_ms: now_ms(),
                    via: via.into(),
                };
                all.push(d.clone());
                self.save_devices(all)?;
                Ok((d, false))
            })?;
            if net_locked {
                // a running broker sees the grant within a second (review finding 4)
                crate::runtime::net_grants_changed_locked(&self.home, env)?;
            }
            Ok(r)
        };
        if net_locked {
            // Lock order: env.net.lock before sources.lock (notify_net=false already holds it).
            crate::runtime::with_env_net_lock(&self.home, env, work)
        } else {
            work()
        }
    }

    /// Look up the `(env, kind)` targeted by grant `id` without mutating any store, or `Ok(None)`
    /// for a source grant (no environment). Used by `share_revoke` to check environment ownership
    /// before anything is removed or stopped.
    pub(crate) fn grant_target(&self, id: &str) -> Result<Option<(String, String)>> {
        if id.starts_with("map-") {
            return crate::mapped::grant_env(self, id).map(|env| Some((env, "mapped".into())));
        }
        if id.starts_with("fgr-") {
            return crate::filedialogs::store::grant_env(self, id)
                .map(|env| Some((env, "file".into())));
        }
        if id.starts_with("dev-") {
            let d = self
                .devices()?
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| Error::NotFound(format!("device grant {id}")))?;
            return Ok(Some((d.env, d.kind)));
        }
        Ok(None)
    }

    /// Remove a source or a device grant (anyone may: it only reduces access). A device
    /// grant's environment is returned: its sessions must end (the caller stops them).
    pub fn revoke_any(&self, id: &str) -> Result<(Value, Option<String>)> {
        if id.starts_with("map-") {
            return crate::mapped::revoke(self, id).map(|(v, env)| (v, Some(env)));
        }
        // a file a person picked in a Windows dialog: its broker drops the descriptor and the
        // copy within a second; no session has to end
        if id.starts_with("fgr-") {
            return crate::filedialogs::store::revoke(self, id).map(|(v, _)| (v, None));
        }
        if id.starts_with("dev-") {
            let found = self
                .devices()?
                .into_iter()
                .find(|d| d.id == id)
                .ok_or_else(|| Error::NotFound(format!("device grant {id}")))?;
            let target_env = found.env;
            let needs_net_lock =
                matches!(found.kind.as_str(), "lan" | "inbound" | "internet" | "use");
            let remove = || {
                self.locked(|| {
                    let mut all = self.devices()?;
                    let Some(i) = all.iter().position(|d| d.id == id) else {
                        return Err(Error::NotFound(format!("device grant {id}")));
                    };
                    let d = all.remove(i);
                    self.save_devices(all)?;
                    Ok(d)
                })
            };
            let (d, network_ended) = if needs_net_lock {
                // Lock order: env.net.lock before sources.lock.
                crate::runtime::with_env_net_lock(&self.home, &target_env, || {
                    let d = remove()?;
                    crate::runtime::net_grants_changed_locked(&self.home, &d.env)?;
                    let network_ended = if d.kind == "internet" && d.vendor.is_some() {
                        Some(crate::egress::stop_broker(
                            &self.home.join("egress").join(&d.env),
                            crate::runtime::broker_stop_wait(),
                        ))
                    } else {
                        None
                    };
                    Ok((d, network_ended))
                })?
            } else {
                (remove()?, None)
            };
            let mut val = json!({"revoked": id, "env": d.env, "kind": d.kind});
            if let Some(v) = &d.vendor {
                val["vendor"] = json!(v);
            }
            if let Some(ended) = network_ended {
                val["network_ended"] = json!(ended);
            }
            return Ok((val, Some(d.env)));
        }
        self.revoke(id).map(|v| (v, None))
    }

    /// Device grants, remembered denials and pending device requests of an environment that is
    /// gone (env_destroy).
    pub fn forget_env(&self, env: &str) -> Result<()> {
        crate::mapped::forget_env(self, env)?;
        crate::filedialogs::store::forget_env(self, env)?;
        for r in self.requests()? {
            if r.env.as_deref() == Some(env) {
                let _ = std::fs::remove_file(self.requests_dir().join(format!("{}.json", r.id)));
            }
        }
        self.locked(|| {
            let mut all = self.devices()?;
            let n = all.len();
            all.retain(|d| d.env != env);
            if all.len() != n {
                self.save_devices(all)?;
            }
            let mut denials = self.denials()?;
            let dn = denials.len();
            denials.retain(|d| d.env != env);
            if denials.len() != dn {
                self.save_denials(denials)?;
            }
            Ok(())
        })
    }

    /// An agent asks for a device for one environment; the person approves. `direction` is
    /// the clipboard's ("in" when None).
    pub fn request_device(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        reason: &str,
    ) -> Result<Request> {
        self.request_device_notifying(env, kind, direction, reason)
            .map(|(r, _)| r)
    }

    /// [`Store::request_device`], also reporting whether a new request was filed (`true`) or an
    /// existing pending request was returned (`false`), so callers only notify on new filings.
    pub(crate) fn request_device_notifying(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        reason: &str,
    ) -> Result<(Request, bool)> {
        self.request_device_notifying_vendor(env, kind, direction, None, reason)
    }

    /// [`Store::request_device_notifying`] with an optional launcher `vendor` (for kind
    /// `"internet"`).
    pub(crate) fn request_device_notifying_vendor(
        &self,
        env: &str,
        kind: &str,
        direction: Option<&str>,
        vendor: Option<&str>,
        reason: &str,
    ) -> Result<(Request, bool)> {
        if !valid_env_id(env) || !self.home.join("envs").join(format!("{env}.json")).is_file() {
            return Err(Error::NotFound(format!("environment {env:?}")));
        }
        if !DEVICE_KINDS.contains(&kind) {
            return Err(Error::InvalidArgument(format!(
                "kind {kind:?}: source, microphone, camera, clipboard, controllers, lan, inbound, internet or use"
            )));
        }
        let vendor = device_vendor(kind, vendor)?;
        if kind == "internet" {
            self.check_internet_grant_env(env, vendor.as_deref())?;
        } else if kind == "use" {
            self.check_use_grant_env(env)?;
        }
        let direction = device_direction(kind, direction)?;
        self.locked(|| {
            self.prune_requests();
            if matches!(kind, "internet" | "use")
                && self
                    .denials()?
                    .iter()
                    .any(|d| d.env == env && d.kind == kind && d.vendor == vendor)
            {
                let msg = if kind == "use" {
                    format!(
                        "the person said no to agents using environment {env}; don't ask again. \
                         They can allow it with `vmmate share device add {env} use`. \
                         Use an environment of your own."
                    )
                } else if let Some(v) = vendor.as_deref() {
                    let display = crate::egress::Mode::parse(v)
                        .map_or(v, |m| m.display_name());
                    format!(
                        "the person said no to {display}'s servers for environment {env}; don't ask again. \
                         They can allow it in VMMate or with `vmmate share device add {env} internet --vendor {v}`. \
                         Work offline, or tell them what needs it"
                    )
                } else {
                    format!(
                        "the person said no to the internet for environment {env}; don't ask again. \
                         They can allow it in VMMate or with `vmmate share device add {env} internet`. \
                         Work offline, or tell them what needs it"
                    )
                };
                return Err(Error::PolicyViolation(msg));
            }
            let pending = self.requests()?;
            if let Some(r) = pending.iter().find(|r| {
                r.kind == kind
                    && r.env.as_deref() == Some(env)
                    && r.direction == direction
                    && r.vendor == vendor
            }) {
                return Ok((r.clone(), false));
            }
            if pending.len() >= 8 {
                return Err(Error::Busy(
                    "8 share requests are already waiting for the user".into(),
                ));
            }
            let t = now_ms();
            let asked = match (&direction, &vendor) {
                (Some(d), _) => format!("{kind} ({d}) for environment {env}"),
                (None, Some(v)) => format!("{kind} ({v}) for environment {env}"),
                (None, None) => format!("{kind} for environment {env}"),
            };
            let r = Request {
                id: new_id("req"),
                kind: kind.into(),
                asked,
                path: PathBuf::new(),
                volume: String::new(),
                file_id: 0,
                outputs: false,
                reason: untrusted_text(reason, 500),
                requested_ms: t,
                expires_ms: t + REQUEST_TTL_MS,
                env: Some(env.into()),
                rw: false,
                mount: None,
                direction,
                vendor,
            };
            self.write_request(&r)?;
            Ok((r, true))
        })
    }

    pub(crate) fn write_request(&self, r: &Request) -> Result<()> {
        let dir = self.requests_dir();
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
        let bytes =
            serde_json::to_vec_pretty(r).map_err(|e| Error::io("serialize request", e.into()))?;
        crate::policy::write_durable(&dir.join(format!("{}.json", r.id)), &bytes)
    }

    /// Take `outputs` back from a source (anyone may: it only reduces access).
    pub fn narrow(&self, id: &str) -> Result<Value> {
        self.locked(|| {
            let mut all = self.sources()?;
            let s = all
                .iter_mut()
                .find(|s| s.id == id)
                .ok_or_else(|| Error::NotFound(format!("source {id}")))?;
            s.outputs = false;
            self.save_sources(all)?;
            Ok(json!({"narrowed": id}))
        })
    }

    /// Remove a source (anyone may: it only reduces access).
    pub fn revoke(&self, id: &str) -> Result<Value> {
        self.locked(|| {
            let mut all = self.sources()?;
            let before = all.len();
            all.retain(|s| s.id != id);
            if all.len() == before {
                return Err(Error::NotFound(format!("source {id}")));
            }
            self.save_sources(all)?;
            Ok(json!({"revoked": id}))
        })
    }

    /// Whether a source is still the folder it was when added: its stored path opened with no
    /// link anywhere on it (nothing resolved), and the descriptor's volume and file id the same.
    fn current(s: &Source) -> bool {
        open_canonical(&s.path).is_ok_and(|(_, c)| c.volume == s.volume && c.file_id == s.file_id)
    }

    /// The active source holding the open descriptor's object (`need_outputs`: one that may
    /// receive outputs), or `needs_grant`.
    pub fn require(&self, c: &Checked, need_outputs: bool) -> Result<Source> {
        let homes = Homes::current(&self.home);
        // The object itself must pass the hard rules too (a source can never make a key file
        // readable by name).
        check_rules(c, Asker::Person, &homes)?;
        // A file with other hard links may also live outside the source (a key file linked
        // in): an agent never reads one.
        if !c.is_dir && c.nlink > 1 {
            return Err(Error::PolicyViolation(format!(
                "{} has other hard links: not read for an agent",
                c.path.display()
            )));
        }
        for s in self.sources()? {
            if within(&c.path, &s.path) && (!need_outputs || s.outputs) && Self::current(&s) {
                return Ok(s);
            }
        }
        Err(self.needs_grant(&c.path, need_outputs))
    }

    /// An agent asks for a source. At most one pending request per path; the person approves.
    pub fn request(&self, path: &Path, outputs: bool, reason: &str) -> Result<Request> {
        self.request_notifying(path, outputs, reason)
            .map(|(r, _)| r)
    }

    /// [`Store::request`], also reporting whether a new request file was written (`true`) or an
    /// existing pending request was reused (`false`), so callers only notify on new filings.
    pub(crate) fn request_notifying(
        &self,
        path: &Path,
        outputs: bool,
        reason: &str,
    ) -> Result<(Request, bool)> {
        // Judged by its spelling before anything touches it (no stat, so no automount of an
        // agent-named /net host), and every refusal reads the same: no oracle for what exists.
        let homes = Homes::current(&self.home);
        let refused = || {
            Error::PolicyViolation(format!(
                "{} cannot be asked for: an agent can ask only for an existing folder or file \
                 inside your home folder (not ~/Library or a hidden folder) or on an external \
                 volume, without links",
                path.display()
            ))
        };
        if !agent_spelling_ok(path, &homes) {
            return Err(refused());
        }
        let (_fd, c) = open_source(path).map_err(|_| refused())?;
        check_rules(&c, Asker::Agent, &homes).map_err(|_| refused())?;
        self.locked(|| self.request_locked(path, c, outputs, reason))
    }

    fn request_locked(
        &self,
        path: &Path,
        c: Checked,
        outputs: bool,
        reason: &str,
    ) -> Result<(Request, bool)> {
        self.prune_requests();
        let pending = self.requests()?;
        // The same folder asked again: the pending request, widened to outputs if this one
        // asks for it (the person sees the widest).
        if let Some(r) = pending.iter().find(|r| r.path == c.path) {
            if r.outputs || !outputs {
                return Ok((r.clone(), false));
            }
            let _ = std::fs::remove_file(self.requests_dir().join(format!("{}.json", r.id)));
        } else if pending.len() >= 8 {
            return Err(Error::Busy(
                "8 share requests are already waiting for the user".into(),
            ));
        }
        let t = now_ms();
        let r = Request {
            id: new_id("req"),
            kind: "source".into(),
            asked: path.display().to_string(),
            path: c.path,
            volume: c.volume,
            file_id: c.file_id,
            outputs,
            reason: untrusted_text(reason, 500),
            requested_ms: t,
            expires_ms: t + REQUEST_TTL_MS,
            env: None,
            rw: false,
            mount: None,
            direction: None,
            vendor: None,
        };
        let dir = self.requests_dir();
        std::fs::create_dir_all(&dir).map_err(|e| Error::io_path("create", &dir, e))?;
        let bytes =
            serde_json::to_vec_pretty(&r).map_err(|e| Error::io("serialize request", e.into()))?;
        crate::policy::write_durable(&dir.join(format!("{}.json", r.id)), &bytes)?;
        Ok((r, true))
    }

    /// Remove expired or unreadable requests (callers hold the store lock).
    pub(crate) fn prune_requests(&self) {
        let Ok(rd) = std::fs::read_dir(self.requests_dir()) else {
            return;
        };
        let t = now_ms();
        for e in rd.flatten() {
            let p = e.path();
            if p.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let live = std::fs::read(&p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Request>(&b).ok())
                .is_some_and(|r| r.expires_ms > t);
            if !live {
                let _ = std::fs::remove_file(&p);
            }
        }
    }

    /// Pending, unexpired requests (read only; expired ones are removed under the lock by
    /// [`Store::prune_requests`]).
    pub fn requests(&self) -> Result<Vec<Request>> {
        let mut out = vec![];
        let Ok(rd) = std::fs::read_dir(self.requests_dir()) else {
            return Ok(out);
        };
        let t = now_ms();
        for e in rd.flatten() {
            let p = e.path();
            if p.extension() != Some(OsStr::new("json")) {
                continue;
            }
            match std::fs::read(&p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Request>(&b).ok())
            {
                Some(r) if r.expires_ms > t => out.push(r),
                _ => {}
            }
        }
        out.sort_by_key(|r| r.requested_ms);
        Ok(out)
    }

    fn validate_request_id(id: &str) -> Result<()> {
        if !id.starts_with("req-") || !id[4..].bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::InvalidArgument(format!("bad request id {id:?}")));
        }
        Ok(())
    }

    /// Read the kind of a pending, unexpired request before approving it.
    pub fn request_kind(&self, id: &str) -> Result<String> {
        Self::validate_request_id(id)?;
        self.requests()?
            .into_iter()
            .find(|r| r.id == id)
            .map(|r| r.kind)
            .ok_or_else(|| Error::NotFound(format!("request {id} (expired or answered)")))
    }

    /// Atomically remove a pending request under the store lock; when `allowed_kinds` is set,
    /// refuse any other kind without removing the request file so it stays pending for the person.
    fn take_request_checked(&self, id: &str, allowed_kinds: Option<&[&str]>) -> Result<Request> {
        Self::validate_request_id(id)?;
        self.locked(|| {
            self.prune_requests();
            let r = self
                .requests()?
                .into_iter()
                .find(|r| r.id == id)
                .ok_or_else(|| Error::NotFound(format!("request {id} (expired or answered)")))?;
            if let Some(allowed) = allowed_kinds
                && !allowed.contains(&r.kind.as_str())
            {
                return Err(Error::PolicyViolation(format!(
                    "approving {} requests needs you at a terminal",
                    r.kind
                )));
            }
            if r.kind == "internet"
                && let Some(env) = &r.env
            {
                self.check_internet_grant_env(env, r.vendor.as_deref())?;
            }
            let _ = std::fs::remove_file(self.requests_dir().join(format!("{id}.json")));
            Ok(r)
        })
    }

    /// The person approves a request (CLI; the status-bar app in stage 3). The folder is
    /// checked again, with the agent's rules, and must still be the one the request named.
    pub fn approve(&self, id: &str) -> Result<Value> {
        self.approve_checked(id, None)
    }

    /// Run the status-bar `answer --allow` path for `id` (tests).
    #[cfg(test)]
    pub(crate) fn answer_allow_statusbar(&self, id: &str) -> Result<Value> {
        answer_allow(self, &self.home, id, true, |_, _| Ok(false))
    }

    /// Like [`Store::approve`], optionally restricting approval to `allowed_kinds` under the
    /// store lock before consuming the request.
    fn approve_checked(&self, id: &str, allowed_kinds: Option<&[&str]>) -> Result<Value> {
        let r = self.take_request_checked(id, allowed_kinds)?;
        if r.kind == "mapped" {
            return crate::mapped::approve(self, &r).map(|g| json!(g));
        }
        if let Some(env) = &r.env {
            return self
                .add_device_narrowing_vendor(
                    env,
                    &r.kind,
                    r.direction.as_deref(),
                    r.vendor.as_deref(),
                    &format!("request {id}"),
                )
                .map(|(d, narrowed)| {
                    let mut v = json!(d);
                    if narrowed {
                        v["narrowed"] = json!(true);
                    }
                    v
                });
        }
        let (_fd, c) = open_canonical(&r.path)?;
        check_rules(&c, Asker::Agent, &Homes::current(&self.home))?;
        if c.path != r.path || c.volume != r.volume || c.file_id != r.file_id {
            return Err(Error::PolicyViolation(format!(
                "{} changed since it was requested; not shared",
                r.path.display()
            )));
        }
        self.insert(c, r.outputs, &format!("request {id}"))
            .map(|s| json!(s))
    }

    /// Refuse a pending request and, for `"internet"` and `"use"`, record the denial under the
    /// same store lock so a concurrent agent cannot slip a fresh request in between removing the
    /// request and writing `device-denials.json`.
    pub fn deny(&self, id: &str) -> Result<Value> {
        Self::validate_request_id(id)?;
        let denied_id = self.locked(|| {
            self.prune_requests();
            let r = self
                .requests()?
                .into_iter()
                .find(|r| r.id == id)
                .ok_or_else(|| Error::NotFound(format!("request {id} (expired or answered)")))?;
            // Record the denial before deleting the request file so a failed denial write never
            // drops the request silently. Expired requests fail above and never reach here.
            if matches!(r.kind.as_str(), "internet" | "use")
                && let Some(env) = &r.env
            {
                self.record_denial_locked(env, &r.kind, r.vendor.as_deref())?;
            }
            let _ = std::fs::remove_file(self.requests_dir().join(format!("{id}.json")));
            Ok(r.id)
        })?;
        Ok(json!({"denied": denied_id}))
    }

    /// Pending requests formatted for the menu-bar app (`vmmate share requests --json`): all
    /// pending kinds, oldest first, with each environment's newest run program name and age in
    /// minutes, and `null` for fields that do not apply.
    pub fn requests_json(&self) -> Result<Value> {
        let reqs = self.requests()?;
        let mut newest_program: std::collections::HashMap<String, (u64, String)> =
            std::collections::HashMap::new();
        if reqs.iter().any(|r| r.env.is_some()) {
            for (_, rec) in crate::run::load_all(&self.home.join("runs")) {
                let Some(prog) = rec.exe.rsplit(['\\', '/']).next().filter(|s| !s.is_empty())
                else {
                    continue;
                };
                match newest_program.get_mut(&rec.env_id) {
                    Some((ts, name)) if rec.created_ms >= *ts => {
                        *ts = rec.created_ms;
                        *name = prog.to_string();
                    }
                    Some(_) => {}
                    None => {
                        newest_program.insert(rec.env_id, (rec.created_ms, prog.to_string()));
                    }
                }
            }
        }
        let now = now_ms();
        let items: Vec<Value> = reqs
            .into_iter()
            .map(|r| {
                let env_ref = r.env.as_deref();
                let program = env_ref
                    .and_then(|e| newest_program.get(e))
                    .map(|(_, p)| p.as_str());
                let created_min = env_ref.and_then(|e| env_created_min(&self.home, e, now));
                let path =
                    (!r.path.as_os_str().is_empty()).then(|| r.path.to_string_lossy().into_owned());
                let outputs = (r.kind == "source").then_some(r.outputs);
                json!({
                    "id": r.id,
                    "kind": r.kind,
                    "vendor": r.vendor,
                    "env": env_ref,
                    "program": program,
                    "created_min": created_min,
                    "path": path,
                    "outputs": outputs,
                    "reason": r.reason,
                    "expires_ms": r.expires_ms,
                })
            })
            .collect();
        Ok(json!({"requests": items}))
    }

    /// Sources and pending requests, for `share_list` and the CLI.
    pub fn list(&self) -> Result<Value> {
        let sources: Vec<Value> = self
            .sources()?
            .into_iter()
            .map(|s| {
                let state = if Self::current(&s) {
                    "active"
                } else {
                    "suspended"
                };
                json!({"id": s.id, "kind": "source", "path": s.path, "outputs": s.outputs,
                       "added_ms": s.added_ms, "via": s.via, "state": state})
            })
            .collect();
        let devices: Vec<Value> = self
            .devices()?
            .into_iter()
            .map(|d| {
                let mut v = json!({"id": d.id, "kind": d.kind, "env": d.env,
                    "added_ms": d.added_ms, "via": d.via, "state": "active"});
                if d.kind == "clipboard" {
                    // as capture_for enforces it: anything but "both" is "in"
                    v["direction"] = json!(if d.direction.as_deref() == Some("both") {
                        "both"
                    } else {
                        "in"
                    });
                }
                if let Some(vendor) = &d.vendor {
                    v["vendor"] = json!(vendor);
                }
                v
            })
            .collect();
        Ok(
            json!({"sources": sources, "devices": devices, "mapped": crate::mapped::list(self),
                   "files": crate::filedialogs::store::list(self), "requests": self.requests()?}),
        )
    }
}

/// Age in whole minutes of environment `env` from its controller record, or `None` if missing
/// or unreadable.
fn env_created_min(home: &Path, env: &str, now: u64) -> Option<u64> {
    if !valid_env_id(env) {
        return None;
    }
    let bytes = std::fs::read(home.join("envs").join(format!("{env}.json"))).ok()?;
    let meta: Value = serde_json::from_slice(&bytes).ok()?;
    let created_ms = meta.get("created_ms")?.as_u64()?;
    Some(now.saturating_sub(created_ms) / 60_000)
}

/// Read the executable path of `pid` using macOS `proc_pidpath`, or `None` if unavailable.
fn pid_exe_path(pid: libc::pid_t) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    // PROC_PIDPATHINFO_MAXSIZE is 4 * MAXPATHLEN (4096 bytes on macOS).
    let mut buf = vec![0u8; 4096];
    // SAFETY: proc_pidpath writes at most `buf.len()` bytes into `buf` and returns the byte
    // length (> 0) on success, or <= 0 on failure.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let n = (n as usize).min(buf.len());
    let slice = &buf[..n];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(OsStr::from_bytes(&slice[..end])))
}

/// Whether `parent_path` is this copy's own menu-bar app: its canonical path and file identity
/// `(dev, ino)` equal those of `vmmate-statusbar` beside `exe`'s
/// canonical path. Compares both canonical path and `(dev, ino)` so symlinks and foreign
/// copies elsewhere on disk are refused.
fn parent_matches_own_statusbar(parent_path: &Path, exe: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(parent_real) = std::fs::canonicalize(parent_path) else {
        return false;
    };
    let Ok(parent_meta) = std::fs::metadata(&parent_real) else {
        return false;
    };
    if !parent_meta.is_file() {
        return false;
    }
    let Ok(exe_real) = std::fs::canonicalize(exe) else {
        return false;
    };
    let Some(dir) = exe_real.parent() else {
        return false;
    };
    let Ok(cand_real) = std::fs::canonicalize(dir.join("vmmate-statusbar")) else {
        return false;
    };
    let Ok(cand_meta) = std::fs::metadata(&cand_real) else {
        return false;
    };
    cand_meta.is_file()
        && parent_real == cand_real
        && parent_meta.dev() == cand_meta.dev()
        && parent_meta.ino() == cand_meta.ino()
}

/// Whether this CLI process's parent is this copy's own menu-bar app (`vmmate-statusbar`
/// next to `current_exe`).
fn parent_is_own_statusbar() -> bool {
    // SAFETY: getppid has no preconditions and cannot fail.
    let ppid = unsafe { libc::getppid() };
    let Some(parent_path) = pid_exe_path(ppid) else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    parent_matches_own_statusbar(&parent_path, &exe)
}

/// Request kinds VMMate's own menu-bar app may allow without a terminal confirmation.
const STATUSBAR_ALLOW_KINDS: &[&str] = &["internet", "source", "use"];

/// Handle `vmmate share answer <id> allow`: VMMate's menu-bar app is allowed to approve only
/// `internet`, `source`, and `use` requests directly; every other kind requires the terminal
/// confirmation, and the kind is checked before approving (and re-verified under the store lock).
fn answer_allow(
    st: &Store,
    home: &Path,
    id: &str,
    from_statusbar: bool,
    confirm: impl FnOnce(&Store, &str) -> Result<bool>,
) -> Result<Value> {
    let kind = st.request_kind(id)?;
    let statusbar_ok = from_statusbar && STATUSBAR_ALLOW_KINDS.contains(&kind.as_str());
    if !statusbar_ok && !confirm(st, id)? {
        return Err(Error::PolicyViolation("not approved".into()));
    }
    let allowed_kinds = statusbar_ok.then_some(STATUSBAR_ALLOW_KINDS);
    st.approve_checked(id, allowed_kinds).map(|v| {
        if v["narrowed"] == json!(true)
            && let Some(env) = v["env"].as_str()
        {
            let _ = stop_env_processes(home, env);
        }
        json!({"answered": id, "allowed": true})
    })
}

/// `vmmate share ...`: the person's side. Returns the exit code.
pub fn cli(home: &Path, args: &[String]) -> u8 {
    const USAGE: &str = "\
USAGE:
  vmmate share list
  vmmate share requests --json                 pending agent requests, oldest first
  vmmate share answer <request> allow|deny --json
                                               answer a pending agent request (allow needs VMMate's
                                               menu-bar app or a terminal confirmation)
  vmmate share agent-internet status|on|off --json
                                               whether agent environments may use the internet
                                               without asking (on needs VMMate's menu-bar app or
                                               a terminal confirmation)
  vmmate share source add <path> [--outputs]   let agents' install/recipe_run read <path> (and, with
                                               --outputs, recipe_run write its verified copy there)
  vmmate share add <env> <path> [--rw] [--as D:|Name]
                                               let one environment's apps see a Mac folder (read-only
                                               unless --rw) as a drive (first free from D:) or a
                                               folder in their profile; from its next start
  vmmate share device add <env> microphone|camera|controllers|lan|inbound|internet|use [--vendor V]
                                               let one environment's apps use the Mac's microphone
                                               or camera (macOS may then ask once for the engine),
                                               external game controllers, local network, inbound
                                               UDP, the internet (for an agent environment, or with
                                               --vendor epic|rockstar|ea|battlenet|gog|ubisoft for
                                               one launcher vendor's servers), or let AI agents use
                                               your environment (use)
  vmmate share device add <env> clipboard [--both]
                                               let one environment's apps paste what is copied on
                                               the Mac (and, with --both, copy to the Mac)
  vmmate share source narrow <source>          take --outputs back
  vmmate share approve <request>               approve an agent's share_request
  vmmate share deny <request>
  vmmate share revoke <source or device grant>  (a device grant also stops the environment)";
    let st = Store::new(home);
    let a = |i: usize| args.get(i).map(String::as_str);
    // the person's paths may be relative to where they are (`vmmate share source add .`)
    let abs = |p: &str| absolute(Path::new(p));
    let mut json_errors = false;
    let r: Result<Value> = match (a(0), a(1)) {
        (Some("list"), None) => st.list(),
        (Some("requests"), None | Some("--json")) if a(2).is_none() => {
            json_errors = a(1) == Some("--json");
            st.requests_json()
        }
        (Some("answer"), Some(id))
            if matches!(a(2), Some("allow" | "deny"))
                && matches!(a(3), None | Some("--json"))
                && a(4).is_none() =>
        {
            json_errors = a(3) == Some("--json");
            let allow = a(2) == Some("allow");
            if allow {
                answer_allow(&st, home, id, parent_is_own_statusbar(), |st, id| {
                    at_terminal().and_then(|()| confirm_approve(st, id))
                })
            } else {
                st.deny(id)
                    .map(|_| json!({"answered": id, "allowed": false}))
            }
        }
        (Some("agent-internet"), Some(action @ ("status" | "on" | "off")))
            if matches!(a(2), None | Some("--json")) && a(3).is_none() =>
        {
            json_errors = a(2) == Some("--json");
            if action == "status" {
                Ok(json!({"allowed": agent_internet_setting(home)}))
            } else if action == "off" {
                set_agent_internet_setting(home, false).map(|allowed| json!({"allowed": allowed}))
            } else {
                let ok = if parent_is_own_statusbar() {
                    Ok(true)
                } else {
                    at_terminal().and_then(|()| {
                        eprintln!(
                            "Let every environment an AI agent makes use the internet?\n\
                             Agents will not ask you again. You can turn this off at any time.\n\
                             Type yes: "
                        );
                        read_yes()
                    })
                };
                match ok {
                    Ok(true) => set_agent_internet_setting(home, true)
                        .map(|allowed| json!({"allowed": allowed})),
                    Ok(false) => Err(Error::PolicyViolation("not enabled".into())),
                    Err(e) => Err(e),
                }
            }
        }
        (Some("source"), Some("add")) => match (a(2), a(3)) {
            (Some(p), None) => st.add_source(&abs(p), false, "cli").map(|s| json!(s)),
            (Some(p), Some("--outputs")) if a(4).is_none() => {
                st.add_source(&abs(p), true, "cli").map(|s| json!(s))
            }
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
        // vmmate share add <env> <path> [--rw] [--as D:|Name]
        (Some("add"), Some(env)) => {
            if !valid_env_id(env) {
                eprintln!("vmmate share: not found: environment {env:?}");
                return 1;
            }
            let Some(p) = a(2) else {
                eprintln!("{USAGE}");
                return 2;
            };
            let (mut rw, mut mount) = (false, None::<String>);
            let mut i = 3;
            while let Some(f) = a(i) {
                match f {
                    "--rw" => rw = true,
                    "--as" => {
                        i += 1;
                        mount = a(i).map(str::to_string);
                    }
                    _ => {
                        eprintln!("{USAGE}");
                        return 2;
                    }
                }
                i += 1;
            }
            let path = abs(p);
            let mount = mount.unwrap_or_else(|| first_free_drive(&st, env));
            // checked before the question: the person sees the canonical path, and `add`
            // shares only that same folder
            let shown = match crate::mapped::check(&st, &path, rw) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("vmmate share: {e}");
                    return 1;
                }
            };
            match crate::mapped::confirm(env, &shown.path, rw, &mount, None) {
                Ok(true) => crate::mapped::add(&st, env, &shown.path, rw, &mount, "cli", &shown)
                    .map(|g| json!(g)),
                Ok(false) => {
                    eprintln!("vmmate share: not shared");
                    return 1;
                }
                Err(e) => Err(e),
            }
        }
        (Some("device"), Some("add")) => {
            let (direction, vendor) = match (a(3), a(4), a(5), a(6)) {
                (Some("clipboard"), None, None, None) => (None, None),
                (Some("clipboard"), Some("--both"), None, None) => (Some("both"), None),
                (Some("internet"), None, None, None) => (None, None),
                (Some("internet"), Some("--vendor"), Some(v), None) => (None, Some(v)),
                (Some(_), None, None, None) => (None, None),
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            };
            match (a(2), a(3)) {
                (Some(env), Some(kind)) => {
                    match confirm_device(home, env, kind, direction, vendor, None) {
                        Ok(true) => st
                            .add_device_narrowing_vendor(env, kind, direction, vendor, "cli")
                            .map(|(d, narrowed)| {
                                let mut v = json!(d);
                                if narrowed {
                                    v["narrowed"] = json!(true);
                                    v["stopped_processes"] = json!(stop_env_processes(home, env));
                                }
                                v
                            }),
                        Ok(false) => {
                            eprintln!("vmmate share: not granted");
                            return 1;
                        }
                        Err(e) => Err(e),
                    }
                }
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            }
        }
        (Some("approve"), Some(id)) if a(2).is_none() => match confirm_approve(&st, id) {
            Ok(true) => st.approve(id).map(|mut v| {
                if v["narrowed"] == json!(true)
                    && let Some(env) = v["env"].as_str().map(str::to_string)
                {
                    v["stopped_processes"] = json!(stop_env_processes(home, &env));
                }
                v
            }),
            Ok(false) => {
                eprintln!("vmmate share: not approved");
                return 1;
            }
            Err(e) => Err(e),
        },
        (Some("source"), Some("narrow")) => match (a(2), a(3)) {
            (Some(id), None) => st.narrow(id),
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
        (Some("deny"), Some(id)) if a(2).is_none() => st.deny(id),
        (Some("revoke"), Some(id)) if a(2).is_none() => st.revoke_any(id).map(|(mut v, env)| {
            if let Some(env) = env {
                v["stopped_processes"] = json!(stop_env_processes(home, &env));
                v["quarantined"] = json!(crate::mapped::pay_sweep(&Store::new(home), &env));
            }
            v
        }),
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match r {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) if json_errors => {
            let v = json!({"error": crate::mcp::error_json(&e)});
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            1
        }
        Err(e) => {
            eprintln!("vmmate share: {e}");
            1
        }
    }
}

/// A person at a terminal: stdin and stderr are TTYs. A script or an agent's shell has none,
/// so it cannot approve or grant.
pub(crate) fn at_terminal() -> Result<()> {
    // SAFETY: isatty on the standard descriptors.
    if unsafe { libc::isatty(0) } != 1 || unsafe { libc::isatty(2) } != 1 {
        return Err(Error::PolicyViolation(
            "approving or granting needs you at a terminal".into(),
        ));
    }
    Ok(())
}

pub(crate) fn read_yes() -> Result<bool> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| Error::io("read the answer", e))?;
    Ok(line.trim().eq_ignore_ascii_case("yes"))
}

/// Confirmation question body for a device grant (factored out for unit tests without a TTY).
fn device_confirm_prompt(
    home: &Path,
    env: &str,
    kind: &str,
    direction: Option<&str>,
    vendor: Option<&str>,
) -> String {
    // what the environment is, from VMMate's own record (an agent names only its id)
    let meta = std::fs::read(home.join("envs").join(format!("{env}.json")))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let about = meta
        .as_ref()
        .map(|m| {
            format!(
                " (made from base {}{})",
                untrusted_text(m["base"].as_str().unwrap_or("?"), 64),
                m["created_ms"]
                    .as_u64()
                    .map(|t| format!(
                        ", created {} minutes ago",
                        now_ms().saturating_sub(t) / 60_000
                    ))
                    .unwrap_or_default()
            )
        })
        .unwrap_or_default();
    let env = untrusted_text(env, 64);
    match (kind, direction, vendor) {
        ("use", _, _) => format!(
            "Let AI agents use your Windows environment {env}{about}?\n\
             Agents could open, copy out, change or delete what is in it, start programs in it, \
             and send its contents out if it has internet access. VMMate remembers your answer \
             for this environment."
        ),
        ("internet", _, Some(v)) => {
            let display = crate::egress::Mode::parse(v)
                .filter(|m| m.is_vendor())
                .map_or(v, |m| m.display_name());
            format!(
                "Let Windows programs in environment {env}{about} reach {display}'s servers?\n\
                 Every program in it, also ones added later, can reach {display}'s fixed list of \
                 server addresses, and data can leave this Mac. It never reaches this Mac or your \
                 local network, and does not allow the rest of the internet. VMMate remembers \
                 your answer for this environment and {display}."
            )
        }
        ("internet", _, None) => format!(
            "Let Windows programs in environment {env}{about} use the internet?\n\
             Every program in it, also ones added later, can use the internet and send out \
             anything it can read there. It never reaches this Mac or your local network. VMMate \
             remembers your answer for this environment."
        ),
        ("clipboard", Some("both"), _) => format!(
            "Let the Windows apps of environment {env}{about} use this Mac's clipboard both ways?\n\
             From its next start (display \"desktop\") they can read whatever you copy on this Mac \
             while they run (passwords you copy too), and what they copy reaches the Mac's \
             clipboard, where you may paste it anywhere."
        ),
        ("clipboard", _, _) => format!(
            "Let the Windows apps of environment {env}{about} paste what you copy on this Mac?\n\
             From its next start (display \"desktop\") they can read whatever you copy on this Mac \
             while they run (passwords you copy too; for copied Finder files, their Mac paths). \
             VMMate's engine does not pass what they copy to the Mac (`vmmate share device add \
             {env} clipboard --both` does), but a program built to bypass Wine could still write \
             the Mac clipboard: grant it only to an environment whose apps you trust."
        ),
        ("lan", _, _) => format!(
            "Let the Windows apps of environment {env}{about} reach your local network?\n\
             From its next start they can connect to other devices on your network (printers, \
             NAS, routers, other computers, smart-home devices) and resolve local names. This Mac \
             itself, its loopback services and cloud metadata addresses stay closed. macOS may \
             then ask you once about Local Network access for VMMate's network broker."
        ),
        ("inbound", _, _) => format!(
            "Let the Windows apps of environment {env}{about} receive UDP from any internet \
             address on the ports they use?\nPeer-to-peer games need it (other players send \
             first). Without it only replies from addresses an app sent to arrive."
        ),
        ("controllers", _, _) => format!(
            "Let the Windows apps of environment {env}{about} use game controllers connected to \
             this Mac?\nFrom its next start XInput games read them through VMMate's controller \
             service (game controllers only; no permission asked). With services rust-gamepads, \
             lean or wine they can also open \
             external HID devices (USB, Bluetooth): game controllers, but also an external \
             keyboard or other external HID device if a program asks for one directly (macOS then \
             asks you for Input Monitoring for VMMate's engine: decline it). The Mac's built-in \
             keyboard, trackpad and sensors stay closed."
        ),
        (k, _, _) => format!(
            "Let the Windows apps of environment {env}{about} use this Mac's {k}?\n\
             From its next start they can record whenever they run. As soon as an app there lists \
             or uses the device, macOS may ask you once for the {} for VMMate's engine; that \
             answer covers every environment, and VMMate's grant is what keeps the others out.",
            if k == "microphone" {
                "Microphone"
            } else {
                "Camera"
            },
        ),
    }
}

/// Full terminal confirmation text for a device grant: VMMate's own question first, then the
/// agent's words (if any, re-sanitized), then the confirmation prompt.
fn format_device_confirm(
    home: &Path,
    env: &str,
    kind: &str,
    direction: Option<&str>,
    vendor: Option<&str>,
    reason: Option<&str>,
) -> String {
    let what = device_confirm_prompt(home, env, kind, direction, vendor);
    match reason {
        Some(r) => format!(
            "{what}\nThe agent wrote, unchecked: \"{}\"\nType yes: ",
            untrusted_text(r, 4000)
        ),
        None => format!("{what}\nType yes: "),
    }
}

/// Ask the person to let environment `env` use a device, internet access, or agent access.
fn confirm_device(
    home: &Path,
    env: &str,
    kind: &str,
    direction: Option<&str>,
    vendor: Option<&str>,
    reason: Option<&str>,
) -> Result<bool> {
    if !valid_env_id(env) {
        return Err(Error::NotFound(format!("environment {env:?}")));
    }
    if !DEVICE_KINDS.contains(&kind) {
        return Err(Error::InvalidArgument(format!(
            "device {kind:?}: microphone, camera, clipboard, controllers, lan, inbound, internet or use"
        )));
    }
    let direction = device_direction(kind, direction)?;
    let vendor = device_vendor(kind, vendor)?;
    if kind == "internet" {
        Store::new(home).check_internet_grant_env(env, vendor.as_deref())?;
    }
    at_terminal()?;
    eprintln!(
        "{}",
        format_device_confirm(
            home,
            env,
            kind,
            direction.as_deref(),
            vendor.as_deref(),
            reason
        )
    );
    read_yes()
}

/// Kill every process of environment `env` (a revoked device grant: access ends now, not at
/// the app's next start): its engine processes, wineserver and environment host, found the
/// way the controller finds them (`run::kill_sandboxed_in`: a sandbox that may write the
/// environment and its server directory), whatever their working directory.
pub(crate) fn stop_env_processes(home: &Path, env: &str) -> usize {
    if !valid_env_id(env) {
        return 0;
    }
    let Ok(bytes) = std::fs::read(home.join("envs").join(format!("{env}.json"))) else {
        return 0;
    };
    let Ok(meta) = serde_json::from_slice::<Value>(&bytes) else {
        return 0;
    };
    let Some(dir) = meta["dir"].as_str().map(PathBuf::from) else {
        return 0;
    };
    // on a data root while VMMATE_DATA_ROOTS is off (the packaged app, the status bar): its
    // path is never looked at, as they have no removable-volume grant (dataroots.rs)
    if meta.get("data_root").is_some() && crate::dataroots::DataRoots::from_env(home).is_none() {
        return 0;
    }
    let dir = crate::policy::real_path(&dir);
    // The environment's meta does not name its engine's path, so the engine test is one every
    // confined process passes (/usr/lib); what singles out the environment's processes is that
    // their sandbox may write both its directory and its server directory.
    let server = crate::env::wine_server_dir(&dir).ok();
    crate::run::kill_sandboxed_in(&dir, Path::new("/usr/lib"), server.as_deref(), |_| false)
}

/// Full terminal confirmation text for a source share request: VMMate's own question first,
/// then the agent's words, then the confirmation prompt.
fn format_source_approve(r: &Request) -> String {
    format!(
        "Let VMMate read this Mac {} for install / recipe_run?\n  {}\n{}The agent wrote, unchecked: \"{}\"\nType yes: ",
        if r.path.is_dir() { "folder" } else { "file" },
        untrusted_text(&r.path.to_string_lossy(), 4096),
        if r.outputs {
            "  and let recipe_run write its verified copies there\n"
        } else {
            ""
        },
        untrusted_text(&r.reason, 4000),
    )
}

/// Show the person what an agent asked for and ask at the terminal. Approving needs a person
/// at a terminal (stdin is a TTY): a script or an agent's shell without one cannot approve.
fn confirm_approve(st: &Store, id: &str) -> Result<bool> {
    let r = st
        .requests()?
        .into_iter()
        .find(|r| r.id == id)
        .ok_or_else(|| Error::NotFound(format!("request {id} (expired or answered)")))?;
    if r.kind == "mapped" {
        return crate::mapped::confirm(
            r.env.as_deref().unwrap_or(""),
            &r.path,
            r.rw,
            r.mount.as_deref().unwrap_or(""),
            Some(&r.reason),
        );
    }
    if let Some(env) = &r.env {
        return confirm_device(
            &st.home,
            env,
            &r.kind,
            r.direction.as_deref(),
            r.vendor.as_deref(),
            Some(&r.reason),
        );
    }
    at_terminal()?;
    eprintln!("{}", format_source_approve(&r));
    read_yes()
}

/// `p` made absolute against the working directory (the person's CLI; agents' paths must be
/// absolute already).
pub fn absolute(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    std::env::current_dir()
        .map(|d| d.join(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// `vmmate call <tool> <json>`: the person's relative Mac paths (install `path`,
/// `run_windows_program` `path` when not a `C:\` path, and `recipe_run` `file` /
/// `session_output`) made absolute against the working directory, before the call goes to the
/// resident controller, whose working directory is not the person's. Unwraps `more_tools` so
/// wrapped calls get the same treatment.
pub fn absolutize_call_args(tool: &str, a: &mut Value) {
    let inner_tool = {
        let (utool, _) = crate::toolset::unwrap_call(tool, a);
        (tool == "more_tools" && utool != "more_tools").then(|| utool.into_owned())
    };
    let (target_tool, target_args) = if let Some(t) = inner_tool.as_deref()
        && a.get("args").is_some_and(Value::is_object)
    {
        match a.get_mut("args") {
            Some(inner) => (t, inner),
            None => return,
        }
    } else {
        (tool, a)
    };
    let keys: &[&str] = match target_tool {
        "install" | "run_windows_program" => &["path"],
        "recipe_run" => &["file", "session_output"],
        _ => &[],
    };
    for k in keys {
        if let Some(p) = target_args.get(*k).and_then(Value::as_str)
            && !p.is_empty()
            && !(target_tool == "run_windows_program"
                && (p.starts_with("C:\\") || p.starts_with("c:\\")))
            && !Path::new(p).is_absolute()
        {
            target_args[*k] = json!(absolute(Path::new(p)).to_string_lossy());
        }
    }
}

/// The first drive letter from D: that no grant of `env` uses.
fn first_free_drive(st: &Store, env: &str) -> String {
    // the grants of the environment and its pending requests (two requests without `as` must
    // not both get D:)
    let pending: Vec<String> = st
        .requests()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.kind == "mapped" && r.env.as_deref() == Some(env))
        .filter_map(|r| r.mount.map(|m| m.to_ascii_uppercase()))
        .collect();
    let used: Vec<String> = crate::mapped::all(st)
        .unwrap_or_default()
        .into_iter()
        .filter(|g| g.env == env)
        .map(|g| g.mount.to_ascii_uppercase())
        .collect();
    ('D'..='Y')
        .map(|c| format!("{c}:"))
        .find(|d| !used.contains(d) && !pending.contains(d))
        .unwrap_or_else(|| "Y:".into())
}

/// The MCP side: request, list, revoke. There is no approve tool (design 2.5).
pub fn mcp_dispatch(
    home: &Path,
    serves_agent: bool,
    name: &str,
    a: &Value,
) -> Option<Result<Value>> {
    let st = Store::new(home);
    let s = |k: &str| {
        a.get(k)
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidArgument(format!("missing string argument {k:?}")))
    };
    Some(match name {
        "share_request" => (|| {
            let reason = a.get("reason").and_then(Value::as_str).unwrap_or("");
            match a.get("kind").and_then(Value::as_str).unwrap_or("source") {
                "source" => {}
                "mapped" => {
                    let rw = match a.get("mode").and_then(Value::as_str).unwrap_or("ro") {
                        "ro" => false,
                        "rw" => true,
                        m => {
                            return Err(Error::InvalidArgument(format!("mode {m:?}: ro or rw")));
                        }
                    };
                    let env = s("env")?;
                    let mount = a
                        .get("as")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| first_free_drive(&st, env));
                    let r = crate::mapped::request(
                        &st,
                        env,
                        Path::new(s("path")?),
                        rw,
                        &mount,
                        reason,
                    )?;
                    return Ok(
                        json!({"request": r.id, "state": "pending", "kind": "mapped",
                        "env": r.env, "path": r.path, "mode": if r.rw { "rw" } else { "ro" },
                        "as": r.mount, "expires_ms": r.expires_ms,
                        "next": "only the user can approve it (agents must not run vmmate share); \
                                 it applies from the environment's next start; poll share_list"}),
                    );
                }
                "internet" => {
                    let vendor = a.get("vendor").and_then(Value::as_str);
                    let (r, created) = st.request_device_notifying_vendor(
                        s("env")?,
                        "internet",
                        None,
                        vendor,
                        reason,
                    )?;
                    if serves_agent && created {
                        let _ = crate::apps::post_agent_request(&r.id);
                    }
                    let mut out = json!({
                        "request": r.id,
                        "state": "pending",
                        "kind": r.kind,
                        "env": r.env,
                        "expires_ms": r.expires_ms,
                        "next": format!(
                            "The person sees a question in VMMate's menu bar (or: vmmate share approve {} in a terminal). Ask them, then call network_set with internet: true. The environment stays offline until then.",
                            r.id
                        ),
                    });
                    if let Some(v) = &r.vendor {
                        out["vendor"] = json!(v);
                    }
                    return Ok(out);
                }
                "use" => {
                    let (r, created) =
                        st.request_device_notifying(s("env")?, "use", None, reason)?;
                    if serves_agent && created {
                        let _ = crate::apps::post_agent_request(&r.id);
                    }
                    return Ok(json!({
                        "request": r.id,
                        "state": "pending",
                        "kind": r.kind,
                        "env": r.env,
                        "expires_ms": r.expires_ms,
                        "next": format!(
                            "The person sees a question in VMMate's menu bar (or: vmmate share approve {} in a terminal). Ask them, then try again.",
                            r.id
                        ),
                    }));
                }
                k @ ("microphone" | "camera" | "clipboard" | "controllers" | "lan" | "inbound") => {
                    // `mode` is the clipboard's direction; other devices ignore it
                    let direction = if k == "clipboard" {
                        a.get("mode").and_then(Value::as_str)
                    } else {
                        None
                    };
                    let r = st.request_device(s("env")?, k, direction, reason)?;
                    return Ok(json!({"request": r.id, "state": "pending", "kind": r.kind,
                        "env": r.env, "direction": r.direction, "expires_ms": r.expires_ms,
                        "next": "only the user can approve it (agents must not run vmmate share); \
                                 it applies from the environment's next start; poll share_list"}));
                }
                k => {
                    return Err(Error::InvalidArgument(format!(
                        "kind {k:?}: source, mapped, microphone, camera, clipboard, controllers, lan, inbound, internet or use"
                    )));
                }
            }
            let (r, created) = st.request_notifying(
                Path::new(s("path")?),
                a.get("outputs").and_then(Value::as_bool).unwrap_or(false),
                a.get("reason").and_then(Value::as_str).unwrap_or(""),
            )?;
            if serves_agent && created {
                let _ = crate::apps::post_agent_request(&r.id);
            }
            Ok(
                json!({"request": r.id, "state": "pending", "path": r.path, "outputs": r.outputs,
                      "expires_ms": r.expires_ms,
                      "next": "only the user can approve it (agents must not run vmmate share); poll share_list"}),
            )
        })(),
        "share_list" => st.list(),
        // (mcp.rs handles share_revoke: a device grant also ends the environment's sessions)
        "share_revoke" => (|| st.revoke_any(s("id")?).map(|(v, _)| v))(),
        _ => return None,
    })
}

/// Catalogue entries of the share tools.
pub fn tool_schemas() -> Vec<Value> {
    vec![
        json!({"name": "share_request",
               "description": "Ask the person to let VMMate read a Mac folder (or file) for install and recipe_run (kind source), to let one environment's apps see a Mac folder (kind mapped, with env), to let an agent-created environment use the internet or a launcher vendor's servers (kind internet, with env and optional vendor: off by default, covers every program in the environment including ones added later, only the person can allow it), to let AI agents use a person-made environment (kind use, with env: required before changing, destroying or running programs in a person's environment), or to let one environment's apps use the Mac's microphone, camera, clipboard, external game controllers, local network or inbound UDP (kind microphone/camera/clipboard/controllers/lan/inbound, with env; approved in a terminal). Agents cannot read Mac files into an environment otherwise (kind needs_grant), agent environments stay offline until the person allows internet access, and environments see no capture device, no Mac clipboard (copy and paste between their own apps still works) and no game controller without the grant. Only asks: the person approves or denies it in VMMate or via vmmate share outside MCP; nothing is granted until then. Folders inside your home folder (not ~/Library or hidden folders) or on an external volume.",
               "inputSchema": {"type": "object", "properties": {
                   "kind": {"type": "string", "enum": ["source", "mapped", "microphone", "camera", "clipboard", "controllers", "lan", "inbound", "internet", "use"], "description": "source: VMMate itself reads it for install / recipe_run (default); mapped: the environment's Windows apps see the folder (with env, mode, as); internet: let an agent-created environment's Windows apps use the internet, or with vendor one launcher vendor's fixed list of servers (off by default, covers every program in it including ones added later; only the person can allow it in VMMate or with vmmate share approve; refused for environments on the always-offline list); use: let AI agents use a person-made environment (online or offline; only the person can allow it in VMMate or with vmmate share approve); microphone/camera: the environment's apps may use that device; clipboard: they paste what is copied on the Mac (mode in, the default) or also copy to the Mac (mode both), with display desktop; controllers: they use external game controllers (XInput through VMMate's controller service with any services; raw HID with services rust-gamepads, lean or wine); lan: an internet environment's apps may reach the local network (docs/designs/network.md; terminal approval); inbound: they receive UDP from any address on their ports (peer-to-peer games; terminal approval); mapped and devices apply from the environment's next start"},
                   "vendor": {"type": "string", "enum": ["epic", "rockstar", "ea", "battlenet", "gog", "ubisoft"], "description": "With kind internet: ask only for that launcher vendor's fixed list of servers (never turns on whole internet or another vendor)"},
                   "mode": {"type": "string", "enum": ["ro", "rw", "in", "both"], "description": "mapped: ro (read-only, default) or rw (read-write); clipboard: in (Mac to Windows only, default) or both"},
                   "as": {"type": "string", "description": "mapped: a drive letter D:..Y: (default: the first free) or a folder name in the Windows profile"},
                   "env": {"type": "string", "description": "The environment: required for mapped, internet, use, microphone, camera, clipboard, controllers, lan and inbound"},
                   "path": {"type": "string", "description": "Absolute path of the Mac folder or file"},
                   "outputs": {"type": "boolean", "description": "Also let recipe_run write its verified copy there"},
                   "reason": {"type": "string", "description": "Why, in a sentence: shown to the user"}},
                 "required": ["reason"], "additionalProperties": false}}),
        json!({"name": "share_list",
               "description": "The Mac folders the person has shared with VMMate (sources), the folders environments see (mapped), the environments' device, internet and use grants (devices) and the share requests still waiting.",
               "inputSchema": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}}),
        json!({"name": "share_revoke",
               "description": "Stop sharing a source, or take a mapped folder, internet grant, use grant, or device grant (microphone, camera, clipboard, controllers, lan, inbound) back (a mapped folder, internet grant, use grant, or device grant also stops the environment's apps at once). An agent may revoke sources, its own use grant, or grants on agent-made environments; revoking other grants of a person's environment requires the use grant of that environment.",
               "inputSchema": {"type": "object", "properties": {"id": {"type": "string", "description": "Source or device grant id from share_list"}},
                 "required": ["id"], "additionalProperties": false}}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn homes(root: &Path) -> Homes {
        Homes {
            user: root.join("Users/u"),
            vmmate: vec![root.join("Users/u/.vmmate")],
            known: true,
        }
    }

    #[test]
    fn open_within_refuses_a_component_swapped_for_a_link_after_the_check() {
        let t = std::env::temp_dir().join(format!("vmm-within-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let t = {
            std::fs::create_dir_all(&t).unwrap();
            std::fs::canonicalize(&t).unwrap()
        };
        let c = t.join("bottle/drive_c");
        std::fs::create_dir_all(c.join("Program Files/App")).unwrap();
        std::fs::write(c.join("Program Files/App/a.exe"), b"x").unwrap();
        let outside = t.join("outside");
        std::fs::create_dir_all(outside.join("Program Files/App")).unwrap();
        std::fs::write(outside.join("Program Files/App/secret"), b"s").unwrap();
        let src = c.join("Program Files/App");
        // the check: inside, opened from the folder's descriptor
        let (_fd, got, root) = open_within(&c, &src).unwrap();
        assert!(path_within(&got.path, &root.path, got.case_sensitive));
        assert!(open_within(&c, &c.join("Program Files/../../x")).is_err());
        assert!(open_within(&c, &t.join("elsewhere")).is_err());
        // then drive_c is swapped for a link to a folder outside: the open fails
        std::fs::rename(&c, t.join("bottle/drive_c.old")).unwrap();
        std::os::unix::fs::symlink(&outside, &c).unwrap();
        assert!(open_within(&c, &src).is_err());
        assert!(open_dir_nofollow_any(&c).is_err());
        // and a component below it swapped for a link
        std::fs::remove_file(&c).unwrap();
        std::fs::rename(t.join("bottle/drive_c.old"), &c).unwrap();
        std::fs::rename(c.join("Program Files"), c.join("pf.old")).unwrap();
        std::os::unix::fs::symlink(outside.join("Program Files"), c.join("Program Files")).unwrap();
        assert!(open_within(&c, &src).is_err());
        // a parent of the folder swapped for a link
        std::fs::remove_file(c.join("Program Files")).unwrap();
        std::fs::rename(c.join("pf.old"), c.join("Program Files")).unwrap();
        std::fs::rename(t.join("bottle"), t.join("bottle.real")).unwrap();
        std::os::unix::fs::symlink(t.join("bottle.real"), t.join("bottle")).unwrap();
        assert!(open_within(&c, &src).is_err());
        let _ = std::fs::remove_dir_all(&t);
    }

    fn ck(p: &Path) -> Checked {
        Checked {
            path: p.to_path_buf(),
            volume: String::new(),
            file_id: 1,
            is_dir: true,
            network: false,
            case_sensitive: false,
            size: 0,
            nlink: 1,
        }
    }

    #[test]
    fn rules() {
        let r = Path::new("/r");
        let h = homes(r);
        let ok = |p: &str, a: Asker| check_rules(&ck(Path::new(p)), a, &h).is_ok();
        // never, for anyone
        for p in [
            "/",
            "/Users",
            "/r/Users/u",
            "/r/Users",
            "/r",
            "/Volumes",
            "/r/Users/u/.ssh",
            "/r/Users/u/p/.ssh/x",
            "/r/Users/u/Library/Keychains",
            "/r/Users/u/p/.GnuPG",
            "/r/Users/u/.vmmate/cache",
            "/Library",
            "/Applications",
            "/Volumes/Disk",
            "/System/Volumes/Data/r/Users/u",
        ] {
            assert!(!ok(p, Asker::Person), "{p}");
            assert!(!ok(p, Asker::Agent), "{p}");
        }
        // the person may add any other folder, agents only below home or on a volume
        for p in ["/r/Users/u/Library/Bottles/x", "/opt/x"] {
            assert!(ok(p, Asker::Person), "{p}");
            assert!(!ok(p, Asker::Agent), "{p}");
        }
        for p in [
            "/r/Users/u/Projects/a",
            "/r/Users/u/Documents",
            "/Volumes/Disk/x",
        ] {
            assert!(ok(p, Asker::Agent), "{p}");
        }
        for p in [
            "/Volumes/com.apple.TimeMachine.localsnapshots/x",
            "/r/Users/u/.config/x",
            "/r/Users/u/Library",
            "/r/Users/u/library/x",
            "/r/users/U/LIBRARY/x",
            "/volumes/Disk",
            "/r/USERS/u",
        ] {
            assert!(!ok(p, Asker::Agent), "{p}");
        }
    }

    #[test]
    fn request_approve_source_flow() {
        let root = std::env::temp_dir().join(format!("vmm-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        std::fs::write(shared.join("sub/f.txt"), b"x").unwrap();
        let st = Store::new(&root.join("home"));
        let (_fd, f) = open_source(&shared.join("sub/f.txt")).unwrap();
        // nothing shared yet
        assert!(matches!(st.require(&f, false), Err(Error::NeedsGrant(_))));
        // the person adds it (agents' strict rules would refuse a temp dir outside home)
        let s = st.add_source(&shared, false, "cli").unwrap();
        assert!(st.require(&f, false).is_ok());
        // outputs not granted
        assert!(matches!(st.require(&f, true), Err(Error::NeedsGrant(_))));
        // a sibling is not inside
        let (_fd2, sib) = open_source(&root).unwrap();
        assert!(st.require(&sib, false).is_err());
        // replaced folder at the same path: suspended
        std::fs::rename(&shared, root.join("old")).unwrap();
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        std::fs::write(shared.join("sub/f.txt"), b"y").unwrap();
        let (_fd3, f2) = open_source(&shared.join("sub/f.txt")).unwrap();
        assert!(st.require(&f2, false).is_err());
        assert_eq!(st.list().unwrap()["sources"][0]["state"], "suspended");
        st.revoke(&s.id).unwrap();
        assert!(st.sources().unwrap().is_empty());
        // requests: approval re-checks with the agent rules (a temp dir is outside home: refused
        // at request time already)
        assert!(st.request(&shared, false, "why").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A stored source is opened with no link anywhere on its path: the folder or a parent
    /// swapped for a link ends it (nothing resolves where the link leads); untouched it is
    /// current, compared on the descriptor's volume and file id.
    #[test]
    fn a_source_swapped_for_a_link_is_not_current() {
        let root = std::env::temp_dir().join(format!("vmm-grants-cur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/Shared")).unwrap();
        std::fs::create_dir_all(root.join("outside/Shared")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let st = Store::new(&root.join("home"));
        let s = st.add_source(&root.join("a/Shared"), false, "cli").unwrap();
        assert!(Store::current(&s));
        // the folder itself swapped for a link
        std::fs::rename(root.join("a/Shared"), root.join("a/Shared.old")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/Shared"), root.join("a/Shared")).unwrap();
        assert!(!Store::current(&s));
        assert!(open_canonical(&s.path).is_err());
        // a parent swapped for one, leading back to the very same folder
        std::fs::remove_file(root.join("a/Shared")).unwrap();
        std::fs::rename(root.join("a/Shared.old"), root.join("a/Shared")).unwrap();
        assert!(Store::current(&s));
        std::fs::rename(root.join("a"), root.join("b")).unwrap();
        std::os::unix::fs::symlink(root.join("b"), root.join("a")).unwrap();
        assert!(!Store::current(&s));
        // only a canonical spelling is taken
        assert!(open_canonical(Path::new("relative/x")).is_err());
        assert!(open_canonical(&root.join("b/../b/Shared")).is_err());
        assert!(open_canonical(&root.join("b/Shared")).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A person's spelling may go through a link (resolved to the same canonical path as
    /// before); a parent swapped for a link between that resolution and the open is refused.
    #[test]
    fn open_source_refuses_a_link_swapped_in_after_resolving() {
        let root = std::env::temp_dir().join(format!("vmm-grants-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/Shared")).unwrap();
        std::fs::create_dir_all(root.join("outside/Shared")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        std::os::unix::fs::symlink(root.join("a"), root.join("l")).unwrap();
        let (_fd, c) = open_source(&root.join("l/Shared")).unwrap();
        assert_eq!(c.path, root.join("a/Shared"));
        let (_fd, c) = open_source(&root.join("a/../a/Shared")).unwrap();
        assert_eq!(c.path, root.join("a/Shared"));
        let r = root.clone();
        AFTER_RESOLVE.with(|f| {
            f.set(Some(Box::new(move || {
                std::fs::rename(r.join("a"), r.join("a.old")).unwrap();
                std::os::unix::fs::symlink(r.join("outside"), r.join("a")).unwrap();
            })))
        });
        assert!(matches!(
            open_source(&root.join("l/Shared")),
            Err(Error::PolicyViolation(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// No device or FIFO is ever opened, whatever the spelling's case (a case-insensitive
    /// volume reaches /dev as /DEV), and a FIFO does not block the call.
    #[test]
    fn open_source_never_opens_a_device_or_fifo() {
        for p in ["/dev/null", "/DEV/null", "/Dev/../dev/null", "/dev"] {
            assert!(open_source(Path::new(p)).is_err(), "{p}");
        }
        let root = std::env::temp_dir().join(format!("vmm-grants-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: fifo is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(matches!(
            open_source(&root.join("fifo")),
            Err(Error::PolicyViolation(_))
        ));
        assert!(open_canonical(&root.join("fifo")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agents_are_gated_before_anything_is_opened() {
        let root = std::env::temp_dir().join(format!("vmm-grants-pre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("Shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        let st = Store::new(&root.join("home"));
        let shared = std::fs::canonicalize(&shared).unwrap();
        st.add_source(&shared, false, "cli").unwrap();
        // inside by spelling (any case), even when the file does not exist yet
        assert!(
            st.agent_pregate(&shared.join("sub/missing.exe"), false)
                .is_ok()
        );
        let upper = PathBuf::from(shared.to_string_lossy().to_uppercase());
        assert!(st.agent_pregate(&upper.join("x"), false).is_ok());
        // outside, through `..`, relative, or needing outputs: needs_grant naming the path as given
        for (p, out) in [
            (root.join("other/x"), false),
            (shared.join("../other/x"), false),
            (PathBuf::from("rel/x"), false),
            (shared.join("sub/x"), true),
        ] {
            match st.agent_pregate(&p, out) {
                Err(Error::NeedsGrant(m)) => {
                    assert!(m.starts_with(&p.display().to_string()), "{m}")
                }
                r => panic!("{p:?}: {r:?}"),
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_requests_are_judged_by_spelling_first() {
        let h = Homes {
            user: PathBuf::from("/Users/u"),
            vmmate: vec![PathBuf::from("/Users/u/.vmmate")],
            known: true,
        };
        for p in [
            "/Users/u/Projects/a",
            "/users/U/Documents/x.vmset",
            "/Volumes/Disk/x",
        ] {
            assert!(agent_spelling_ok(Path::new(p), &h), "{p}");
        }
        for p in [
            "/net/host/share",
            "/Network/Servers/x",
            "/dev/cu.usbserial",
            "/Users/u",
            "/Users/u/Library/x",
            "/Users/u/.ssh",
            "/Users/u/a/../../other",
            "/Users/other/x",
            "/Volumes/Disk",
            "/Volumes/.timemachine/x",
            "relative/x",
        ] {
            assert!(!agent_spelling_ok(Path::new(p), &h), "{p}");
        }
        assert!(!agent_spelling_ok(
            Path::new("/Users/u/Projects"),
            &Homes { known: false, ..h }
        ));
    }

    #[test]
    fn agents_open_only_inside_a_source_and_never_through_a_link() {
        let root = std::env::temp_dir().join(format!("vmm-grants-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let shared = root.join("Shared");
        std::fs::create_dir_all(shared.join("sub/deep")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::fs::write(shared.join("sub/deep/f.txt"), b"x").unwrap();
        std::fs::write(root.join("outside/secret"), b"s").unwrap();
        std::os::unix::fs::symlink(root.join("outside"), shared.join("sub/out")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/secret"), shared.join("leak")).unwrap();
        let st = Store::new(&root.join("home"));
        let shared = std::fs::canonicalize(&shared).unwrap();
        st.add_source(&shared, false, "cli").unwrap();
        // a file below the source, by any case of its spelling
        let (_fd, c) = st
            .open_for_agent(&shared.join("sub/deep/f.txt"), false)
            .unwrap();
        assert!(!c.is_dir);
        // any other spelling of it is refused (recipe_run later reads by the agent's path)
        let upper = PathBuf::from(shared.to_string_lossy().to_uppercase());
        assert!(matches!(
            st.open_for_agent(&upper.join("sub/deep/f.txt"), false),
            Err(Error::PolicyViolation(_))
        ));
        // a link anywhere below the source is refused, not followed
        for p in [shared.join("sub/out/secret"), shared.join("leak")] {
            assert!(
                matches!(st.open_for_agent(&p, false), Err(Error::PolicyViolation(_))),
                "{p:?}"
            );
        }
        // outside every source: needs_grant without anything opened
        assert!(matches!(
            st.open_for_agent(&root.join("outside/secret"), false),
            Err(Error::NeedsGrant(_))
        ));
        // a folder with a hard-linked file inside is found
        let (fd, _) = st.open_for_agent(&shared.join("sub"), false).unwrap();
        assert_eq!(find_hard_link(&fd).unwrap(), None);
        std::fs::hard_link(shared.join("sub/deep/f.txt"), root.join("outside/twin")).unwrap();
        let (fd, _) = st.open_for_agent(&shared.join("sub"), false).unwrap();
        assert_eq!(
            find_hard_link(&fd).unwrap(),
            Some(PathBuf::from("deep/f.txt"))
        );
        assert!(
            st.open_for_agent(&shared.join("sub/deep/f.txt"), false)
                .is_err()
        );
        // the folder swapped for another at the same path: no longer the source
        std::fs::rename(&shared, root.join("old")).unwrap();
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        assert!(st.open_for_agent(&shared.join("sub"), false).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_swapped_for_a_link_ends_before_anything_resolves_it() {
        let root = std::env::temp_dir().join(format!("vmm-grants-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/Shared")).unwrap();
        std::fs::create_dir_all(root.join("outside/Shared")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let st = Store::new(&root.join("home"));
        let s = st.add_source(&root.join("a/Shared"), false, "cli").unwrap();
        let calls = || OPEN_SOURCE_CALLS.with(|n| n.get());
        let before = calls();
        assert!(Store::current(&s));
        assert_eq!(
            calls(),
            before,
            "a real folder is opened as stored (open_canonical), never through open_source"
        );
        // the folder itself swapped for a guest link
        std::fs::rename(root.join("a/Shared"), root.join("a/Shared.old")).unwrap();
        std::os::unix::fs::symlink(root.join("outside/Shared"), root.join("a/Shared")).unwrap();
        let before = calls();
        assert!(!Store::current(&s));
        assert_eq!(calls(), before, "the link was resolved");
        // a parent swapped for one
        std::fs::remove_file(root.join("a/Shared")).unwrap();
        std::fs::rename(root.join("a/Shared.old"), root.join("a/Shared")).unwrap();
        std::fs::rename(root.join("a"), root.join("a.old")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), root.join("a")).unwrap();
        let before = calls();
        assert!(!Store::current(&s));
        assert_eq!(calls(), before, "the parent link was resolved");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_persons_relative_paths_become_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let mut a = json!({"env": "e", "path": "app.exe"});
        absolutize_call_args("install", &mut a);
        assert_eq!(a["path"], json!(cwd.join("app.exe").to_string_lossy()));
        let mut r = json!({"file": "/abs/x.vmset", "session_output": "out.vmset"});
        absolutize_call_args("recipe_run", &mut r);
        assert_eq!(r["file"], "/abs/x.vmset");
        assert_eq!(
            r["session_output"],
            json!(cwd.join("out.vmset").to_string_lossy())
        );
        let mut o = json!({"exe": "rel"});
        absolutize_call_args("launch", &mut o);
        assert_eq!(o["exe"], "rel");

        // run_windows_program: relative Mac path becomes absolute, C:\ path stays unchanged.
        let mut rwp = json!({"path": "tool.exe"});
        absolutize_call_args("run_windows_program", &mut rwp);
        assert_eq!(rwp["path"], json!(cwd.join("tool.exe").to_string_lossy()));
        let mut rwp_dos = json!({"env": "e", "path": "C:\\Tools\\tool.exe"});
        absolutize_call_args("run_windows_program", &mut rwp_dos);
        assert_eq!(rwp_dos["path"], "C:\\Tools\\tool.exe");

        // Wrapped inside more_tools: inner host paths are absolutized too.
        let mut wrapped = json!({"tool": "run_windows_program", "args": {"path": "sub/app.exe"}});
        absolutize_call_args("more_tools", &mut wrapped);
        assert_eq!(
            wrapped["args"]["path"],
            json!(cwd.join("sub/app.exe").to_string_lossy())
        );
        let mut wrapped_inst = json!({"tool": "install", "args": {"env": "e", "path": "x.exe"}});
        absolutize_call_args("more_tools", &mut wrapped_inst);
        assert_eq!(
            wrapped_inst["args"]["path"],
            json!(cwd.join("x.exe").to_string_lossy())
        );
    }

    #[test]
    fn untrusted_text_shows_hidden_characters() {
        assert_eq!(
            untrusted_text("a\u{202e}b\nc\u{200b}", 100),
            "a\\u{202e}b\\u{000a}c\\u{200b}"
        );
        assert_eq!(
            untrusted_text("x\"y\u{2028}z\u{2029}w\u{00ad}v\u{061c}", 100),
            "x\\u{0022}y\\u{2028}z\\u{2029}w\\u{00ad}v\\u{061c}"
        );
        assert_eq!(untrusted_text("abcdef", 3), "abc");
    }

    #[test]
    fn devices_are_never_opened() {
        assert!(open_source(Path::new("/dev/null")).is_err());
        assert!(open_source(Path::new("/dev/../dev/null")).is_err());
    }

    #[test]
    fn device_grants_are_per_environment_and_only_the_person_adds_them() {
        let root = std::env::temp_dir().join(format!("vmm-grants-dev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::fs::write(root.join("envs/00aa.json"), b"{}").unwrap();
        let st = Store::new(&root);
        assert_eq!(st.capture_for("00aa"), Capture::default());
        // unknown environment, bad kind, bad id
        assert!(st.add_device("00bb", "microphone", None, "cli").is_err());
        assert!(st.add_device("00aa", "screen", None, "cli").is_err());
        assert!(st.add_device("../x", "microphone", None, "cli").is_err());
        // an agent's request grants nothing until approved
        let r = st
            .request_device("00aa", "microphone", None, "voice chat\u{202e}")
            .unwrap();
        assert_eq!(st.capture_for("00aa"), Capture::default());
        assert!(r.reason.contains("\\u{202e}"));
        assert_eq!(
            st.request_device("00aa", "microphone", None, "again")
                .unwrap()
                .id,
            r.id
        );
        st.approve(&r.id).unwrap();
        assert_eq!(
            st.capture_for("00aa"),
            Capture {
                mic: true,
                ..Default::default()
            }
        );
        assert_eq!(st.capture_for("00aa").env_value(), "mic");
        // another environment holds nothing
        assert_eq!(st.capture_for("00ab"), Capture::default());
        let cam = st.add_device("00aa", "camera", None, "cli").unwrap();
        assert_eq!(st.capture_for("00aa").env_value(), "mic,camera");
        let list = st.list().unwrap();
        assert_eq!(list["devices"].as_array().unwrap().len(), 2);
        // revoking returns the environment whose sessions must end
        let (_, env) = st.revoke_any(&cam.id).unwrap();
        assert_eq!(env.as_deref(), Some("00aa"));
        assert_eq!(st.capture_for("00aa").env_value(), "mic");
        st.forget_env("00aa").unwrap();
        assert_eq!(st.capture_for("00aa"), Capture::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The clipboard and game controllers (design 1.5): per environment, the clipboard Mac to
    /// Windows only unless "both" is asked for; a direction only for the clipboard; a request
    /// grants nothing until the person approves it; revoke, forget_env.
    #[test]
    fn clipboard_and_controller_grants() {
        let root = std::env::temp_dir().join(format!("vmm-grants-clip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::fs::write(root.join("envs/00aa.json"), b"{}").unwrap();
        std::fs::write(root.join("envs/00ab.json"), b"{}").unwrap();
        let st = Store::new(&root);
        assert!(
            st.add_device("00aa", "clipboard", Some("out"), "cli")
                .is_err()
        );
        assert!(
            st.add_device("00aa", "controllers", Some("in"), "cli")
                .is_err()
        );
        assert!(
            st.add_device("00aa", "microphone", Some("both"), "cli")
                .is_err()
        );
        assert!(
            st.request_device("00aa", "clipboard", Some("rw"), "x")
                .is_err()
        );
        let r = st
            .request_device("00aa", "clipboard", None, "paste a licence key")
            .unwrap();
        assert_eq!(r.direction.as_deref(), Some("in"));
        assert_eq!(st.capture_for("00aa"), Capture::default());
        // a request for the other direction is its own request
        let both = st
            .request_device("00aa", "clipboard", Some("both"), "x")
            .unwrap();
        assert_ne!(both.id, r.id);
        st.deny(&both.id).unwrap();
        st.approve(&r.id).unwrap();
        assert_eq!(st.capture_for("00aa").clipboard, Clipboard::In);
        assert_eq!(st.capture_for("00aa").devices_value(), "clipboard-in");
        assert_eq!(st.capture_for("00ab"), Capture::default());
        // the person widens it: the same grant, now both ways
        let g = st
            .add_device("00aa", "clipboard", Some("both"), "cli")
            .unwrap();
        assert_eq!(st.capture_for("00aa").clipboard, Clipboard::Both);
        assert_eq!(st.devices().unwrap().len(), 1);
        // narrowing it back is reported (the CLI then stops the environment); widening is not
        let (_, narrowed) = st
            .add_device_narrowing("00aa", "clipboard", None, "cli")
            .unwrap();
        assert!(narrowed);
        let (_, narrowed) = st
            .add_device_narrowing("00aa", "clipboard", Some("both"), "cli")
            .unwrap();
        assert!(!narrowed);
        let pad = st.add_device("00aa", "controllers", None, "cli").unwrap();
        assert_eq!(pad.direction, None);
        assert_eq!(
            st.capture_for("00aa").devices_value(),
            "clipboard,controllers"
        );
        assert_eq!(st.capture_for("00aa").env_value(), "");
        let list = st.list().unwrap();
        let devs = list["devices"].as_array().unwrap();
        assert!(
            devs.iter()
                .any(|d| d["kind"] == "clipboard" && d["direction"] == "both")
        );
        assert!(
            devs.iter()
                .any(|d| d["kind"] == "controllers" && d.get("direction").is_none())
        );
        // a grant written without a direction (or an unknown one) is the narrower one
        let mut raw = st.devices().unwrap();
        for d in &mut raw {
            if d.kind == "clipboard" {
                d.direction = Some("sideways".into());
            }
        }
        st.save_devices(raw).unwrap();
        assert_eq!(st.capture_for("00aa").clipboard, Clipboard::In);
        // ... and listed as it is enforced
        assert!(
            st.list().unwrap()["devices"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["kind"] == "clipboard" && d["direction"] == "in")
        );
        let (_, env) = st.revoke_any(&g.id).unwrap();
        assert_eq!(env.as_deref(), Some("00aa"));
        assert_eq!(st.capture_for("00aa").devices_value(), "controllers");
        st.forget_env("00aa").unwrap();
        assert_eq!(st.capture_for("00aa"), Capture::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_approve_tool() {
        for t in tool_schemas() {
            let n = t["name"].as_str().unwrap();
            assert!(
                !n.contains("approve") && !n.contains("add") && !n.contains("grant"),
                "{n}"
            );
        }
    }

    #[test]
    fn handin_folder_allows_regular_files_and_refuses_escapes() {
        let root = std::env::temp_dir().join(format!("vmm-handin-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("outside")).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let home = root.join("home");
        let handin = crate::agent::ensure_handin(&home).unwrap();
        std::fs::create_dir_all(handin.join("sub")).unwrap();
        std::fs::write(handin.join("app.exe"), b"MZ").unwrap();
        std::fs::write(handin.join("sub/nested.exe"), b"MZ").unwrap();
        std::fs::write(home.join("keys"), b"secret").unwrap();
        std::fs::write(root.join("outside/secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(root.join("outside/secret"), handin.join("link.exe")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), handin.join("dirlink")).unwrap();
        std::fs::hard_link(root.join("outside/secret"), handin.join("hardlink.exe")).unwrap();
        std::fs::hard_link(root.join("outside/secret"), handin.join("sub/hl.exe")).unwrap();

        let st = Store::new(&home);
        // Regular file in hand-in opens without a grant.
        let (_fd, c) = st.open_for_agent(&handin.join("app.exe"), false).unwrap();
        assert!(!c.is_dir);
        // Case-insensitive match on hand-in folder name.
        let upper = home.join("HANDIN").join("app.exe");
        assert!(st.open_for_agent(&upper, false).is_ok());
        // Subfolder opens, and find_hard_link catches hard links inside it.
        let (dfd, dc) = st.open_for_agent(&handin.join("sub"), false).unwrap();
        assert!(dc.is_dir);
        assert_eq!(find_hard_link(&dfd).unwrap(), Some(PathBuf::from("hl.exe")));

        // Refused: symlink, hard link, parent traversal, sibling, folder itself, need_outputs=true.
        assert!(matches!(
            st.open_for_agent(&handin.join("link.exe"), false),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.open_for_agent(&handin.join("dirlink/secret"), false),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.open_for_agent(&handin.join("hardlink.exe"), false),
            Err(Error::PolicyViolation(m)) if m.contains("hard links")
        ));
        assert!(matches!(
            st.open_for_agent(&handin.join("../keys"), false),
            Err(Error::NeedsGrant(_))
        ));
        assert!(matches!(
            st.open_for_agent(&home.join("keys"), false),
            Err(Error::NeedsGrant(_))
        ));
        assert!(matches!(
            st.open_for_agent(&handin, false),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.open_for_agent(&handin.join("app.exe"), true),
            Err(Error::NeedsGrant(_))
        ));
        // NeedsGrant suggests the hand-in folder when !need_outputs.
        let Err(Error::NeedsGrant(msg)) = st.open_for_agent(&root.join("outside/secret"), false)
        else {
            panic!("expected NeedsGrant");
        };
        assert!(msg.contains(&handin.display().to_string()), "{msg}");
        assert!(msg.contains("hand-in folder"), "{msg}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn internet_grant_denial_expiry_and_eligibility() {
        let root = std::env::temp_dir().join(format!("vmm-grants-inet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("envs")).unwrap();
        // Person's env, agent's Steam env, and two agent offline envs.
        std::fs::write(
            root.join("envs/00a1.json"),
            serde_json::to_vec(&json!({
                "id": "00a1", "base": "b", "engine": "t", "dir": "/x", "agent_created": false, "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("envs/00a2.json"),
            serde_json::to_vec(&json!({
                "id": "00a2", "base": "b", "engine": "t", "dir": "/x", "agent_created": true, "egress": "steam", "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        let e3_raw = serde_json::to_vec(&json!({
            "id": "00a3", "base": "b", "engine": "t", "dir": "/x", "agent_created": true, "created_ms": now_ms()
        }))
        .unwrap();
        std::fs::write(root.join("envs/00a3.json"), &e3_raw).unwrap();
        std::fs::write(
            root.join("envs/00a4.json"),
            serde_json::to_vec(&json!({
                "id": "00a4", "base": "b", "engine": "t", "dir": "/x", "agent_created": true, "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("envs/00a5.json"),
            serde_json::to_vec(&json!({
                "id": "00a5", "base": "b", "engine": "t", "dir": "/x", "agent_created": false, "egress": "internet", "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        let st = Store::new(&root);

        // Person's offline and online environments are refused for internet grants; Steam env is
        // InvalidArgument.
        assert!(matches!(
            st.request_device("00a1", "internet", None, "why"),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.add_device("00a1", "internet", None, "cli"),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.request_device("00a5", "internet", None, "why"),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.add_device("00a5", "internet", None, "cli"),
            Err(Error::PolicyViolation(_))
        ));
        assert!(matches!(
            st.request_device("00a2", "internet", None, "why"),
            Err(Error::InvalidArgument(_))
        ));

        // Kind "use" is for the person's environments (online or offline); agent-made is
        // InvalidArgument (not needed).
        assert!(matches!(
            st.request_device("00a3", "use", None, "use it"),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            st.add_device("00a3", "use", None, "cli"),
            Err(Error::InvalidArgument(_))
        ));
        let p_req = st
            .request_device("00a5", "use", None, "use your environment")
            .unwrap();
        st.approve(&p_req.id).unwrap();
        assert!(st.has_device("00a5", "use"));
        let u_prompt = device_confirm_prompt(&root, "00a5", "use", None, None);
        assert!(
            u_prompt.starts_with("Let AI agents use your Windows environment 00a5"),
            "{u_prompt}"
        );
        assert!(
            u_prompt.contains("Agents could open, copy out, change or delete what is in it"),
            "{u_prompt}"
        );
        assert!(
            u_prompt.contains("VMMate remembers your answer for this environment."),
            "{u_prompt}"
        );
        // Denial for "use" is remembered with its own text and cleared by add_device.
        let u_req = st
            .request_device("00a1", "use", None, "use your environment")
            .unwrap();
        st.deny(&u_req.id).unwrap();
        match st.request_device("00a1", "use", None, "again") {
            Err(Error::PolicyViolation(m)) => {
                assert_eq!(
                    m,
                    "the person said no to agents using environment 00a1; don't ask again. \
                     They can allow it with `vmmate share device add 00a1 use`. \
                     Use an environment of your own."
                );
            }
            other => panic!("expected PolicyViolation, got {other:?}"),
        }
        st.add_device("00a1", "use", None, "cli").unwrap();
        assert!(st.has_device("00a1", "use"));

        // Agent's offline environment: request deduplicates, approve adds the grant and leaves
        // the environment record untouched.
        let (r1, created1) = st
            .request_device_notifying("00a3", "internet", None, "fetch docs")
            .unwrap();
        assert!(created1);
        let (r2, created2) = st
            .request_device_notifying("00a3", "internet", None, "again")
            .unwrap();
        assert!(!created2);
        assert_eq!(r1.id, r2.id);
        assert!(!st.has_device("00a3", "internet"));
        st.approve(&r1.id).unwrap();
        assert!(st.has_device("00a3", "internet"));
        assert_eq!(
            std::fs::read(root.join("envs/00a3.json")).unwrap(),
            e3_raw,
            "approve adds the grant and nothing else"
        );

        // Confirmation prompt for internet states scope clearly, and VMMate's question precedes
        // the agent's escaped words and the "Type yes:" prompt.
        let prompt = device_confirm_prompt(&root, "00a3", "internet", None, None);
        assert!(
            prompt.starts_with("Let Windows programs in environment 00a3"),
            "{prompt}"
        );
        assert!(prompt.contains("use the internet?"), "{prompt}");
        assert!(
            prompt.contains("Every program in it, also ones added later"),
            "{prompt}"
        );
        assert!(
            prompt.contains("never reaches this Mac or your local network"),
            "{prompt}"
        );
        assert!(
            prompt.contains("VMMate remembers your answer for this environment."),
            "{prompt}"
        );
        let full = format_device_confirm(
            &root,
            "00a3",
            "internet",
            None,
            None,
            Some("need \"docs\"\u{2028}now"),
        );
        let q_pos = full
            .find("Let Windows programs in environment 00a3")
            .unwrap();
        let a_pos = full.find("The agent wrote, unchecked: \"").unwrap();
        let y_pos = full.find("Type yes: ").unwrap();
        assert!(q_pos < a_pos && a_pos < y_pos, "{full}");
        assert!(
            full.contains("need \\u{0022}docs\\u{0022}\\u{2028}now"),
            "{full}"
        );
        let src_req = Request {
            id: new_id("req"),
            kind: "source".into(),
            asked: "/Users/a/docs".into(),
            path: PathBuf::from("/Users/a/docs"),
            volume: "vol".into(),
            file_id: 1,
            outputs: false,
            reason: "read \"file\"".into(),
            requested_ms: now_ms(),
            expires_ms: now_ms() + REQUEST_TTL_MS,
            env: None,
            rw: false,
            mount: None,
            direction: None,
            vendor: None,
        };
        let src_text = format_source_approve(&src_req);
        let sq_pos = src_text.find("Let VMMate read this Mac").unwrap();
        let sa_pos = src_text.find("The agent wrote, unchecked: \"").unwrap();
        let sy_pos = src_text.find("Type yes: ").unwrap();
        assert!(sq_pos < sa_pos && sa_pos < sy_pos, "{src_text}");
        assert!(
            src_text.contains("read \\u{0022}file\\u{0022}"),
            "{src_text}"
        );

        // Denial is remembered in device-denials.json and blocks repeat requests until
        // add_device clears it; forget_env clears both grants and denials.
        let req = st
            .request_device("00a4", "internet", None, "download")
            .unwrap();
        st.deny(&req.id).unwrap();
        match st.request_device("00a4", "internet", None, "please") {
            Err(Error::PolicyViolation(m)) => {
                assert!(m.contains("the person said no to the internet for environment 00a4"));
                assert!(m.contains("vmmate share device add 00a4 internet"));
            }
            other => panic!("expected PolicyViolation, got {other:?}"),
        }
        st.add_device("00a4", "internet", None, "cli").unwrap();
        assert!(st.has_device("00a4", "internet"));
        assert!(st.denials().unwrap().is_empty());

        // Re-deny and verify forget_env clears both grant and denial.
        st.remove_device("00a4", "internet").unwrap();
        let req2 = st
            .request_device("00a4", "internet", None, "again")
            .unwrap();
        st.deny(&req2.id).unwrap();
        st.forget_env("00a4").unwrap();
        assert!(!st.has_device("00a4", "internet"));
        assert!(st.denials().unwrap().is_empty());

        // An expired request is not a denial.
        let expired = Request {
            id: "req-deadbeef00000001".into(),
            kind: "internet".into(),
            asked: "internet for environment 00a4".into(),
            path: PathBuf::new(),
            volume: String::new(),
            file_id: 0,
            outputs: false,
            reason: "old".into(),
            requested_ms: 1,
            expires_ms: 2,
            env: Some("00a4".into()),
            rw: false,
            mount: None,
            direction: None,
            vendor: None,
        };
        st.write_request(&expired).unwrap();
        assert!(matches!(st.deny(&expired.id), Err(Error::NotFound(_))));
        assert!(st.denials().unwrap().is_empty());
        assert!(st.request_device("00a4", "internet", None, "fresh").is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn requests_json_lists_pending_oldest_first_with_program_and_nulls() {
        let root = std::env::temp_dir().join(format!("vmm-grants-reqjson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::fs::create_dir_all(root.join("runs")).unwrap();
        let now = now_ms();
        std::fs::write(
            root.join("envs/00e1.json"),
            serde_json::to_vec(&json!({
                "id": "00e1", "engine": "t", "base": "b", "dir": "/x", "agent_created": true,
                "created_ms": now.saturating_sub(180_000)
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("envs/00e2.json"),
            serde_json::to_vec(&json!({
                "id": "00e2", "engine": "t", "base": "b", "dir": "/x", "agent_created": false,
                "egress": "internet",
                "created_ms": now.saturating_sub(60_000)
            }))
            .unwrap(),
        )
        .unwrap();
        // Two runs for 00e1: older old.exe and newer C:\Tools\jq.exe.
        for (rid, created, exe) in [
            ("r1", now.saturating_sub(120_000), "C:\\old.exe"),
            ("r2", now.saturating_sub(10_000), "C:\\Tools\\jq.exe"),
        ] {
            let dirs = crate::run::RunDirs::new(&root.join("runs"), rid);
            std::fs::create_dir_all(&dirs.record).unwrap();
            let rec = crate::run::RunRecord {
                id: rid.into(),
                env_id: "00e1".into(),
                engine: "none".into(),
                exe: exe.into(),
                args: vec![],
                state: crate::run::RunState::Exited,
                pgid: None,
                leader_start: None,
                created_ms: created,
                ended_ms: Some(created + 100),
                exit_code: Some(0),
                events: vec![],
            };
            std::fs::write(dirs.record_file(), serde_json::to_vec(&rec).unwrap()).unwrap();
        }
        let st = Store::new(&root);
        let mk =
            |id: &str, kind: &str, env: Option<&str>, path: &str, outputs: bool, req_ms: u64| {
                Request {
                    id: id.into(),
                    kind: kind.into(),
                    asked: kind.into(),
                    path: PathBuf::from(path),
                    volume: String::new(),
                    file_id: 0,
                    outputs,
                    reason: format!("reason-{id}"),
                    requested_ms: req_ms,
                    expires_ms: now + 600_000,
                    env: env.map(str::to_string),
                    rw: false,
                    mount: None,
                    direction: None,
                    vendor: None,
                }
            };
        // Write out of chronological order to confirm oldest-first sorting.
        st.write_request(&mk(
            "req-0000000000000003",
            "source",
            None,
            "/Users/a/docs",
            true,
            300,
        ))
        .unwrap();
        st.write_request(&mk(
            "req-0000000000000001",
            "internet",
            Some("00e1"),
            "",
            false,
            100,
        ))
        .unwrap();
        st.write_request(&mk(
            "req-0000000000000002",
            "use",
            Some("00e2"),
            "",
            false,
            200,
        ))
        .unwrap();

        let out = st.requests_json().unwrap();
        let arr = out["requests"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["id"], "req-0000000000000001");
        assert_eq!(arr[0]["kind"], "internet");
        assert_eq!(arr[0]["env"], "00e1");
        assert!(arr[0].get("made_by").is_none());
        assert_eq!(arr[0]["program"], "jq.exe");
        assert!(arr[0]["created_min"].as_u64().is_some_and(|m| m >= 3));
        assert!(arr[0]["path"].is_null());
        assert!(arr[0]["outputs"].is_null());

        assert_eq!(arr[1]["id"], "req-0000000000000002");
        assert_eq!(arr[1]["kind"], "use");
        assert!(arr[1].get("made_by").is_none());
        assert!(arr[1]["program"].is_null());
        assert!(arr[1]["created_min"].as_u64().is_some_and(|m| m >= 1));

        assert_eq!(arr[2]["id"], "req-0000000000000003");
        assert_eq!(arr[2]["kind"], "source");
        assert!(arr[2]["env"].is_null());
        assert!(arr[2].get("made_by").is_none());
        assert!(arr[2]["program"].is_null());
        assert!(arr[2]["created_min"].is_null());
        assert_eq!(arr[2]["path"], "/Users/a/docs");
        assert_eq!(arr[2]["outputs"], true);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parent_check_accepts_own_statusbar_and_refuses_foreign() {
        let root = std::env::temp_dir().join(format!("vmm-grants-parent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        let foreign = root.join("foreign");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&foreign).unwrap();
        let exe = bin.join("vmmate");
        let sb_v = bin.join("vmmate-statusbar");
        let other = bin.join("other-tool");
        let foreign_sb = foreign.join("vmmate-statusbar");
        for f in [&exe, &sb_v, &other, &foreign_sb] {
            std::fs::write(f, b"bin").unwrap();
        }
        let link_exe = root.join("vmmate-link");
        let link_sb = root.join("sb-link");
        std::os::unix::fs::symlink(&exe, &link_exe).unwrap();
        std::os::unix::fs::symlink(&sb_v, &link_sb).unwrap();

        assert!(parent_matches_own_statusbar(&sb_v, &exe));
        assert!(parent_matches_own_statusbar(&link_sb, &link_exe));
        assert!(!parent_matches_own_statusbar(&foreign_sb, &exe));
        assert!(!parent_matches_own_statusbar(&other, &exe));
        assert!(!parent_matches_own_statusbar(&root.join("missing"), &exe));
        // The live test runner is never this binary's own menu-bar app.
        assert!(!parent_is_own_statusbar());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_internet_setting_roundtrip_and_fail_closed() {
        let root = std::env::temp_dir().join(format!("vmm-grants-aginet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(!agent_internet_setting(&root));
        std::fs::write(root.join(AGENT_NETWORK_FILE), b"{not json").unwrap();
        assert!(!agent_internet_setting(&root));
        assert!(set_agent_internet_setting(&root, true).unwrap());
        assert!(agent_internet_setting(&root));
        assert!(!set_agent_internet_setting(&root, false).unwrap());
        assert!(!agent_internet_setting(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn statusbar_share_answer_allow_only_accepts_internet_source_and_use() {
        let root = std::env::temp_dir().join(format!("vmm-grants-sbkind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("envs")).unwrap();
        std::fs::write(
            root.join("envs/00b1.json"),
            serde_json::to_vec(&json!({
                "id": "00b1", "base": "b", "engine": "t", "dir": "/x", "agent_created": true, "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("envs/00b2.json"),
            serde_json::to_vec(&json!({
                "id": "00b2", "base": "b", "engine": "t", "dir": "/x", "agent_created": false, "created_ms": now_ms()
            }))
            .unwrap(),
        )
        .unwrap();
        let st = Store::new(&root);

        // Internet request: allowed directly from statusbar without terminal confirmation.
        let inet = st
            .request_device("00b1", "internet", None, "fetch docs")
            .unwrap();
        let v = answer_allow(&st, &root, &inet.id, true, |_, _| {
            panic!("statusbar must not prompt terminal for internet")
        })
        .unwrap();
        assert_eq!(v, json!({"answered": inet.id, "allowed": true}));
        assert!(st.has_device("00b1", "internet"));

        // Use request: allowed directly from statusbar without terminal confirmation.
        let use_req = st
            .request_device("00b2", "use", None, "use your environment")
            .unwrap();
        let uv = answer_allow(&st, &root, &use_req.id, true, |_, _| {
            panic!("statusbar must not prompt terminal for use")
        })
        .unwrap();
        assert_eq!(uv, json!({"answered": use_req.id, "allowed": true}));
        assert!(st.has_device("00b2", "use"));

        // lan and inbound work via share_request MCP dispatch and require terminal confirmation
        // (never allowed directly from statusbar).
        for kind in ["lan", "inbound"] {
            let res = mcp_dispatch(
                &root,
                true,
                "share_request",
                &json!({"kind": kind, "env": "00b1", "reason": format!("need {kind}")}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(res["kind"], kind);
            assert_eq!(res["state"], "pending");
            let req_id = res["request"].as_str().unwrap();
            let mut prompted = false;
            let err = answer_allow(&st, &root, req_id, true, |_, _| {
                prompted = true;
                Err(Error::PolicyViolation(
                    "approving or granting needs you at a terminal".into(),
                ))
            })
            .unwrap_err();
            assert!(prompted, "{kind} must require terminal");
            assert!(matches!(err, Error::PolicyViolation(_)), "{err}");
            assert!(!st.has_device("00b1", kind));
            st.deny(req_id).unwrap();
        }

        // Non-internet/source device request (e.g. microphone, lan): even from statusbar,
        // requires the terminal confirmation and stays pending if terminal is unavailable.
        let mic = st
            .request_device("00b1", "microphone", None, "record")
            .unwrap();
        let mut prompted = false;
        let err = answer_allow(&st, &root, &mic.id, true, |_, _| {
            prompted = true;
            Err(Error::PolicyViolation(
                "approving or granting needs you at a terminal".into(),
            ))
        })
        .unwrap_err();
        assert!(prompted, "non-internet/source kind must require terminal");
        assert!(matches!(err, Error::PolicyViolation(_)), "{err}");
        assert!(!st.has_device("00b1", "microphone"));
        assert!(
            st.requests().unwrap().iter().any(|r| r.id == mic.id),
            "refused request must remain pending"
        );

        // Mapped request also requires terminal even when from statusbar.
        let mapped = Request {
            id: new_id("req"),
            kind: "mapped".into(),
            asked: "mapped".into(),
            path: PathBuf::from("/Users/a/proj"),
            volume: "vol".into(),
            file_id: 1,
            outputs: false,
            reason: "share folder".into(),
            requested_ms: now_ms(),
            expires_ms: now_ms() + REQUEST_TTL_MS,
            env: Some("00b1".into()),
            rw: false,
            mount: Some("D:".into()),
            direction: None,
            vendor: None,
        };
        st.write_request(&mapped).unwrap();
        let mut prompted_mapped = false;
        let err_m = answer_allow(&st, &root, &mapped.id, true, |_, _| {
            prompted_mapped = true;
            Ok(false)
        })
        .unwrap_err();
        assert!(prompted_mapped);
        assert!(matches!(err_m, Error::PolicyViolation(_)), "{err_m}");
        assert!(st.requests().unwrap().iter().any(|r| r.id == mapped.id));

        // Direct store check also rejects disallowed kinds without deleting the request,
        // while allowing `source` through the kind check without prompting a terminal.
        assert!(matches!(
            st.approve_checked(&mic.id, Some(STATUSBAR_ALLOW_KINDS)),
            Err(Error::PolicyViolation(_))
        ));
        assert!(st.requests().unwrap().iter().any(|r| r.id == mic.id));

        let src = Request {
            id: new_id("req"),
            kind: "source".into(),
            asked: "/tmp/nonexistent".into(),
            path: PathBuf::from("/tmp/nonexistent"),
            volume: "vol".into(),
            file_id: 1,
            outputs: false,
            reason: "read folder".into(),
            requested_ms: now_ms(),
            expires_ms: now_ms() + REQUEST_TTL_MS,
            env: None,
            rw: false,
            mount: None,
            direction: None,
            vendor: None,
        };
        st.write_request(&src).unwrap();
        let mut prompted_src = false;
        let _ = answer_allow(&st, &root, &src.id, true, |_, _| {
            prompted_src = true;
            Ok(false)
        });
        assert!(
            !prompted_src,
            "statusbar must not prompt terminal for source"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}

//! Replacing vmmate.app (docs/designs/updater.md, "Install").
//!
//! 1. **Stage**: a new private directory next to the app (`.vmmate-update-…`, mode 0700, on
//!    the same volume), the verified archive unpacked into it, the unpacked app checked
//!    (code signature policy, version and build equal to the signed feed's).
//! 2. **Swap**: `renamex_np(RENAME_SWAP)` exchanges the staged app and the installed one in
//!    one step: the app's path always holds a whole app, the old or the new one. The old one
//!    is now in the staging directory, kept as the backup.
//! 3. **Check in place**: the code signature policy again on what is now at the app's path,
//!    then the new controller runs (`Contents/MacOS/vmmate --version`). Any failure swaps
//!    back (rollback) and removes the staging directory.
//! 4. **Relaunch** (`finish`, run by the old app's binary from the backup, detached): waits
//!    for the old app to exit, opens the new one, and waits for it to confirm its start in
//!    the journal. Confirmed: the backup is deleted. The new app never starts: swap back,
//!    open the old app, which tells the user.
//!
//! Nothing here asks for privileges: an app the user cannot write (another user's, a
//! read-only volume, App Translocation) is refused before anything is downloaded.

use std::ffi::CString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::codesign::{self, Policy};
pub use crate::fsio::{now_s, write_atomic};
use crate::version::AppVersion;

/// Prefix of staging directories next to the app.
pub const STAGING_PREFIX: &str = ".vmmate-update-";
/// The top-level directory in the release zip.
pub const BUNDLE_DIR: &str = "vmmate.app";
/// The status-bar app's executable (`CFBundleExecutable`).
pub const MAIN_EXE: &str = "vmmate-statusbar";
/// The controller, run as the health check.
pub const CONTROLLER_EXE: &str = "vmmate";
/// How long the new app has to confirm its start.
pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(120);
/// Without a process from the app this long after the launch, the start failed.
pub const GONE_GRACE: Duration = Duration::from_secs(30);
/// The environment variable that names the journal for the relaunched app.
pub const JOURNAL_ENV: &str = "VMMATE_UPDATE_JOURNAL";
/// The environment variable that carries the transaction id to the launched new app.
pub const TXN_ENV: &str = "VMMATE_UPDATE_TXN";
/// Current journal / finisher protocol version.
pub const PROTOCOL: u32 = 2;
/// Maximum journal size read from disk (bounded read).
pub const MAX_JOURNAL_BYTES: u64 = 64 * 1024;
/// Durable pre-swap guard in protocol-2 journals until all in-place checks succeed.
pub const CHECKS_INCOMPLETE: &str = "in-place checks incomplete";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The new app is in place; its start is not confirmed yet.
    Swapped,
    /// The new app started.
    Confirmed,
    /// The new app did not start; the old one is back.
    RolledBack,
}

/// What the finisher and the relaunched app need, at `<home>/update/journal.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Journal {
    pub state: State,
    /// The app's path (holds the new app after the swap).
    pub app: PathBuf,
    /// The staging directory; `<dir>/vmmate.app` holds the other app (the backup).
    pub dir: PathBuf,
    pub from_version: String,
    pub from_build: u64,
    pub to_version: String,
    pub to_build: u64,
    /// The process that swapped (the old app), which the finisher waits for.
    pub pid: u32,
    /// Its start time (microseconds since the epoch, `process_start`): a journal that outlived
    /// a reboot names a pid some other process may hold now. 0 in journals written before
    /// fix-ctl (the pid alone is checked then).
    #[serde(default)]
    pub pid_start: u64,
    #[serde(default)]
    pub reason: String,
    pub at: u64,
    /// Protocol version (0 in journals written before protocol 2).
    #[serde(default)]
    pub protocol: u32,
    /// Unique transaction id for this install attempt.
    #[serde(default)]
    pub txn: String,
    /// A rollback has been decided for this transaction (final once set).
    #[serde(default)]
    pub rollback: bool,
    /// The new app process this transaction launched, recorded by that process.
    #[serde(default)]
    pub app_pid: u32,
    /// Start time (microseconds since the epoch, `process_start`) of `app_pid`.
    #[serde(default)]
    pub app_start: u64,
    /// Heartbeat counter incremented while the new app is making startup progress.
    #[serde(default)]
    pub beat: u64,
    /// Startup failure reason reported by the new app (or recorded when rollback is decided).
    #[serde(default)]
    pub failed: String,
}

/// Outcome of reading a journal file safely (bounded, never following symlinks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalFile {
    Missing,
    Valid(Box<Journal>),
    Unreadable(String),
}

impl Journal {
    pub fn read_file(p: &Path) -> JournalFile {
        let f = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(p)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalFile::Missing,
            Err(e) => return JournalFile::Unreadable(format!("{}: {e}", p.display())),
        };
        let Ok(meta) = f.metadata() else {
            return JournalFile::Unreadable(format!("{}: metadata unavailable", p.display()));
        };
        if !meta.is_file() {
            return JournalFile::Unreadable(format!("{}: not a regular file", p.display()));
        }
        let mut b = Vec::new();
        if let Err(e) = f.take(MAX_JOURNAL_BYTES + 1).read_to_end(&mut b) {
            return JournalFile::Unreadable(format!("{}: {e}", p.display()));
        }
        if b.len() as u64 > MAX_JOURNAL_BYTES {
            return JournalFile::Unreadable(format!(
                "{}: larger than {MAX_JOURNAL_BYTES} bytes",
                p.display()
            ));
        }
        let j: Journal = match serde_json::from_slice(&b) {
            Ok(j) => j,
            Err(e) => return JournalFile::Unreadable(format!("{}: {e}", p.display())),
        };
        if j.sane() {
            JournalFile::Valid(Box::new(j))
        } else {
            JournalFile::Unreadable(format!("{}: invalid journal paths", p.display()))
        }
    }

    pub fn read(p: &Path) -> Option<Journal> {
        match Journal::read_file(p) {
            JournalFile::Valid(j) => Some(*j),
            JournalFile::Missing | JournalFile::Unreadable(_) => None,
        }
    }

    /// The staging directory is a `.vmmate-update-*` sibling of the app: nothing else is
    /// ever removed or renamed on a journal's word.
    pub fn sane(&self) -> bool {
        let named = self
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(STAGING_PREFIX) && !n.contains('/'));
        named
            && self.app.is_absolute()
            && self.dir.parent().is_some()
            && self.dir.parent() == self.app.parent()
    }

    /// The process that swapped is still running: its pid exists with the recorded start time.
    pub fn swapper_alive(&self) -> bool {
        if !pid_alive(self.pid) {
            return false;
        }
        self.pid_start == 0 || process_start(self.pid) == Some(self.pid_start)
    }

    pub fn backup(&self) -> PathBuf {
        self.dir.join(BUNDLE_DIR)
    }

    pub fn write(&self, p: &Path) -> Result<(), String> {
        let b = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(p, &b)
    }
}

fn new_txn() -> String {
    let mut buf = [0u8; 16];
    // SAFETY: buf is a valid 16-byte buffer; arc4random_buf fills it and cannot fail.
    unsafe { libc::arc4random_buf(buf.as_mut_ptr().cast(), buf.len()) };
    crate::sys::hex(&buf)
}

/// Exclusive lock on `<journal dir>/journal.lock`, retaining the outer shared [`HomeLease`]
/// so every journal operation obeys the `HomeLease -> journal.lock -> finisher.lock` order.
/// Fields drop in declaration order so `journal.lock` releases before the shared home lease.
pub struct JournalLock {
    file: std::fs::File,
    _home_lease: HomeLease,
}

impl Drop for JournalLock {
    fn drop(&mut self) {
        // SAFETY: self.file holds a valid open file descriptor.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn open_journal_lock(journal_path: &Path) -> Result<(PathBuf, std::fs::File), String> {
    let dir = journal_path.parent().ok_or("no journal directory")?;
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let path = dir.join("journal.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    validate_finisher_lock_file(&file, &path)?;
    Ok((path, file))
}

enum JournalLockError {
    TimedOut,
    Io(String),
}

fn lock_journal_checked(
    journal_path: &Path,
    timeout: Duration,
) -> Result<JournalLock, JournalLockError> {
    let home = home_from_journal(journal_path)
        .ok_or_else(|| JournalLockError::Io("no update home directory".into()))?;
    let home_lease = acquire_shared_home_lease(&home).map_err(JournalLockError::Io)?;
    let (path, file) = open_journal_lock(journal_path).map_err(JournalLockError::Io)?;
    let t0 = Instant::now();
    loop {
        // SAFETY: file holds a valid open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(JournalLock {
                file,
                _home_lease: home_lease,
            });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != std::io::ErrorKind::WouldBlock {
            return Err(JournalLockError::Io(format!(
                "lock {}: {err}",
                path.display()
            )));
        }
        if t0.elapsed() >= timeout {
            return Err(JournalLockError::TimedOut);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn lock_journal_for(
    journal_path: &Path,
    timeout: Duration,
) -> Result<JournalLock, String> {
    lock_journal_checked(journal_path, timeout).map_err(|e| match e {
        JournalLockError::TimedOut => format!(
            "timed out locking {}",
            journal_path
                .parent()
                .map(|d| d.join("journal.lock"))
                .unwrap_or_else(|| PathBuf::from("journal.lock"))
                .display()
        ),
        JournalLockError::Io(s) => s,
    })
}

/// Acquire the exclusive journal lock (retrying up to 10 s).
pub fn lock_journal(journal_path: &Path) -> Result<JournalLock, String> {
    lock_journal_for(journal_path, Duration::from_secs(10))
}

/// Advisory lock on the stable sibling sidecar for a vmmate data home
/// (`<canonical home parent>/.vmmate-home-<hash>.lock`), held shared by update installs and
/// exclusive by "Remove vmmate data…". Never unlinked on drop so its lock identity stays
/// identical before `<home>` exists, across canonical aliases, and through recursive home
/// deletion.
#[derive(Debug)]
pub struct HomeLease(std::fs::File);

impl Drop for HomeLease {
    fn drop(&mut self) {
        // SAFETY: self.0 holds a valid open file descriptor.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Failure modes of acquiring a home sidecar lease without waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeLeaseError {
    /// A conflicting lease is currently held (`EWOULDBLOCK`).
    Busy,
    /// Home path resolution, open, metadata validation, or flock failed.
    Io(String),
}

fn disallowed_home_lock_parent(parent: &Path) -> bool {
    parent == Path::new("/") || parent == Path::new("/Users") || parent == Path::new("/private")
}

/// Resolve `home` to `(existing_canonical_parent, canonical_home_identity)` without creating
/// directories or walking up missing ancestors.
fn canonical_home_target(home: &Path) -> Result<(PathBuf, PathBuf), String> {
    if !home.is_absolute() {
        return Err(format!("home path {} is not absolute", home.display()));
    }
    let mut cur = home.to_path_buf();
    for _ in 0..16 {
        match std::fs::canonicalize(&cur) {
            Ok(c) => {
                let parent = c
                    .parent()
                    .ok_or_else(|| format!("no parent for {}", c.display()))?
                    .to_path_buf();
                if disallowed_home_lock_parent(&parent) {
                    return Err(format!(
                        "refusing home lock parent {} for {}",
                        parent.display(),
                        c.display()
                    ));
                }
                return Ok((parent, c));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Ok(meta) = std::fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    let target =
                        std::fs::read_link(&cur).map_err(|e| format!("{}: {e}", cur.display()))?;
                    cur = if target.is_absolute() {
                        target
                    } else {
                        cur.parent()
                            .ok_or_else(|| format!("no parent for {}", cur.display()))?
                            .join(target)
                    };
                    continue;
                }
                let name = cur
                    .file_name()
                    .filter(|n| !n.is_empty() && *n != "." && *n != "..")
                    .ok_or_else(|| format!("invalid home path {}", cur.display()))?;
                let raw_parent = cur
                    .parent()
                    .ok_or_else(|| format!("no parent for {}", cur.display()))?;
                let parent = std::fs::canonicalize(raw_parent)
                    .map_err(|e| format!("home parent {}: {e}", raw_parent.display()))?;
                if disallowed_home_lock_parent(&parent) {
                    return Err(format!(
                        "refusing home lock parent {} for {}",
                        parent.display(),
                        cur.display()
                    ));
                }
                let canon = parent.join(name);
                return Ok((parent, canon));
            }
            Err(e) => return Err(format!("{}: {e}", cur.display())),
        }
    }
    Err(format!("too many symlinks resolving {}", home.display()))
}

/// Stable sibling sidecar lock path for `home`, in the existing canonical parent outside `home`.
pub fn home_lock_path(home: &Path) -> Result<PathBuf, String> {
    let (parent, canon) = canonical_home_target(home)?;
    let digest = crate::sys::sha256(canon.as_os_str().as_bytes());
    Ok(parent.join(format!(
        ".vmmate-home-{}.lock",
        crate::sys::hex(&digest[..8])
    )))
}

/// Convert a raw `TXN_ENV` value for `begin`: absent stays `None` (legacy), while any present
/// non-UTF-8 value maps to `Some(String::new())` so `begin` rejects it before legacy dispatch.
pub fn parse_txn_env(raw: Option<std::ffi::OsString>) -> Option<String> {
    raw.map(|v| v.into_string().unwrap_or_default())
}

/// Read `TXN_ENV` from the environment without converting non-UTF-8 values to `None`.
pub fn launched_txn_env() -> Option<String> {
    parse_txn_env(std::env::var_os(TXN_ENV))
}

/// Derive the data home from a state directory (`<home>/update`, or `<state_dir>` otherwise).
pub fn home_from_state_dir(state_dir: &Path) -> PathBuf {
    if state_dir.file_name().is_some_and(|n| n == "update")
        && let Some(parent) = state_dir.parent()
    {
        parent.to_path_buf()
    } else {
        state_dir.to_path_buf()
    }
}

/// Derive the data home from a journal path (`<home>/update/journal.json`, or `<dir>` otherwise).
pub fn home_from_journal(journal_path: &Path) -> Option<PathBuf> {
    journal_path.parent().map(home_from_state_dir)
}

/// Acquire the shared home sidecar lease with standard user-facing error messages.
pub fn acquire_shared_home_lease(home: &Path) -> Result<HomeLease, String> {
    match acquire_home_lease(home, false) {
        Ok(l) => Ok(l),
        Err(HomeLeaseError::Busy) => {
            Err("VMMate is removing its data; wait for it to finish before updating".into())
        }
        Err(HomeLeaseError::Io(e)) => Err(format!("could not lock the update home: {e}")),
    }
}

/// Acquire the home sidecar lease without waiting (`exclusive == false`: shared installer lease;
/// `exclusive == true`: exclusive Remove Data lease).
pub fn acquire_home_lease(home: &Path, exclusive: bool) -> Result<HomeLease, HomeLeaseError> {
    let path = home_lock_path(home).map_err(HomeLeaseError::Io)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| HomeLeaseError::Io(format!("{}: {e}", path.display())))?;
    validate_finisher_lock_file(&file, &path).map_err(HomeLeaseError::Io)?;
    let op = if exclusive {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_SH | libc::LOCK_NB
    };
    loop {
        // SAFETY: file holds a valid open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), op) } == 0 {
            return Ok(HomeLease(file));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(HomeLeaseError::Busy);
        }
        return Err(HomeLeaseError::Io(format!(
            "lock {}: {err}",
            path.display()
        )));
    }
}

/// Metadata stored inside an actively held `finisher.lock` to identify its transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinisherInfo {
    pub txn: String,
    pub pid: u32,
    pub pid_start: u64,
}

/// Exclusive lock on `<journal dir>/finisher.lock`, cleared on drop when bound and released on
/// drop. Retains a shared [`HomeLease`] so the finisher coordinates with home removal for its
/// lifetime; fields drop in declaration order so `finisher.lock` releases before the home lease.
pub struct FinisherLock {
    file: std::fs::File,
    bound: bool,
    _home_lease: HomeLease,
}

impl FinisherLock {
    /// Record the active transaction and current process identity on the locked descriptor.
    pub fn bind(&mut self, txn: &str) -> Result<(), String> {
        let pid = std::process::id();
        self.bind_with_start(txn, pid, process_start(pid))
    }

    pub(crate) fn bind_with_start(
        &mut self,
        txn: &str,
        pid: u32,
        pid_start: Option<u64>,
    ) -> Result<(), String> {
        if txn.is_empty() {
            return Err("empty update transaction id".into());
        }
        if pid == 0 {
            return Err("invalid finisher pid".into());
        }
        let pid_start = pid_start
            .filter(|&s| s != 0)
            .ok_or_else(|| format!("could not determine process start time for pid {pid}"))?;
        let info = FinisherInfo {
            txn: txn.to_string(),
            pid,
            pid_start,
        };
        let bytes = serde_json::to_vec(&info).map_err(|e| e.to_string())?;
        self.write_bytes(&bytes)?;
        self.bound = true;
        Ok(())
    }

    /// Clear any previous metadata on the locked descriptor.
    pub fn clear(&mut self) -> Result<(), String> {
        self.write_bytes(&[])?;
        self.bound = false;
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.file.set_len(0).map_err(|e| e.to_string())?;
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
        self.file.write_all(bytes).map_err(|e| e.to_string())?;
        self.file.sync_data().map_err(|e| e.to_string())
    }
}

impl Drop for FinisherLock {
    fn drop(&mut self) {
        if self.bound {
            let _ = self.clear();
        }
        // SAFETY: self.file holds a valid open file descriptor.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Failure modes of trying to take `finisher.lock` without waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinisherLockError {
    /// Another process currently holds the finisher lock (`EWOULDBLOCK`).
    Held,
    /// Opening or locking `finisher.lock` failed for another reason.
    Io(String),
}

/// Result of probing `finisher.lock` for a specific transaction without waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinisherStatus {
    /// No finisher holds the lock.
    Idle,
    /// Another finisher holds the lock with matching `txn` and a live recorded `(pid, pid_start)`.
    ActiveMatching,
    /// Another process holds the lock, but its metadata does not match `txn` or is unreadable/stale.
    ActiveOther,
}

pub(crate) fn validate_finisher_lock_meta(
    is_file: bool,
    nlink: u64,
    uid: u32,
    expected_uid: u32,
    path: &Path,
) -> Result<(), String> {
    if !is_file {
        return Err(format!("{}: not a regular file", path.display()));
    }
    if nlink != 1 {
        return Err(format!(
            "{}: unexpected link count ({nlink})",
            path.display()
        ));
    }
    if uid != expected_uid {
        return Err(format!(
            "{}: owned by uid {uid}, expected {expected_uid}",
            path.display()
        ));
    }
    Ok(())
}

fn validate_finisher_lock_file(file: &std::fs::File, path: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file
        .metadata()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: geteuid(2) takes no arguments and cannot fail.
    let my_uid = unsafe { libc::geteuid() };
    validate_finisher_lock_meta(meta.is_file(), meta.nlink(), meta.uid(), my_uid, path)
}

/// Try to take `<journal dir>/finisher.lock` without waiting, distinguishing held vs I/O error.
pub fn finisher_lock_checked(journal_path: &Path) -> Result<FinisherLock, FinisherLockError> {
    let home = home_from_journal(journal_path)
        .ok_or_else(|| FinisherLockError::Io("no update home directory".into()))?;
    let home_lease = acquire_shared_home_lease(&home).map_err(FinisherLockError::Io)?;
    let dir = journal_path
        .parent()
        .ok_or_else(|| FinisherLockError::Io("no journal directory".into()))?;
    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| FinisherLockError::Io(format!("{}: {e}", dir.display())))?;
    if !meta.file_type().is_dir() {
        return Err(FinisherLockError::Io(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let path = dir.join("finisher.lock");
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| FinisherLockError::Io(format!("{}: {e}", path.display())))?;
    validate_finisher_lock_file(&file, &path).map_err(FinisherLockError::Io)?;
    loop {
        // SAFETY: file holds a valid open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(FinisherLock {
                file,
                bound: false,
                _home_lease: home_lease,
            });
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            return Err(FinisherLockError::Held);
        }
        return Err(FinisherLockError::Io(format!(
            "lock {}: {err}",
            path.display()
        )));
    }
}

/// Probe `<journal dir>/finisher.lock` without creating it or taking an exclusive lock,
/// distinguishing an active finisher handling `txn` from another holder, idle, or an error.
/// Production callers hold `journal.lock` first.
pub fn finisher_status_for_txn(journal_path: &Path, txn: &str) -> Result<FinisherStatus, String> {
    let dir = journal_path.parent().ok_or("no journal directory")?;
    let path = dir.join("finisher.lock");
    let mut file = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(FinisherStatus::Idle),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    validate_finisher_lock_file(&file, &path)?;
    loop {
        // Shared nonblocking probe detects any exclusive holder without taking LOCK_EX.
        // SAFETY: file holds a valid open file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
            // SAFETY: release immediately; no exclusive finisher holds the lock.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            return Ok(FinisherStatus::Idle);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() == std::io::ErrorKind::WouldBlock {
            if !txn.is_empty() {
                let mut buf = Vec::new();
                if (&mut file).take(4096).read_to_end(&mut buf).is_ok()
                    && let Ok(info) = serde_json::from_slice::<FinisherInfo>(&buf)
                    && info.txn == txn
                    && info.pid != 0
                    && info.pid_start != 0
                    && process_start(info.pid) == Some(info.pid_start)
                {
                    return Ok(FinisherStatus::ActiveMatching);
                }
            }
            return Ok(FinisherStatus::ActiveOther);
        }
        return Err(format!("lock {}: {err}", path.display()));
    }
}

enum HeldFinisher {
    ActiveMatching,
    ActiveOther,
    Unbound,
}

fn inspect_held_finisher(journal_path: &Path, want_txn: &str) -> Result<HeldFinisher, String> {
    let dir = journal_path.parent().ok_or("no journal directory")?;
    let path = dir.join("finisher.lock");
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    validate_finisher_lock_file(&file, &path)?;
    let mut buf = Vec::new();
    (&mut file)
        .take(4096)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if buf.is_empty() {
        return Ok(HeldFinisher::Unbound);
    }
    if !want_txn.is_empty()
        && let Ok(info) = serde_json::from_slice::<FinisherInfo>(&buf)
        && info.txn == want_txn
        && info.pid != 0
        && info.pid_start != 0
        && process_start(info.pid) == Some(info.pid_start)
    {
        return Ok(HeldFinisher::ActiveMatching);
    }
    Ok(HeldFinisher::ActiveOther)
}

/// Try to take `<journal dir>/finisher.lock` without waiting; None if another finisher holds it
/// or the lock cannot be opened.
pub(crate) fn finisher_lock(journal_path: &Path) -> Option<FinisherLock> {
    finisher_lock_checked(journal_path).ok()
}

/// True while another process holds the finisher lock for `journal_path` (or the lock cannot be
/// checked).
pub fn finisher_running(journal_path: &Path) -> bool {
    !matches!(
        finisher_status_for_txn(journal_path, ""),
        Ok(FinisherStatus::Idle)
    )
}

enum InstallLockError {
    Busy,
    FinisherIo(String),
    Journal(String),
}

/// Acquire `journal.lock` first (bounded, never probing `finisher.lock` outside it) and then
/// nonblocking `finisher.lock` for `install`.
fn lock_for_install(
    journal_path: &Path,
    timeout: Duration,
) -> Result<(JournalLock, FinisherLock), InstallLockError> {
    let jlock = match lock_journal_checked(journal_path, timeout) {
        Ok(l) => l,
        Err(JournalLockError::TimedOut) => return Err(InstallLockError::Busy),
        Err(JournalLockError::Io(e)) => return Err(InstallLockError::Journal(e)),
    };
    let finisher = match finisher_lock_checked(journal_path) {
        Ok(l) => l,
        Err(FinisherLockError::Held) => return Err(InstallLockError::Busy),
        Err(FinisherLockError::Io(e)) => return Err(InstallLockError::FinisherIo(e)),
    };
    Ok((jlock, finisher))
}

/// Timeouts for `finish`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub confirm_timeout: Duration,
    pub gone_grace: Duration,
    pub hang_after: Duration,
    pub startup_cap: Duration,
    /// How long rollback waits (without signalling) for bundle processes (including a registered
    /// app exiting on `rollback = true` and the resident controller, asked to end) before postponing.
    pub settle: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            confirm_timeout: CONFIRM_TIMEOUT,
            gone_grace: GONE_GRACE,
            hang_after: Duration::from_secs(60),
            startup_cap: Duration::from_secs(30 * 60),
            settle: Duration::from_secs(330),
        }
    }
}

fn c(p: &Path) -> Result<CString, String> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| "NUL in a path".to_string())
}

/// Exchange two directory entries atomically (APFS `RENAME_SWAP`).
pub fn swap(a: &Path, b: &Path) -> Result<(), String> {
    let (ca, cb) = (c(a)?, c(b)?);
    // SAFETY: both are NUL-terminated paths.
    if unsafe { libc::renamex_np(ca.as_ptr(), cb.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(format!(
            "swap {} and {}: {}",
            a.display(),
            b.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn writable(p: &Path) -> bool {
    c(p).is_ok_and(|cp| {
        // SAFETY: cp is NUL-terminated.
        unsafe { libc::access(cp.as_ptr(), libc::W_OK) == 0 }
    })
}

/// Free bytes on the volume holding `p`.
pub fn free_bytes(p: &Path) -> Option<u64> {
    let cp = c(p).ok()?;
    // SAFETY: st is plain data written by statfs; cp is NUL-terminated.
    unsafe {
        let mut st: libc::statfs = std::mem::zeroed();
        (libc::statfs(cp.as_ptr(), &mut st) == 0).then(|| st.f_bavail * st.f_bsize as u64)
    }
}

/// The app bundle the running executable belongs to (`…/X.app/Contents/MacOS/exe`).
pub fn running_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    (app.extension().is_some_and(|e| e == "app") && app.join("Contents/Info.plist").is_file())
        .then_some(app)
}

/// Can this user replace `app` in place? (Plain words for the user on refusal.)
pub fn can_replace(app: &Path) -> Result<(), String> {
    let parent = app.parent().ok_or("VMMate's location is unknown")?;
    if app.to_string_lossy().contains("/AppTranslocation/") {
        return Err("VMMate is running from a temporary location. Move VMMate to the Applications folder, open it from there, then update".into());
    }
    let meta = app
        .symlink_metadata()
        .map_err(|e| format!("{}: {e}", app.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{} is not an app folder", app.display()));
    }
    if !writable(parent) || !writable(app) {
        return Err(format!(
            "this user account can't change {}. Update VMMate from the account that installed it, or reinstall it from the download",
            app.display()
        ));
    }
    Ok(())
}

/// A verified app unpacked next to the installed one.
#[derive(Debug)]
pub struct Staged {
    pub dir: PathBuf,
    pub app: PathBuf,
    pub version: AppVersion,
}

impl Staged {
    pub fn discard(self) {
        let _ = remove_staging(&self.dir);
    }
}

/// Remove a staging directory (only ever a `.vmmate-update-*` directory, never through a link).
pub fn remove_staging(dir: &Path) -> Result<(), String> {
    let ok = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(STAGING_PREFIX));
    if !ok {
        return Err(format!("not a staging directory: {}", dir.display()));
    }
    match dir.symlink_metadata() {
        Ok(m) if m.file_type().is_dir() => {}
        Ok(_) => return Err(format!("not a directory: {}", dir.display())),
        Err(_) => return Ok(()),
    }
    // The apps inside were made read-only by nobody, but be sure deletion works.
    let _ = Command::new("/bin/chmod")
        .args(["-R", "u+w"])
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    std::fs::remove_dir_all(dir).map_err(|e| format!("remove {}: {e}", dir.display()))
}

/// Unpack `archive` next to `app` and check the result. On error nothing is left behind.
pub fn stage(
    archive: &std::fs::File,
    archive_len: u64,
    app: &Path,
    want: &AppVersion,
    installed_size: u64,
    policy: &Policy,
) -> Result<Staged, String> {
    can_replace(app)?;
    let parent = app.parent().ok_or("no parent")?;
    if let Some(free) = free_bytes(parent)
        && free < installed_size + (256 << 20)
    {
        return Err(format!(
            "not enough free space to install the update ({} MB needed)",
            (installed_size + (256 << 20)) / 1_000_000
        ));
    }
    let dir = parent.join(format!(
        "{STAGING_PREFIX}{}-{}-{}",
        want.build,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0)
    ));
    let cd = c(&dir)?;
    // SAFETY: cd is NUL-terminated; mkdir fails if anything is there already.
    if unsafe { libc::mkdir(cd.as_ptr(), 0o700) } != 0 {
        return Err(format!(
            "create {}: {}",
            dir.display(),
            std::io::Error::last_os_error()
        ));
    }
    let r = (|| {
        let lim = crate::zip::Limits {
            top: BUNDLE_DIR.into(),
            max_entries: 200_000,
            max_total: installed_size,
        };
        crate::zip::extract(archive, archive_len, &dir, &lim)
            .map_err(|e| format!("the update archive was refused: {e}"))?;
        let staged = dir.join(BUNDLE_DIR);
        check_app(&staged, want, policy)?;
        Ok(staged)
    })();
    match r {
        Ok(staged) => Ok(Staged {
            dir,
            app: staged,
            version: want.clone(),
        }),
        Err(e) => {
            let _ = remove_staging(&dir);
            Err(e)
        }
    }
}

/// The signature policy plus: the bundle's version and build are the ones the feed signed.
pub fn check_app(app: &Path, want: &AppVersion, policy: &Policy) -> Result<(), String> {
    match app.symlink_metadata() {
        Ok(m) if m.file_type().is_dir() => {}
        _ => return Err(format!("{} is not an app folder", app.display())),
    }
    codesign::verify(app, policy)?;
    let got = AppVersion::of_bundle(app)?;
    if got.text != want.text || got.build != want.build {
        return Err(format!("the app is version {got}, the feed says {want}"));
    }
    Ok(())
}

/// A check run on the installed app after the swap.
pub type ExtraCheck<'a> = &'a dyn Fn(&Path) -> Result<(), String>;

/// What the install step runs between the swap and success (a test can fail it on purpose).
pub struct Checks<'a> {
    pub policy: &'a Policy,
    /// Run the new controller (`--version`) as the health check.
    pub run_controller: bool,
    pub extra: Option<ExtraCheck<'a>>,
}

type ProcessProbe<'a> = &'a mut dyn FnMut(&Path) -> Result<Vec<(i32, PathBuf)>, String>;

/// Injectable I/O hooks for deterministic unit tests of `install` (no global state).
pub(crate) struct InstallOps<'a> {
    pub swap: &'a mut dyn FnMut(&Path, &Path) -> Result<(), String>,
    pub write_journal: &'a mut dyn FnMut(&Journal, &Path) -> Result<(), String>,
    pub procs: ProcessProbe<'a>,
}

/// Swap the staged app in, check it in place, roll back on failure. On success the journal
/// is written (state Swapped, checks cleared) and the backup kept for `finish`.
pub fn install(
    staged: Staged,
    app: &Path,
    from: &AppVersion,
    journal_path: &Path,
    checks: &Checks,
) -> Result<Journal, String> {
    let mut swap_fn = swap;
    let mut write_journal = |j: &Journal, p: &Path| j.write(p);
    let mut procs_fn = bundle_processes_checked;
    let mut ops = InstallOps {
        swap: &mut swap_fn,
        write_journal: &mut write_journal,
        procs: &mut procs_fn,
    };
    install_with(staged, app, from, journal_path, checks, &mut ops)
}

fn unlink_journal_file(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

/// Unlink `journal_path` while `finisher` and `lock` are still held, drop both locks, and
/// discard `staged` only when the journal is gone (`Ok(())` or `NotFound`). On any other unlink
/// failure, preserve both the journal and `staged` so a subsequent start after the swapper exits
/// can prove `AlreadySwapped` under lock and clean up both together.
fn cleanup_unswapped_exit(
    journal_path: &Path,
    finisher: FinisherLock,
    lock: JournalLock,
    staged: Staged,
    unlink_journal: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Option<String> {
    let unlink_err = match unlink_journal(journal_path) {
        Ok(()) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(format!(
            "could not remove update journal {}: {e}",
            journal_path.display()
        )),
    };
    drop(finisher);
    drop(lock);
    if unlink_err.is_none() {
        staged.discard();
    }
    unlink_err
}

pub(crate) fn install_with(
    staged: Staged,
    app: &Path,
    from: &AppVersion,
    journal_path: &Path,
    checks: &Checks,
    ops: &mut InstallOps<'_>,
) -> Result<Journal, String> {
    install_with_unlink(
        staged,
        app,
        from,
        journal_path,
        checks,
        ops,
        &mut unlink_journal_file,
    )
}

pub(crate) fn install_with_unlink(
    staged: Staged,
    app: &Path,
    from: &AppVersion,
    journal_path: &Path,
    checks: &Checks,
    ops: &mut InstallOps<'_>,
    unlink_journal: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> Result<Journal, String> {
    let mut journal = Journal {
        state: State::Swapped,
        app: app.to_path_buf(),
        dir: staged.dir.clone(),
        from_version: from.text.clone(),
        from_build: from.build,
        to_version: staged.version.text.clone(),
        to_build: staged.version.build,
        pid: std::process::id(),
        pid_start: process_start(std::process::id()).unwrap_or(0),
        reason: String::new(),
        at: now_s(),
        protocol: PROTOCOL,
        txn: new_txn(),
        rollback: false,
        app_pid: 0,
        app_start: 0,
        beat: 0,
        // Durable unconfirmable guard until all in-place checks succeed and are persisted.
        failed: CHECKS_INCOMPLETE.to_string(),
    };
    if !journal.sane() {
        staged.discard();
        return Err("the staging directory is not next to the app".into());
    }
    let Some(home) = home_from_journal(journal_path) else {
        staged.discard();
        return Err("no update home directory".into());
    };
    // Shared home lease before creating `<home>/update`, journal, or swapping (nested shared
    // leases from CliBackend::update_install + install_with are compatible; exclusive Remove
    // Data lease blocks and is blocked by this lease even before `update/` exists).
    let _home_lease = match acquire_shared_home_lease(&home) {
        Ok(l) => l,
        Err(e) => {
            staged.discard();
            return Err(e);
        }
    };
    if let Some(dir) = journal_path.parent()
        && let Err(e) = crate::private_dir(dir)
    {
        staged.discard();
        return Err(e);
    }
    let (lock, mut finisher) = match lock_for_install(journal_path, Duration::from_millis(500)) {
        Ok(pair) => pair,
        Err(InstallLockError::Busy) => {
            staged.discard();
            return Err("another update is already in progress".into());
        }
        Err(InstallLockError::FinisherIo(e)) => {
            staged.discard();
            return Err(format!("could not lock the update finisher: {e}"));
        }
        Err(InstallLockError::Journal(e)) => {
            staged.discard();
            return Err(format!("could not lock the update journal: {e}"));
        }
    };
    // Refuse to overwrite any unresolved journal (Swapped, including rollback pending/failed,
    // or an unreadable existing journal file). Terminal journals (Confirmed/RolledBack) for this
    // app with no running finisher are cleaned up safely once replaced.
    let mut stale_dir: Option<PathBuf> = None;
    match Journal::read_file(journal_path) {
        JournalFile::Valid(existing) => match existing.state {
            State::Swapped => {
                drop(finisher);
                drop(lock);
                staged.discard();
                return Err(
                    "a previous update has not finished yet; restart VMMate before updating again"
                        .into(),
                );
            }
            State::Confirmed | State::RolledBack => {
                if paths_equal(&existing.app, app)
                    && staging_in_app_parent(&existing.dir, app)
                    && !paths_equal(&existing.dir, &staged.dir)
                {
                    stale_dir = Some(existing.dir);
                }
            }
        },
        JournalFile::Unreadable(_) => {
            drop(finisher);
            drop(lock);
            staged.discard();
            return Err(
                "an unreadable update journal is present; restart VMMate before updating again"
                    .into(),
            );
        }
        JournalFile::Missing => {}
    }
    if let Err(e) = finisher.clear() {
        drop(finisher);
        drop(lock);
        staged.discard();
        return Err(format!("could not clear update finisher metadata: {e}"));
    }
    // Last checked process enumeration under lock immediately before journal write and swap.
    match (ops.procs)(app) {
        Ok(procs) if procs.is_empty() => {}
        Ok(procs) => {
            drop(finisher);
            drop(lock);
            staged.discard();
            return Err(format!(
                "{} other process(es) still run from {}",
                procs.len(),
                app.display()
            ));
        }
        Err(e) => {
            drop(finisher);
            drop(lock);
            staged.discard();
            return Err(format!("could not check running processes ({e})"));
        }
    }
    if let Err(e) = (ops.write_journal)(&journal, journal_path) {
        drop(finisher);
        drop(lock);
        staged.discard();
        return Err(format!("could not write the update journal: {e}"));
    }
    if let Err(e) = (ops.swap)(&staged.app, app) {
        return Err(
            match cleanup_unswapped_exit(journal_path, finisher, lock, staged, unlink_journal) {
                None => e,
                Some(ue) => format!("{e}; {ue}"),
            },
        );
    }
    let mut checked = (|| {
        check_app(app, &staged.version, checks.policy)?;
        if checks.run_controller {
            health(app)?;
        }
        if let Some(f) = checks.extra {
            f(app)?;
        }
        Ok::<(), String>(())
    })();
    if checked.is_ok() {
        journal.failed.clear();
        if let Err(we) = (ops.write_journal)(&journal, journal_path) {
            checked = Err(format!("could not clear update journal guard: {we}"));
        }
    }
    match checked {
        Ok(()) => {
            drop(finisher);
            drop(lock);
            if let Some(dir) = stale_dir {
                let _ = remove_journal_staging(&dir, app);
            }
            Ok(journal)
        }
        Err(e) => {
            // Persist rollback=true and the specific failure BEFORE attempting reversal. If this
            // write fails, the initial pre-swap guard remains durably on disk and the write error
            // is preserved in the returned error.
            journal.rollback = true;
            journal.failed = format!("the new version failed its check: {e}")
                .chars()
                .take(300)
                .collect();
            let persist_err = (ops.write_journal)(&journal, journal_path).err();
            let res = match (ops.procs)(app) {
                Ok(procs) if procs.is_empty() => match (ops.swap)(&staged.app, app) {
                    Ok(()) => {
                        let unlink_err = cleanup_unswapped_exit(
                            journal_path,
                            finisher,
                            lock,
                            staged,
                            unlink_journal,
                        );
                        Err(match (persist_err, unlink_err) {
                            (None, None) => format!(
                                "the new version failed its check ({e}); VMMate was put back"
                            ),
                            (Some(we), None) => format!(
                                "the new version failed its check ({e}); VMMate was put back (could not update journal: {we})"
                            ),
                            (None, Some(ue)) => format!(
                                "the new version failed its check ({e}); VMMate was put back ({ue})"
                            ),
                            (Some(we), Some(ue)) => format!(
                                "the new version failed its check ({e}); VMMate was put back (could not update journal: {we}; {ue})"
                            ),
                        })
                    }
                    Err(e2) => {
                        drop(finisher);
                        drop(lock);
                        Err(match persist_err {
                            None => format!(
                                "the new version failed its check ({e}) and could not be swapped back ({e2}); the previous version is in {}",
                                staged.app.display()
                            ),
                            Some(we) => format!(
                                "the new version failed its check ({e}) and could not be swapped back ({e2}); could not update journal ({we}); the previous version is in {}",
                                staged.app.display()
                            ),
                        })
                    }
                },
                Ok(procs) => {
                    let why = format!("{} processes still run from the new version", procs.len());
                    drop(finisher);
                    drop(lock);
                    Err(match persist_err {
                        None => format!(
                            "the new version failed its check ({e}); rollback postponed: {why}"
                        ),
                        Some(we) => format!(
                            "the new version failed its check ({e}); rollback postponed: {why}; could not update journal ({we})"
                        ),
                    })
                }
                Err(pe) => {
                    let why = format!("could not check running processes ({pe})");
                    drop(finisher);
                    drop(lock);
                    Err(match persist_err {
                        None => format!(
                            "the new version failed its check ({e}); rollback postponed: {why}"
                        ),
                        Some(we) => format!(
                            "the new version failed its check ({e}); rollback postponed: {why}; could not update journal ({we})"
                        ),
                    })
                }
            };
            if let Some(dir) = stale_dir {
                let _ = remove_journal_staging(&dir, app);
            }
            res
        }
    }
}

/// The new controller starts and reports its version.
pub fn health(app: &Path) -> Result<(), String> {
    let exe = app.join("Contents/MacOS").join(CONTROLLER_EXE);
    let mut child = Command::new(&exe)
        .arg("--version")
        .env_remove("DYLD_INSERT_LIBRARIES")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{} does not start: {e}", exe.display()))?;
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let mut out = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_string(&mut out);
                }
                if st.success() && out.starts_with("vmmate ") {
                    return Ok(());
                }
                return Err(format!(
                    "the new controller exited with {st}: {}",
                    out.trim().chars().take(200).collect::<String>()
                ));
            }
            Ok(None) if t0.elapsed() > Duration::from_secs(30) => {
                // our own child
                let _ = child.kill();
                let _ = child.wait();
                return Err("the new controller did not answer within 30 s".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Processes (other than this one) whose executable is inside `app`. Returns `Err` if process
/// enumeration fails or is truncated so callers that must not swap over live bundle processes can
/// postpone safely.
pub fn bundle_processes_checked(app: &Path) -> Result<Vec<(i32, PathBuf)>, String> {
    let root =
        std::fs::canonicalize(app).map_err(|e| format!("canonicalize {}: {e}", app.display()))?;
    let me = std::process::id() as i32;
    let mut cap = 8192usize;
    let (pids, n) = loop {
        let mut pids = vec![0i32; cap];
        // SAFETY: the buffer holds pids.len() ints.
        let n = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr() as *mut libc::c_void,
                (pids.len() * std::mem::size_of::<i32>()) as libc::c_int,
            )
        };
        if n <= 0 {
            return Err(format!(
                "proc_listallpids: {}",
                std::io::Error::last_os_error()
            ));
        }
        let n = n as usize;
        if n < pids.len() {
            break (pids, n);
        }
        if cap >= 65_536 {
            return Err("proc_listallpids output truncated".into());
        }
        cap *= 2;
    };
    let mut out = Vec::new();
    let mut buf = vec![0u8; 4096];
    for &pid in &pids[..n] {
        if pid <= 0 || pid == me {
            continue;
        }
        // SAFETY: buf is writable for its length.
        let len = unsafe {
            libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32)
        };
        if len <= 0 {
            continue;
        }
        let p = PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len as usize]));
        if p.starts_with(&root) || p.starts_with(app) {
            out.push((pid, p));
        }
    }
    Ok(out)
}

/// Processes (other than this one) whose executable is inside `app`.
pub fn bundle_processes(app: &Path) -> Vec<(i32, PathBuf)> {
    bundle_processes_checked(app).unwrap_or_default()
}

/// How the finisher starts an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launch {
    /// `/usr/bin/open` (LaunchServices), as a person would: the shipped app.
    Open,
    /// Run the bundle's executable directly (local tests: nothing is registered with
    /// LaunchServices).
    Exec,
}

fn launch(how: Launch, app: &Path, journal_path: &Path, txn: Option<&str>) -> Result<(), String> {
    let txn = txn.filter(|t| !t.is_empty());
    let mut cmd = match how {
        Launch::Open => {
            let mut c = Command::new("/usr/bin/open");
            c.arg("--env")
                .arg(format!("{JOURNAL_ENV}={}", journal_path.display()));
            if let Some(t) = txn {
                c.arg("--env").arg(format!("{TXN_ENV}={t}"));
            }
            if let Some(v) = std::env::var_os("VMMATE_HOME") {
                c.arg("--env")
                    .arg(format!("VMMATE_HOME={}", v.to_string_lossy()));
            }
            c.arg(app);
            c
        }
        Launch::Exec => {
            let mut c = Command::new(app.join("Contents/MacOS").join(MAIN_EXE));
            c.env(JOURNAL_ENV, journal_path);
            if let Some(t) = txn {
                c.env(TXN_ENV, t);
            } else {
                c.env_remove(TXN_ENV);
            }
            c
        }
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("start {}: {e}", app.display()))?;
    if how == Launch::Open {
        let st = child.wait().map_err(|e| e.to_string())?;
        if !st.success() {
            return Err(format!("open {} failed ({st})", app.display()));
        }
    } else {
        // Reap it in the background; the app runs on its own.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    pid != 0 && unsafe { libc::kill(pid as i32, 0) } == 0
}

fn proc_path(pid: u32) -> Option<PathBuf> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: buf is writable for its length.
    let len = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    (len > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len as usize])))
}

/// Check whether `exe` is inside `app`, failing closed (`true` = unknown/busy) whenever either
/// `app` or `exe` fails to canonicalize; returns `false` only when both canonicalize and `cexe`
/// is provably outside `root`.
pub(crate) fn path_in_or_unknown_bundle(exe: &Path, app: &Path) -> bool {
    let Ok(root) = std::fs::canonicalize(app) else {
        return true;
    };
    let Ok(cexe) = std::fs::canonicalize(exe) else {
        return true;
    };
    cexe.starts_with(&root)
}

/// Check whether a known recorded transaction owner `(pid, start)` for `app` is still alive.
/// If `(pid, start)` matches a live process, a missing executable path lookup or unresolved
/// canonicalization is treated conservatively as still alive (never counted as gone/outside),
/// whereas a resolved path provably outside `app` proves it is not a bundle process.
pub(crate) fn owner_alive_with(
    pid: u32,
    start: u64,
    app: &Path,
    get_start: impl Fn(u32) -> Option<u64>,
    get_path: impl Fn(u32) -> Option<PathBuf>,
    in_bundle: impl Fn(&Path, &Path) -> bool,
) -> bool {
    if pid == 0 || start == 0 || get_start(pid) != Some(start) {
        return false;
    }
    match get_path(pid) {
        Some(p) => in_bundle(&p, app),
        None => true,
    }
}

/// Signal-free check that `(pid, start)` is still a live process for `app`.
fn owner_alive(pid: u32, start: u64, app: &Path) -> bool {
    owner_alive_with(
        pid,
        start,
        app,
        process_start,
        proc_path,
        path_in_or_unknown_bundle,
    )
}

/// Check whether any other process runs from `app` or a known recorded transaction owner
/// `(owner_pid, owner_start)` is still alive (conservatively treating missing path lookup for
/// a known live owner as busy, without blocking on unrelated inaccessible system pids).
pub(crate) fn bundle_or_owner_busy_with(
    app: &Path,
    owner: (u32, u64),
    me: u32,
    procs_fn: impl Fn(&Path) -> Result<Vec<(i32, PathBuf)>, String>,
    owner_alive_fn: impl Fn(u32, u64, &Path) -> bool,
) -> Result<Option<String>, String> {
    let procs = procs_fn(app)?;
    if !procs.is_empty() {
        return Ok(Some(format!(
            "{} processes still run from the new version",
            procs.len()
        )));
    }
    if owner.0 != 0 && owner.0 != me && owner_alive_fn(owner.0, owner.1, app) {
        return Ok(Some(format!(
            "the new version process (pid {}) is still running",
            owner.0
        )));
    }
    Ok(None)
}

/// Checked bundle/owner activity query for rollback settle/swap and recovery.
pub fn bundle_or_owner_busy(app: &Path, owner: (u32, u64)) -> Result<Option<String>, String> {
    bundle_or_owner_busy_with(
        app,
        owner,
        std::process::id(),
        bundle_processes_checked,
        owner_alive,
    )
}

/// How often a leftover controller is asked to end while a rollback waits for it, and how long
/// one such request may take.
const ASK_CONTROLLER_EVERY: Duration = Duration::from_secs(5);

/// Only the resident controller and its helpers are left of a version: no menu-bar app, which
/// would start the controller again.
pub(crate) fn only_controller_left(procs: &[(i32, PathBuf)]) -> bool {
    let named = |n: &str| {
        procs
            .iter()
            .any(|(_, p)| p.file_name().is_some_and(|f| f == n))
    };
    named(CONTROLLER_EXE) && !named(MAIN_EXE)
}

/// Start `vmmate controller stop` of the version in `app`, without `--force`: it refuses while a
/// Windows program is open. In its own process group, so it outlives this program.
fn ask_controller(app: &Path, home: &Path, stdout: Stdio) -> std::io::Result<Child> {
    use std::os::unix::process::CommandExt;
    Command::new(app.join("Contents/MacOS").join(CONTROLLER_EXE))
        .args(["controller", "stop"])
        .env_remove("DYLD_INSERT_LIBRARIES")
        .env("VMMATE_HOME", home)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
}

/// End what is left of the version in `app` when that is only its idle controller, which would
/// otherwise stay for 300 s, and wait up to `limit` for it. Never ends a Windows program.
pub fn end_idle_controller(app: &Path, home: &Path, limit: Duration) {
    end_idle_controller_with(app, limit, || {
        let Ok(mut child) = ask_controller(app, home, Stdio::piped()) else {
            return false;
        };
        let t0 = Instant::now();
        while matches!(child.try_wait(), Ok(None)) {
            if t0.elapsed() >= ASK_CONTROLLER_EVERY {
                // our own child
                let _ = child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // `{"running": false}` when there is no controller: nothing to wait for
        child
            .wait_with_output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("\"stopping\""))
    });
}

pub(crate) fn end_idle_controller_with(app: &Path, limit: Duration, ask: impl FnOnce() -> bool) {
    let left = || bundle_processes_checked(app).is_ok_and(|p| only_controller_left(&p));
    if !left() || !ask() {
        return;
    }
    let t0 = Instant::now();
    while left() && t0.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The requests a waiting rollback sends to a leftover controller. Never waits for one: a poll may
/// hold `journal.lock`.
#[derive(Default)]
pub(crate) struct ControllerAsk {
    at: Option<Instant>,
    child: Option<Child>,
}

impl ControllerAsk {
    /// [`bundle_or_owner_busy`]; what is left is asked to end, again every `every` (a Windows
    /// program may have been closed meanwhile).
    pub(crate) fn busy(
        &mut self,
        app: &Path,
        owner: (u32, u64),
        every: Duration,
        ask: impl FnOnce() -> std::io::Result<Child>,
    ) -> Result<Option<String>, String> {
        let busy = bundle_or_owner_busy(app, owner)?;
        let due = self.at.is_none_or(|t| t.elapsed() >= every);
        if let Some(c) = &mut self.child {
            if matches!(c.try_wait(), Ok(None)) {
                if !due {
                    return Ok(busy);
                }
                // our own child
                let _ = c.kill();
                let _ = c.wait();
            }
            self.child = None;
        }
        if busy.is_some() && due && only_controller_left(&bundle_processes_checked(app)?) {
            self.at = Some(Instant::now());
            self.child = ask().ok();
        }
        Ok(busy)
    }
}

/// Pure decision for one poll of `spawn_rollback_watcher`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchAction {
    Continue,
    ExitRollback,
    Stop,
}

pub(crate) fn watch_decision(
    j: Option<&Journal>,
    app: &Path,
    txn: &str,
    pid: u32,
    start: u64,
) -> WatchAction {
    let Some(j) = j else {
        return WatchAction::Stop;
    };
    if j.protocol < 2
        || txn.is_empty()
        || pid == 0
        || start == 0
        || j.txn != txn
        || !paths_equal(&j.app, app)
        || j.app_pid != pid
        || j.app_start != start
    {
        return WatchAction::Stop;
    }
    match j.state {
        State::Swapped if j.rollback => WatchAction::ExitRollback,
        State::Swapped => WatchAction::Continue,
        State::Confirmed | State::RolledBack => WatchAction::Stop,
    }
}

pub(crate) fn watch_file_decision(
    jf: &JournalFile,
    app: &Path,
    txn: &str,
    pid: u32,
    start: u64,
) -> WatchAction {
    match jf {
        JournalFile::Missing => WatchAction::Stop,
        JournalFile::Unreadable(_) => WatchAction::Continue,
        JournalFile::Valid(j) => watch_decision(Some(j), app, txn, pid, start),
    }
}

/// Watch `journal_path` for persisted `rollback = true` matching `(txn, app, own pid/start)` and
/// self-exit, avoiding cross-process signals. Transient `Unreadable` errors keep the watcher
/// alive with bounded backoff and single-shot logging. Call only after `begin` returned
/// `registered: true`.
pub fn spawn_rollback_watcher(journal_path: PathBuf, app: PathBuf, txn: String) {
    if txn.is_empty() {
        return;
    }
    let pid = std::process::id();
    let Some(start) = process_start(pid).filter(|&s| s != 0) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("update-rollback-watch".into())
        .spawn(move || {
            let mut logged_unreadable = false;
            let mut backoff_ms: u64 = 200;
            loop {
                let jf = Journal::read_file(&journal_path);
                match watch_file_decision(&jf, &app, &txn, pid, start) {
                    WatchAction::ExitRollback => {
                        // the rollback waits until nothing runs from this version; the finisher
                        // of 1.0.0 doesn't ask the controller itself
                        if let Some(home) = home_from_journal(&journal_path) {
                            let _ = ask_controller(&app, &home, Stdio::null());
                        }
                        std::process::exit(1)
                    }
                    WatchAction::Stop => return,
                    WatchAction::Continue => {
                        if let JournalFile::Unreadable(e) = jf {
                            if !logged_unreadable {
                                use std::io::Write as _;
                                let _ = writeln!(
                                    std::io::stderr(),
                                    "vmmate update: rollback watcher could not read journal (retrying): {e}"
                                );
                                logged_unreadable = true;
                            }
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                            backoff_ms = (backoff_ms * 2).min(2_000);
                        } else {
                            logged_unreadable = false;
                            backoff_ms = 200;
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                }
            }
        });
}

/// A process's start time in microseconds since the epoch, or None if it does not exist.
pub fn process_start(pid: u32) -> Option<u64> {
    // SAFETY: proc_bsdinfo is plain C data; all-zero is a valid value
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: info is a valid, writable proc_bsdinfo of `size` bytes.
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

fn legacy_matches(cur: &Journal, orig: &Journal) -> bool {
    cur.protocol < 2
        && cur.protocol == orig.protocol
        && cur.txn == orig.txn
        && paths_equal(&cur.app, &orig.app)
        && paths_equal(&cur.dir, &orig.dir)
        && cur.from_version == orig.from_version
        && cur.from_build == orig.from_build
        && cur.to_version == orig.to_version
        && cur.to_build == orig.to_build
        && cur.pid == orig.pid
        && cur.pid_start == orig.pid_start
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LegacyRollbackOutcome {
    /// Journal was missing or replaced by another transaction/journal; inert.
    Ignore,
    /// Legacy journal was concurrently confirmed and cleaned up.
    Confirmed,
    /// Legacy journal was already recorded as RolledBack (do not swap or relaunch).
    AlreadyRolledBack,
    /// Rollback succeeded under lock (swapped if needed and recorded RolledBack); caller may launch.
    RolledBack(PathBuf),
}

pub(crate) fn rollback_legacy_with(
    journal_path: &Path,
    orig: &Journal,
    reason: String,
    check_bundles_fn: impl FnOnce(&Journal) -> Result<RollbackSwap, String>,
    procs_fn: impl FnOnce(&Path) -> Result<Vec<(i32, PathBuf)>, String>,
    swap_fn: impl FnOnce(&Path, &Path) -> Result<(), String>,
) -> Result<LegacyRollbackOutcome, String> {
    let mut confirmed_clean: Option<(PathBuf, PathBuf)> = None;
    let outcome = {
        let _lock = lock_journal(journal_path)?;
        let mut cur = match Journal::read_file(journal_path) {
            JournalFile::Missing => return Ok(LegacyRollbackOutcome::Ignore),
            JournalFile::Unreadable(e) => {
                return Err(format!(
                    "{reason}; rollback refused: unreadable journal ({e})"
                ));
            }
            JournalFile::Valid(cur) => cur,
        };
        if !legacy_matches(&cur, orig) {
            return Ok(LegacyRollbackOutcome::Ignore);
        }
        match cur.state {
            State::Confirmed => {
                let _ = std::fs::remove_file(journal_path);
                confirmed_clean = Some((cur.dir, cur.app));
                LegacyRollbackOutcome::Confirmed
            }
            State::RolledBack => LegacyRollbackOutcome::AlreadyRolledBack,
            State::Swapped => {
                if cur.at != orig.at {
                    return Ok(LegacyRollbackOutcome::Ignore);
                }
                let swap_action = check_bundles_fn(&cur)
                    .map_err(|e| format!("{reason}; rollback refused: {e}"))?;
                let procs = procs_fn(&cur.app).map_err(|e| {
                    format!("{reason}; rollback postponed: could not check running processes ({e})")
                })?;
                if !procs.is_empty() {
                    return Err(format!(
                        "{reason}; rollback postponed: {} processes still run from the new version",
                        procs.len()
                    ));
                }
                if swap_action == RollbackSwap::NeedSwap {
                    swap_fn(&cur.backup(), &cur.app)
                        .map_err(|e| format!("{reason}; rollback failed: {e}"))?;
                }
                cur.state = State::RolledBack;
                cur.reason = reason;
                cur.at = now_s();
                cur.write(journal_path)?;
                LegacyRollbackOutcome::RolledBack(cur.app)
            }
        }
    };
    if let Some((dir, app)) = confirmed_clean {
        let _ = remove_journal_staging(&dir, &app);
    }
    Ok(outcome)
}

fn finish_legacy(
    journal_path: &Path,
    j: &Journal,
    how: Launch,
    t: &Timing,
) -> Result<State, String> {
    // 1. the old app exits
    let t0 = Instant::now();
    while j.swapper_alive() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if j.swapper_alive() {
        // The old app did not quit: opening the app would only bring it forward. Leave the
        // new version in place; it confirms itself when it next starts.
        return Ok(State::Swapped);
    }
    // 2. start the new app and wait for its confirmation
    let started = launch(how, &j.app, journal_path, None);
    let t1 = Instant::now();
    let mut gone_since: Option<Instant> = None;
    let mut unreadable_since: Option<Instant> = None;
    let reason = loop {
        if let Err(e) = &started {
            break e.clone();
        }
        match Journal::read_file(journal_path) {
            JournalFile::Valid(cur) if legacy_matches(&cur, j) => {
                unreadable_since = None;
                match cur.state {
                    State::Confirmed => {
                        let (_lock, cur2) = lock_and_read_journal(journal_path)?;
                        let Some(cur2) = cur2 else {
                            return Ok(State::Confirmed);
                        };
                        if !legacy_matches(&cur2, j) || cur2.state != State::Confirmed {
                            return Ok(State::Swapped);
                        }
                        let _ = std::fs::remove_file(journal_path);
                        let (dir, app) = (cur2.dir, cur2.app);
                        drop(_lock);
                        let _ = remove_journal_staging(&dir, &app);
                        return Ok(State::Confirmed);
                    }
                    State::RolledBack => return Ok(State::RolledBack),
                    State::Swapped if cur.at != j.at => return Ok(State::Swapped),
                    State::Swapped => {}
                }
            }
            JournalFile::Valid(_) | JournalFile::Missing => return Ok(State::Swapped),
            JournalFile::Unreadable(e) => {
                let since = *unreadable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= JOURNAL_READ_RETRY {
                    return Err(format!("could not read update journal: {e}"));
                }
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }
        }
        let running = match bundle_processes_checked(&j.app) {
            Ok(procs) => !procs.is_empty(),
            Err(_) => true,
        };
        if running {
            gone_since = None;
        } else {
            let g = *gone_since.get_or_insert_with(Instant::now);
            if t1.elapsed() > t.gone_grace && g.elapsed() > Duration::from_secs(3) {
                break "the new version quit before it finished starting".to_string();
            }
        }
        if t1.elapsed() > t.confirm_timeout {
            if running {
                // Alive but silent: leave it running and the backup in place; the app
                // cleans the backup up when it confirms (`begin`).
                return Ok(State::Swapped);
            }
            break "the new version did not start".to_string();
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    // 3. roll back (serialized under journal.lock; launch only after releasing lock on success)
    match rollback_legacy_with(
        journal_path,
        j,
        reason,
        check_rollback_bundles,
        bundle_processes_checked,
        swap,
    )? {
        LegacyRollbackOutcome::Ignore => Ok(State::Swapped),
        LegacyRollbackOutcome::Confirmed => Ok(State::Confirmed),
        LegacyRollbackOutcome::AlreadyRolledBack => Ok(State::RolledBack),
        LegacyRollbackOutcome::RolledBack(app_to_launch) => {
            launch(how, &app_to_launch, journal_path, None)?;
            Ok(State::RolledBack)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RollbackSwap {
    /// Installed app holds `to` and backup holds `from`: swap back.
    NeedSwap,
    /// Installed app already holds `from` and backup holds `to` (a crash happened after the swap
    /// succeeded but before `RolledBack` was persisted): record `RolledBack` without swapping again.
    AlreadySwapped,
}

pub(crate) fn check_rollback_bundles(j: &Journal) -> Result<RollbackSwap, String> {
    let installed = AppVersion::of_bundle(&j.app)
        .map_err(|e| format!("installed app {}: {e}", j.app.display()))?;
    let backup_path = j.backup();
    let backup = AppVersion::of_bundle(&backup_path)
        .map_err(|e| format!("backup app {}: {e}", backup_path.display()))?;
    let installed_is_to = installed.text == j.to_version && installed.build == j.to_build;
    let backup_is_from = backup.text == j.from_version && backup.build == j.from_build;
    if installed_is_to && backup_is_from {
        return Ok(RollbackSwap::NeedSwap);
    }
    let installed_is_from = installed.text == j.from_version && installed.build == j.from_build;
    let backup_is_to = backup.text == j.to_version && backup.build == j.to_build;
    if installed_is_from && backup_is_to {
        return Ok(RollbackSwap::AlreadySwapped);
    }
    Err(format!(
        "installed ({installed}) and backup ({backup}) do not match journal ({} ({}) -> {} ({}))",
        j.from_version, j.from_build, j.to_version, j.to_build
    ))
}

const FINISH_CONTENTION_RETRY: Duration = Duration::from_millis(200);
const JOURNAL_READ_RETRY: Duration = Duration::from_secs(2);
const JOURNAL_READ_STEP: Duration = Duration::from_millis(25);

/// Acquire `journal.lock` and read the journal, retrying transient `Unreadable` errors while
/// releasing `journal.lock` between attempts. Genuine `Missing` returns `Ok((lock, None))`;
/// persistent `Unreadable` surfaces `Err`.
pub(crate) fn lock_and_read_journal_with(
    journal_path: &Path,
    budget: Duration,
    step: Duration,
    mut read_fn: impl FnMut(&Path) -> JournalFile,
) -> Result<(JournalLock, Option<Journal>), String> {
    let t0 = Instant::now();
    loop {
        let lock = lock_journal(journal_path)?;
        match read_fn(journal_path) {
            JournalFile::Valid(j) => return Ok((lock, Some(*j))),
            JournalFile::Missing => return Ok((lock, None)),
            JournalFile::Unreadable(e) => {
                drop(lock);
                if t0.elapsed() >= budget {
                    return Err(format!("could not read update journal: {e}"));
                }
                std::thread::sleep(step);
            }
        }
    }
}

fn lock_and_read_journal(journal_path: &Path) -> Result<(JournalLock, Option<Journal>), String> {
    lock_and_read_journal_with(
        journal_path,
        JOURNAL_READ_RETRY,
        JOURNAL_READ_STEP,
        Journal::read_file,
    )
}

fn clean_confirmed(journal_path: &Path, txn: &str) -> Result<State, String> {
    if txn.is_empty() {
        return Ok(State::Swapped);
    }
    let (dir, app) = {
        let (_lock, Some(cur)) = lock_and_read_journal(journal_path)? else {
            return Ok(State::Confirmed);
        };
        if cur.protocol < 2 || cur.txn != txn {
            return Ok(State::Swapped);
        }
        if cur.state != State::Confirmed {
            return Ok(cur.state);
        }
        let _ = std::fs::remove_file(journal_path);
        (cur.dir, cur.app)
    };
    let _ = remove_journal_staging(&dir, &app);
    Ok(State::Confirmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RollbackDecision {
    Ignore,
    Confirmed,
    RolledBack,
    Decided {
        app: PathBuf,
        dir: PathBuf,
        reason: String,
        app_pid: u32,
        app_start: u64,
    },
}

/// Step 1 of `rollback_v2` under `journal.lock`: decide rollback unless a concurrent confirmation
/// already won. Retries transient `Unreadable` errors and surfaces persistent read failures.
pub(crate) fn decide_rollback_v2_with(
    journal_path: &Path,
    txn: &str,
    reason: &str,
    read_budget: Duration,
    read_step: Duration,
    read_fn: impl FnMut(&Path) -> JournalFile,
) -> Result<RollbackDecision, String> {
    if txn.is_empty() {
        return Ok(RollbackDecision::Ignore);
    }
    let (_lock, Some(mut cur)) =
        lock_and_read_journal_with(journal_path, read_budget, read_step, read_fn)?
    else {
        return Ok(RollbackDecision::Ignore);
    };
    if cur.protocol < 2 || cur.txn != txn {
        return Ok(RollbackDecision::Ignore);
    }
    match cur.state {
        State::Confirmed => Ok(RollbackDecision::Confirmed),
        State::RolledBack => Ok(RollbackDecision::RolledBack),
        State::Swapped => {
            cur.rollback = true;
            if cur.failed.is_empty() {
                cur.failed = reason.chars().take(300).collect();
            }
            cur.write(journal_path)?;
            Ok(RollbackDecision::Decided {
                app: cur.app,
                dir: cur.dir,
                reason: cur.failed,
                app_pid: cur.app_pid,
                app_start: cur.app_start,
            })
        }
    }
}

/// Step 1 of `rollback_v2` under `journal.lock`: decide rollback unless a concurrent confirmation
/// already won. Exposed for deterministic multi-thread ordering tests.
#[cfg(test)]
pub(crate) fn decide_rollback_v2(
    journal_path: &Path,
    txn: &str,
    reason: &str,
) -> Result<RollbackDecision, String> {
    decide_rollback_v2_with(
        journal_path,
        txn,
        reason,
        JOURNAL_READ_RETRY,
        JOURNAL_READ_STEP,
        Journal::read_file,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "injectable test seams for deterministic rollback_v2 testing without global state"
)]
pub(crate) fn rollback_v2_with(
    journal_path: &Path,
    txn: &str,
    reason: String,
    how: Launch,
    t: &Timing,
    read_retry: Duration,
    poll_step: Duration,
    mut read_fn: impl FnMut(&Path) -> JournalFile,
    mut check_bundles_fn: impl FnMut(&Journal) -> Result<RollbackSwap, String>,
    mut busy_fn: impl FnMut(&Path, (u32, u64)) -> Result<Option<String>, String>,
    mut swap_fn: impl FnMut(&Path, &Path) -> Result<(), String>,
    mut launch_fn: impl FnMut(Launch, &Path, &Path, Option<&str>) -> Result<(), String>,
) -> Result<State, String> {
    if txn.is_empty() {
        return Ok(State::Swapped);
    }
    let home = home_from_journal(journal_path).ok_or("no update home directory")?;
    let _home_lease = acquire_shared_home_lease(&home)?;
    // 1. Decide under the journal lock: a concurrent confirmation wins over a stale timeout.
    let (initial_app, initial_dir, final_reason, mut owner) = match decide_rollback_v2_with(
        journal_path,
        txn,
        &reason,
        read_retry,
        poll_step,
        &mut read_fn,
    )? {
        RollbackDecision::Ignore => return Ok(State::Swapped),
        RollbackDecision::Confirmed => return clean_confirmed(journal_path, txn),
        RollbackDecision::RolledBack => return Ok(State::RolledBack),
        RollbackDecision::Decided {
            app,
            dir,
            reason,
            app_pid,
            app_start,
        } => (app, dir, reason, (app_pid, app_start)),
    };

    // 2 + 3. Wait (never signalling) for bundle processes and known live owner to drain, then
    // re-verify and swap under `journal.lock`. Any final under-lock drain contention or transient
    // journal read failure releases `journal.lock` and retries within the SAME original `t.settle`
    // deadline, revalidating journal, state, txn, paths, rollback, bundles, and owner each time.
    let tw = Instant::now();
    let mut unreadable_since: Option<Instant> = None;
    let app_to_launch = loop {
        loop {
            match read_fn(journal_path) {
                JournalFile::Valid(cur) => {
                    unreadable_since = None;
                    if cur.protocol < 2
                        || cur.txn != txn
                        || !paths_equal(&cur.app, &initial_app)
                        || !paths_equal(&cur.dir, &initial_dir)
                    {
                        return Ok(State::Swapped);
                    }
                    match cur.state {
                        State::Confirmed => return clean_confirmed(journal_path, txn),
                        State::RolledBack => return Ok(State::RolledBack),
                        State::Swapped if !cur.rollback => return Ok(State::Swapped),
                        State::Swapped => {
                            if cur.app_pid != 0 && cur.app_start != 0 {
                                owner = (cur.app_pid, cur.app_start);
                            }
                        }
                    }
                }
                JournalFile::Missing => return Ok(State::Swapped),
                JournalFile::Unreadable(e) => {
                    let since = *unreadable_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= read_retry || tw.elapsed() >= t.settle {
                        return Err(format!(
                            "{final_reason}; could not read update journal: {e}"
                        ));
                    }
                    std::thread::sleep(poll_step);
                    continue;
                }
            }
            match busy_fn(&initial_app, owner) {
                Ok(None) => break,
                Ok(Some(_)) | Err(_) if tw.elapsed() < t.settle => {
                    std::thread::sleep(poll_step);
                }
                Ok(Some(why)) => {
                    return Err(format!("{final_reason}; rollback postponed: {why}"));
                }
                Err(e) => {
                    return Err(format!(
                        "{final_reason}; rollback postponed: could not check running processes ({e})"
                    ));
                }
            }
        }

        let lock = lock_journal(journal_path)?;
        let mut cur = match read_fn(journal_path) {
            JournalFile::Valid(cur) => {
                unreadable_since = None;
                cur
            }
            JournalFile::Missing => return Ok(State::Swapped),
            JournalFile::Unreadable(e) => {
                drop(lock);
                let since = *unreadable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= read_retry || tw.elapsed() >= t.settle {
                    return Err(format!(
                        "{final_reason}; could not read update journal: {e}"
                    ));
                }
                std::thread::sleep(poll_step);
                continue;
            }
        };
        if cur.protocol < 2
            || cur.txn != txn
            || !paths_equal(&cur.app, &initial_app)
            || !paths_equal(&cur.dir, &initial_dir)
        {
            return Ok(State::Swapped);
        }
        match cur.state {
            State::Confirmed => {
                drop(lock);
                return clean_confirmed(journal_path, txn);
            }
            State::RolledBack => return Ok(State::RolledBack),
            State::Swapped if !cur.rollback => return Ok(State::Swapped),
            State::Swapped => {}
        }
        let swap_action =
            check_bundles_fn(&cur).map_err(|e| format!("{final_reason}; rollback refused: {e}"))?;
        if cur.app_pid != 0 && cur.app_start != 0 {
            owner = (cur.app_pid, cur.app_start);
        }
        match busy_fn(&cur.app, owner) {
            Ok(None) => {}
            Ok(Some(_)) | Err(_) if tw.elapsed() < t.settle => {
                drop(lock);
                std::thread::sleep(poll_step);
                continue;
            }
            Ok(Some(why)) => {
                return Err(format!("{final_reason}; rollback postponed: {why}"));
            }
            Err(e) => {
                return Err(format!(
                    "{final_reason}; rollback postponed: could not check running processes ({e})"
                ));
            }
        }
        if swap_action == RollbackSwap::NeedSwap {
            swap_fn(&cur.backup(), &cur.app)
                .map_err(|e| format!("{final_reason}; rollback failed: {e}"))?;
        }
        cur.state = State::RolledBack;
        cur.reason = final_reason;
        cur.at = now_s();
        cur.write(journal_path)?;
        break cur.app;
    };
    launch_fn(how, &app_to_launch, journal_path, None)?;
    Ok(State::RolledBack)
}

pub(crate) fn rollback_v2(
    journal_path: &Path,
    txn: &str,
    reason: String,
    how: Launch,
    t: &Timing,
) -> Result<State, String> {
    let home = home_from_journal(journal_path).ok_or("no update home directory")?;
    let mut asked = ControllerAsk::default();
    rollback_v2_with(
        journal_path,
        txn,
        reason,
        how,
        t,
        JOURNAL_READ_RETRY,
        Duration::from_millis(100),
        Journal::read_file,
        check_rollback_bundles,
        |app, owner| {
            asked.busy(app, owner, ASK_CONTROLLER_EVERY, || {
                ask_controller(app, &home, Stdio::null())
            })
        },
        swap,
        launch,
    )
}

pub(crate) enum FinishAcquire {
    Done(State),
    CleanConfirmed(String, FinisherLock),
    Ready(Box<Journal>, FinisherLock),
}

/// Take `journal.lock` first and then nonblocking `finisher.lock`, validate the journal, and bind
/// (protocol 2) or clear (legacy) the finisher guard before releasing `journal.lock`. Suppresses
/// duplicates immediately only for a verifiably matching active holder, retries transient
/// contention and journal read errors while releasing `journal.lock`, and surfaces persistent
/// mismatched-finisher or read errors instead of silently returning `Done(Swapped)`.
pub(crate) fn finish_acquire_with(
    journal_path: &Path,
    expected_txn: Option<&str>,
    contention_budget: Duration,
    read_budget: Duration,
    mut read_fn: impl FnMut(&Path) -> JournalFile,
) -> Result<FinishAcquire, String> {
    let mut contention_since: Option<Instant> = None;
    let mut unreadable_since: Option<Instant> = None;
    loop {
        let lock = lock_journal(journal_path)?;
        let mut finisher = match finisher_lock_checked(journal_path) {
            Ok(l) => {
                contention_since = None;
                l
            }
            Err(FinisherLockError::Io(e)) => {
                return Err(format!("could not lock update finisher: {e}"));
            }
            Err(FinisherLockError::Held) => {
                let want = expected_txn.filter(|s| !s.is_empty()).unwrap_or("");
                match inspect_held_finisher(journal_path, want)? {
                    HeldFinisher::ActiveMatching => {
                        return Ok(FinishAcquire::Done(State::Swapped));
                    }
                    HeldFinisher::Unbound => {
                        let since = *contention_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= contention_budget {
                            if !want.is_empty() {
                                return Err("another update finisher is already running".into());
                            }
                            return Ok(FinishAcquire::Done(State::Swapped));
                        }
                        drop(lock);
                        std::thread::sleep(JOURNAL_READ_STEP);
                        continue;
                    }
                    HeldFinisher::ActiveOther => {
                        let since = *contention_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= contention_budget {
                            return Err("another update finisher is already running".into());
                        }
                        drop(lock);
                        std::thread::sleep(JOURNAL_READ_STEP);
                        continue;
                    }
                }
            }
        };
        let j = match read_fn(journal_path) {
            JournalFile::Valid(j) => j,
            JournalFile::Missing => return Err("no usable update journal".into()),
            JournalFile::Unreadable(e) => {
                drop(finisher);
                drop(lock);
                let since = *unreadable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= read_budget {
                    return Err(format!("could not read update journal: {e}"));
                }
                std::thread::sleep(JOURNAL_READ_STEP);
                continue;
            }
        };
        if j.protocol < 2 {
            if expected_txn.is_some() {
                return Ok(FinishAcquire::Done(State::Swapped));
            }
            if j.state != State::Swapped {
                return Ok(FinishAcquire::Done(j.state));
            }
            finisher
                .clear()
                .map_err(|e| format!("could not clear update finisher metadata: {e}"))?;
            return Ok(FinishAcquire::Ready(j, finisher));
        }
        let Some(want) = expected_txn.filter(|s| !s.is_empty()) else {
            return Ok(FinishAcquire::Done(State::Swapped));
        };
        if j.txn != want {
            return Ok(FinishAcquire::Done(State::Swapped));
        }
        match j.state {
            State::Confirmed => {
                finisher
                    .bind(&j.txn)
                    .map_err(|e| format!("could not bind update finisher: {e}"))?;
                return Ok(FinishAcquire::CleanConfirmed(want.to_string(), finisher));
            }
            State::RolledBack => return Ok(FinishAcquire::Done(State::RolledBack)),
            State::Swapped => {
                finisher
                    .bind(&j.txn)
                    .map_err(|e| format!("could not bind update finisher: {e}"))?;
                return Ok(FinishAcquire::Ready(j, finisher));
            }
        }
    }
}

pub(crate) fn finish_acquire(
    journal_path: &Path,
    expected_txn: Option<&str>,
) -> Result<FinishAcquire, String> {
    finish_acquire_with(
        journal_path,
        expected_txn,
        FINISH_CONTENTION_RETRY,
        JOURNAL_READ_RETRY,
        Journal::read_file,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MonitorOutcome {
    MissingOrSuperseded,
    Confirmed,
    RolledBack,
    StartupCap,
    Rollback(String),
}

#[allow(
    clippy::too_many_arguments,
    reason = "injectable test seams for deterministic monitor_v2 testing without global state"
)]
pub(crate) fn monitor_v2_with(
    journal_path: &Path,
    txn: &str,
    initial_beat: u64,
    t: &Timing,
    read_retry: Duration,
    poll_step: Duration,
    mut read_fn: impl FnMut(&Path) -> JournalFile,
    mut owner_alive_fn: impl FnMut(u32, u64, &Path) -> bool,
    mut procs_fn: impl FnMut(&Path) -> Result<Vec<(i32, PathBuf)>, String>,
) -> Result<MonitorOutcome, String> {
    let t1 = Instant::now();
    let mut gone_since: Option<Instant> = None;
    let mut last_beat = initial_beat;
    let mut last_beat_at = t1;
    let mut unreadable_since: Option<Instant> = None;
    loop {
        let cur = match read_fn(journal_path) {
            JournalFile::Valid(cur) => {
                unreadable_since = None;
                cur
            }
            JournalFile::Missing => return Ok(MonitorOutcome::MissingOrSuperseded),
            JournalFile::Unreadable(e) => {
                let since = *unreadable_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= read_retry {
                    return Err(format!("could not read update journal: {e}"));
                }
                std::thread::sleep(poll_step);
                continue;
            }
        };
        if cur.protocol < 2 || cur.txn != txn {
            return Ok(MonitorOutcome::MissingOrSuperseded);
        }
        match cur.state {
            State::Confirmed => return Ok(MonitorOutcome::Confirmed),
            State::RolledBack => return Ok(MonitorOutcome::RolledBack),
            State::Swapped => {}
        }
        if !cur.failed.is_empty() {
            return Ok(MonitorOutcome::Rollback(cur.failed));
        }
        if cur.rollback {
            return Ok(MonitorOutcome::Rollback(
                "the update was undone".to_string(),
            ));
        }
        if cur.beat != last_beat {
            last_beat = cur.beat;
            last_beat_at = Instant::now();
        }
        let owner_running = cur.app_pid != std::process::id()
            && owner_alive_fn(cur.app_pid, cur.app_start, &cur.app);
        let running = owner_running
            || match procs_fn(&cur.app) {
                Ok(procs) => !procs.is_empty(),
                Err(_) => true,
            };
        if running {
            gone_since = None;
            if last_beat_at.elapsed() > t.hang_after {
                return Ok(MonitorOutcome::Rollback(
                    "the new version stopped responding while starting".to_string(),
                ));
            }
            if t1.elapsed() > t.startup_cap {
                return Ok(MonitorOutcome::StartupCap);
            }
        } else {
            let g = *gone_since.get_or_insert_with(Instant::now);
            if t1.elapsed() > t.gone_grace && g.elapsed() > Duration::from_secs(3) {
                return Ok(MonitorOutcome::Rollback(
                    "the new version quit before it finished starting".to_string(),
                ));
            }
            if t1.elapsed() > t.confirm_timeout {
                return Ok(MonitorOutcome::Rollback(
                    "the new version did not start".to_string(),
                ));
            }
        }
        std::thread::sleep(poll_step);
    }
}

/// The finisher (run detached by the old app from the backup copy of its binary): relaunch
/// and confirm, or roll back. Protocol-2 journals require a matching `expected_txn`.
pub fn finish(
    journal_path: &Path,
    expected_txn: Option<&str>,
    how: Launch,
    t: &Timing,
) -> Result<State, String> {
    let home = home_from_journal(journal_path).ok_or("no update home directory")?;
    let _home_lease = acquire_shared_home_lease(&home)?;
    let (j, _finisher) = match finish_acquire(journal_path, expected_txn)? {
        FinishAcquire::Done(st) => return Ok(st),
        FinishAcquire::CleanConfirmed(want, _finisher) => {
            return clean_confirmed(journal_path, &want);
        }
        FinishAcquire::Ready(j, finisher) => (*j, finisher),
    };
    if j.protocol < 2 {
        return finish_legacy(journal_path, &j, how, t);
    }
    let txn = j.txn.clone();
    if j.rollback || !j.failed.is_empty() {
        let reason = if j.failed.is_empty() {
            "the update was undone".to_string()
        } else {
            j.failed.clone()
        };
        return rollback_v2(journal_path, &txn, reason, how, t);
    }
    // 1. the old app exits
    let t0 = Instant::now();
    while j.swapper_alive() && t0.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if j.swapper_alive() {
        return Ok(State::Swapped);
    }
    // 2. re-verify under lock before launching (skip launch if recorded candidate is still alive)
    let (app_to_launch, need_launch, last_beat) = {
        let (_lock, Some(cur)) = lock_and_read_journal(journal_path)? else {
            return Ok(State::Swapped);
        };
        if cur.protocol < 2 || cur.txn != txn {
            return Ok(State::Swapped);
        }
        match cur.state {
            State::Confirmed => {
                drop(_lock);
                return clean_confirmed(journal_path, &txn);
            }
            State::RolledBack => return Ok(State::RolledBack),
            State::Swapped => {}
        }
        if cur.rollback || !cur.failed.is_empty() {
            let reason = if cur.failed.is_empty() {
                "the update was undone".to_string()
            } else {
                cur.failed.clone()
            };
            drop(_lock);
            return rollback_v2(journal_path, &txn, reason, how, t);
        }
        let owner_running =
            cur.app_pid != std::process::id() && owner_alive(cur.app_pid, cur.app_start, &cur.app);
        (cur.app, !owner_running, cur.beat)
    };
    if need_launch && let Err(e) = launch(how, &app_to_launch, journal_path, Some(&txn)) {
        return rollback_v2(journal_path, &txn, e, how, t);
    }
    match monitor_v2_with(
        journal_path,
        &txn,
        last_beat,
        t,
        JOURNAL_READ_RETRY,
        Duration::from_millis(250),
        Journal::read_file,
        owner_alive,
        bundle_processes_checked,
    )? {
        MonitorOutcome::MissingOrSuperseded | MonitorOutcome::StartupCap => Ok(State::Swapped),
        MonitorOutcome::Confirmed => clean_confirmed(journal_path, &txn),
        MonitorOutcome::RolledBack => Ok(State::RolledBack),
        MonitorOutcome::Rollback(reason) => rollback_v2(journal_path, &txn, reason, how, t),
    }
}

/// What the starting app learns from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Startup {
    Nothing,
    /// This app is the new version and has confirmed its start.
    Updated {
        from: String,
        to: String,
    },
    /// This app is the new version (protocol 2) and will confirm once ready.
    /// `registered` is true only when launched with a matching `TXN_ENV` and this process's own
    /// `(pid, start)` was persisted as the transaction owner.
    Pending {
        from: String,
        to: String,
        txn: String,
        registered: bool,
    },
    /// A rollback was already decided for this update; the backup's finisher must finish it.
    Recover {
        txn: String,
    },
    /// This app is the old version: the update was undone.
    RolledBack {
        version: String,
        reason: String,
    },
    /// This process's executing image is positively not the restored regular executable currently
    /// installed for a `RolledBack` or interrupted-reversal (`AlreadySwapped`) journal; exit early
    /// without mutating the journal/staging or entering UI setup.
    Superseded,
}

/// Handle non-new-candidate journal states while holding `journal.lock`. Unlinks `journal_path`
/// under the lock when safe and returns any staging directory to remove after dropping the lock.
fn startup_other_locked_with(
    j: &Journal,
    journal_path: &Path,
    own: &AppVersion,
    restored_check: impl FnOnce(&Journal) -> Result<bool, String>,
    unlink_journal: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> (Startup, Option<PathBuf>) {
    match j.state {
        // The swap never happened (a crash before it) or a rollback swapped back without
        // writing its state: require BOTH `journal.lock` (held by caller) and `finisher.lock`,
        // a fresh locked `check_rollback_bundles(j) == Ok(AlreadySwapped)` proving the installed
        // bundle is `from` and the staging bundle is `to`, AND `restored_check(j) == Ok(true)`
        // before unlinking the journal and handing off staging cleanup. A positively wrong
        // executing image (`Ok(false)`) returns `Startup::Superseded` while preserving journal
        // and staging; any uncertainty (`Err`) or unlink failure leaves both untouched.
        State::Swapped
            if j.from_build == own.build && j.to_build != own.build && !j.swapper_alive() =>
        {
            if let Some(_fin) = finisher_lock(journal_path)
                && check_rollback_bundles(j) == Ok(RollbackSwap::AlreadySwapped)
            {
                return match restored_check(j) {
                    Ok(true) if unlink_journal(journal_path).is_ok() => {
                        (Startup::Nothing, Some(j.dir.clone()))
                    }
                    Ok(false) => (Startup::Superseded, None),
                    Ok(true) | Err(_) => (Startup::Nothing, None),
                };
            }
            (Startup::Nothing, None)
        }
        // Only the genuine restored image may consume a `RolledBack` journal: require fresh
        // installed `(from_version, from_build)` and valid current kernel cdhash matching the
        // regular installed main executable, and require journal unlink to succeed before
        // returning the notice or cleaning staging. A positively wrong executing image (`Ok(false)`)
        // returns `Startup::Superseded` (even if `own` was read before the swap) while preserving
        // journal and staging; any mismatch or uncertainty (`Err`) returns `Startup::Nothing` and
        // preserves both.
        State::RolledBack => match restored_check(j) {
            Ok(true) => {
                if unlink_journal(journal_path).is_ok() {
                    (
                        Startup::RolledBack {
                            version: j.from_version.clone(),
                            reason: j.reason.clone(),
                        },
                        Some(j.dir.clone()),
                    )
                } else {
                    (Startup::Nothing, None)
                }
            }
            Ok(false) => (Startup::Superseded, None),
            Err(_) => (Startup::Nothing, None),
        },
        // A confirmation whose finisher is gone: clean up after it.
        State::Confirmed if now_s().saturating_sub(j.at) > 600 => {
            if let Some(_fin) = finisher_lock(journal_path) {
                let _ = std::fs::remove_file(journal_path);
                return (Startup::Nothing, Some(j.dir.clone()));
            }
            (Startup::Nothing, None)
        }
        _ => (Startup::Nothing, None),
    }
}

/// Verify that `app`, `<app>/Contents`, and `<app>/Contents/Info.plist` are real (non-symlink)
/// directories and regular file.
fn check_regular_bundle_plist(app: &Path) -> Result<(), String> {
    let app_meta = std::fs::symlink_metadata(app).map_err(|e| format!("{}: {e}", app.display()))?;
    if !app_meta.file_type().is_dir() {
        return Err(format!("{} is not an app folder", app.display()));
    }
    let contents = app.join("Contents");
    let contents_meta =
        std::fs::symlink_metadata(&contents).map_err(|e| format!("{}: {e}", contents.display()))?;
    if !contents_meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", contents.display()));
    }
    let plist = contents.join("Info.plist");
    let plist_meta =
        std::fs::symlink_metadata(&plist).map_err(|e| format!("{}: {e}", plist.display()))?;
    if !plist_meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", plist.display()));
    }
    Ok(())
}

/// Freshly verify that `app` is a real directory whose regular `Contents/Info.plist` matches
/// `(expected_version, expected_build)` (never trusting a pre-lock `own` observation).
fn installed_version_matches(
    app: &Path,
    expected_version: &str,
    expected_build: u64,
) -> Result<(), String> {
    check_regular_bundle_plist(app)?;
    let installed = AppVersion::of_bundle(app)?;
    if installed.text != expected_version || installed.build != expected_build {
        return Err(format!(
            "installed app ({installed}) does not match expected {expected_version} ({expected_build})"
        ));
    }
    Ok(())
}

/// Test-only helper: freshly verify that `j.app` matches the journal's candidate version/build.
#[cfg(test)]
pub(crate) fn installed_candidate_version_matches(j: &Journal) -> Result<(), String> {
    installed_version_matches(&j.app, &j.to_version, j.to_build)
}

/// Test-only helper: freshly verify that `own` and `j.app` match the journal's restored
/// `(from_version, from_build)` without comparing the running binary's cdhash.
#[cfg(test)]
fn fixture_restored_version_matches(j: &Journal, own: &AppVersion) -> Result<bool, String> {
    if own.build != j.from_build {
        return Err(format!(
            "running build {} does not match restored build {}",
            own.build, j.from_build
        ));
    }
    installed_version_matches(&j.app, &j.from_version, j.from_build)?;
    Ok(true)
}

/// Resolve `<app>/Contents/MacOS/<main_exe>` as a regular (non-symlink) executable matching the
/// bundle's `CFBundleExecutable` (`MAIN_EXE`).
fn bundle_main_exe(app: &Path) -> Result<PathBuf, String> {
    let macos = app.join("Contents/MacOS");
    let macos_meta =
        std::fs::symlink_metadata(&macos).map_err(|e| format!("{}: {e}", macos.display()))?;
    if !macos_meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", macos.display()));
    }
    let plist = app.join("Contents/Info.plist");
    let exe_name = crate::version::plist_string(&plist, "CFBundleExecutable")?;
    if exe_name != MAIN_EXE {
        return Err(format!(
            "unexpected bundle executable {exe_name:?} in {}",
            plist.display()
        ));
    }
    let exe = macos.join(&exe_name);
    let exe_meta =
        std::fs::symlink_metadata(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    if !exe_meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", exe.display()));
    }
    Ok(exe)
}

/// Read-only check comparing this process's valid kernel `CS_VALID` cdhash against the 20-byte
/// static cdhash declared by the current regular (non-symlink) main executable of the regular
/// bundle at `app`, independent of any journal or version. Returns `Ok(true)` on a match,
/// `Ok(false)` only on a positive mismatch, and `Err` on any missing/symlinked path or
/// unverifiable image.
pub fn running_image_matches_installed_bundle(app: &Path) -> Result<bool, String> {
    check_regular_bundle_plist(app)?;
    let exe = bundle_main_exe(app)?;
    codesign::check_running_image_executable(&exe)
}

/// Bind startup and commit decisions under `journal.lock` to the installed bundle at `app`:
/// require fresh installed version/build equal to `(expected_version, expected_build)` AND
/// compare the running process's valid kernel `CS_VALID` cdhash against the 20-byte static cdhash
/// declared by the regular (non-symlink) main executable at `app` (`Ok(false)` only when
/// version/build matches and the 20-byte static cdhash differs; `Err` on any mismatch or
/// unavailable check).
fn running_image_matches_installed(
    app: &Path,
    expected_version: &str,
    expected_build: u64,
) -> Result<bool, String> {
    installed_version_matches(app, expected_version, expected_build)?;
    running_image_matches_installed_bundle(app)
}

/// Bind candidate acceptance under `journal.lock` to the installed bundle at `j.app`: require
/// fresh installed version/build equal to `(j.to_version, j.to_build)` AND running kernel
/// `CS_VALID` + cdhash matching the regular (non-symlink) main executable at `j.app`.
fn running_image_matches_installed_candidate(j: &Journal) -> Result<(), String> {
    if running_image_matches_installed(&j.app, &j.to_version, j.to_build)? {
        Ok(())
    } else {
        Err(format!(
            "running image does not match installed candidate {} ({})",
            j.to_version, j.to_build
        ))
    }
}

/// Bind `RolledBack` consumption under `journal.lock` to the restored bundle at `j.app`: require
/// fresh installed version/build equal to `(j.from_version, j.from_build)` AND check running
/// kernel `CS_VALID` + 20-byte static cdhash against the regular (non-symlink) main executable.
fn running_image_matches_installed_restored(j: &Journal) -> Result<bool, String> {
    running_image_matches_installed(&j.app, &j.from_version, j.from_build)
}

fn confirm_locked_with_checks(
    j: &mut Journal,
    journal_path: &Path,
    own: &AppVersion,
    candidate_matches: impl FnOnce(&Journal) -> Result<(), String>,
    restored_check: impl FnOnce(&Journal) -> Result<bool, String>,
    write_journal: impl FnOnce(&Journal, &Path) -> Result<(), String>,
    unlink_journal: &mut dyn FnMut(&Path) -> std::io::Result<()>,
) -> (Startup, Option<PathBuf>) {
    // Prefer the new candidate when `from_build == to_build`.
    if j.state == State::Swapped && j.to_build == own.build {
        if j.rollback || !j.failed.is_empty() || candidate_matches(j).is_err() {
            return (Startup::Nothing, None);
        }
        let prev_state = j.state;
        let prev_at = j.at;
        j.state = State::Confirmed;
        j.at = now_s();
        if write_journal(j, journal_path).is_err() {
            j.state = prev_state;
            j.at = prev_at;
            return (Startup::Nothing, None);
        }
        (
            Startup::Updated {
                from: j.from_version.clone(),
                to: j.to_version.clone(),
            },
            None,
        )
    } else {
        startup_other_locked_with(j, journal_path, own, restored_check, unlink_journal)
    }
}

#[cfg(test)]
pub(crate) fn confirm_locked_with(
    j: &mut Journal,
    journal_path: &Path,
    own: &AppVersion,
    candidate_matches: impl FnOnce(&Journal) -> Result<(), String>,
    write_journal: impl FnOnce(&Journal, &Path) -> Result<(), String>,
) -> (Startup, Option<PathBuf>) {
    confirm_locked_with_checks(
        j,
        journal_path,
        own,
        candidate_matches,
        |j| fixture_restored_version_matches(j, own),
        write_journal,
        &mut unlink_journal_file,
    )
}

#[cfg(test)]
pub(crate) fn confirm_with(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    candidate_matches: impl Fn(&Journal) -> Result<(), String>,
) -> Startup {
    let Some(j0) = Journal::read(journal_path) else {
        cleanup_stale(app, journal_path);
        return Startup::Nothing;
    };
    if !paths_equal(&j0.app, app) {
        cleanup_stale(app, journal_path);
        return Startup::Nothing;
    }
    let mut dir_to_clean = None;
    let mut result = Startup::Nothing;
    if let Ok(_lock) = lock_journal(journal_path)
        && let Some(mut j) = Journal::read(journal_path)
        && paths_equal(&j.app, app)
    {
        let (st, dir) =
            confirm_locked_with(&mut j, journal_path, own, &candidate_matches, |j, p| {
                j.write(p)
            });
        result = st;
        dir_to_clean = dir;
    }
    if let Some(dir) = dir_to_clean {
        let _ = remove_journal_staging(&dir, app);
    }
    if result != Startup::Superseded {
        cleanup_stale(app, journal_path);
    }
    result
}

/// Test-only legacy startup fixture helper (production callers use `begin`, which enforces the
/// running-image identity check for both legacy and protocol-2 journals).
#[cfg(test)]
pub(crate) fn confirm(journal_path: &Path, app: &Path, own: &AppVersion) -> Startup {
    confirm_with(journal_path, app, own, installed_candidate_version_matches)
}

#[allow(
    clippy::too_many_arguments,
    reason = "injectable test seams for deterministic begin testing without global state"
)]
fn begin_with_inner(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    launched_txn: Option<&str>,
    mut read_journal: impl FnMut(&Path) -> Option<Journal>,
    candidate_matches: impl FnOnce(&Journal) -> Result<(), String>,
    restored_check: impl FnOnce(&Journal) -> Result<bool, String>,
    mut unlink_journal: impl FnMut(&Path) -> std::io::Result<()>,
) -> Startup {
    let Some(j0) = read_journal(journal_path) else {
        cleanup_stale(app, journal_path);
        return Startup::Nothing;
    };
    if !paths_equal(&j0.app, app) {
        cleanup_stale(app, journal_path);
        return Startup::Nothing;
    }
    let mut dir_to_clean = None;
    let mut result = Startup::Nothing;
    if let Ok(_lock) = lock_journal(journal_path)
        && let Some(mut j) = read_journal(journal_path)
        && paths_equal(&j.app, app)
    {
        if j.protocol < 2 {
            // Explicit txn (even empty) must never dispatch into legacy journal handling.
            if launched_txn.is_some() {
                result = Startup::Nothing;
            } else {
                let (st, dir) = confirm_locked_with_checks(
                    &mut j,
                    journal_path,
                    own,
                    candidate_matches,
                    restored_check,
                    |j, p| j.write(p),
                    &mut unlink_journal,
                );
                result = st;
                dir_to_clean = dir;
            }
        } else if let Some(t) = launched_txn
            && (t.is_empty() || j.txn.is_empty() || t != j.txn)
        {
            // Mismatched or empty explicit txn must return without action.
            result = Startup::Nothing;
        } else if j.state == State::Swapped && j.to_build == own.build {
            // Prefer the new candidate when `from_build == to_build`.
            if j.txn.is_empty() || candidate_matches(&j).is_err() {
                result = Startup::Nothing;
            } else if j.rollback || !j.failed.is_empty() {
                result = Startup::Recover { txn: j.txn };
            } else {
                let me = std::process::id();
                let my_start = process_start(me).filter(|&s| s != 0);
                let is_self = my_start.is_some_and(|s| j.app_pid == me && j.app_start == s);
                if (!is_self && owner_alive(j.app_pid, j.app_start, &j.app))
                    || (launched_txn.is_none() && finisher_running(journal_path))
                {
                    result = Startup::Nothing;
                } else {
                    let mut registered = false;
                    if launched_txn == Some(j.txn.as_str())
                        && let Some(my_start) = my_start
                    {
                        if is_self {
                            registered = true;
                        } else {
                            j.app_pid = me;
                            j.app_start = my_start;
                            if j.write(journal_path).is_ok() {
                                registered = true;
                            }
                        }
                    }
                    result = Startup::Pending {
                        from: j.from_version,
                        to: j.to_version,
                        txn: j.txn,
                        registered,
                    };
                }
            }
        } else {
            let (st, dir) = startup_other_locked_with(
                &j,
                journal_path,
                own,
                restored_check,
                &mut unlink_journal,
            );
            result = st;
            dir_to_clean = dir;
        }
    }
    if let Some(dir) = dir_to_clean {
        let _ = remove_journal_staging(&dir, app);
    }
    if result != Startup::Superseded {
        cleanup_stale(app, journal_path);
    }
    result
}

#[cfg(test)]
pub(crate) fn begin_with(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    launched_txn: Option<&str>,
    candidate_matches: impl Fn(&Journal) -> Result<(), String>,
) -> Startup {
    begin_with_inner(
        journal_path,
        app,
        own,
        launched_txn,
        Journal::read,
        candidate_matches,
        |j| fixture_restored_version_matches(j, own),
        unlink_journal_file,
    )
}

#[cfg(test)]
pub(crate) fn begin_with_unlink(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    launched_txn: Option<&str>,
    unlink_journal: impl FnMut(&Path) -> std::io::Result<()>,
) -> Startup {
    begin_with_inner(
        journal_path,
        app,
        own,
        launched_txn,
        Journal::read,
        running_image_matches_installed_candidate,
        running_image_matches_installed_restored,
        unlink_journal,
    )
}

#[cfg(test)]
pub(crate) fn begin_with_reads(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    launched_txn: Option<&str>,
    read_journal: impl FnMut(&Path) -> Option<Journal>,
) -> Startup {
    begin_with_inner(
        journal_path,
        app,
        own,
        launched_txn,
        read_journal,
        running_image_matches_installed_candidate,
        running_image_matches_installed_restored,
        unlink_journal_file,
    )
}

/// Protocol 2 startup check: legacy journals confirm under the same running-image guard;
/// protocol 2 journals stay `Pending` until the app calls `commit` (or return `Recover` if a
/// rollback is owed). Requires fresh installed version/build and running kernel `CS_VALID` +
/// cdhash matching the regular main executable at `<journal.app>` under lock for candidate
/// acceptance, `RolledBack` consumption, and `AlreadySwapped` cleanup, returning `Superseded`
/// when the running image is positively not the restored regular executable.
pub fn begin(
    journal_path: &Path,
    app: &Path,
    own: &AppVersion,
    launched_txn: Option<&str>,
) -> Startup {
    begin_with_inner(
        journal_path,
        app,
        own,
        launched_txn,
        Journal::read,
        running_image_matches_installed_candidate,
        running_image_matches_installed_restored,
        unlink_journal_file,
    )
}

/// Protocol 2: bump the heartbeat counter while startup is still in progress.
pub fn beat(journal_path: &Path, txn: &str) {
    if txn.is_empty() || journal_path.symlink_metadata().is_err() {
        return;
    }
    let Ok(_lock) = lock_journal(journal_path) else {
        return;
    };
    let Some(mut j) = Journal::read(journal_path) else {
        return;
    };
    if j.protocol >= 2
        && j.txn == txn
        && j.state == State::Swapped
        && !j.rollback
        && j.failed.is_empty()
    {
        j.beat = j.beat.saturating_add(1);
        let _ = j.write(journal_path);
    }
}

pub(crate) fn commit_with(
    journal_path: &Path,
    txn: &str,
    candidate_matches: impl Fn(&Journal) -> Result<(), String>,
) -> bool {
    if txn.is_empty() || journal_path.symlink_metadata().is_err() {
        return false;
    }
    let dir_to_clean = {
        let Ok(_lock) = lock_journal(journal_path) else {
            return false;
        };
        let Some(mut j) = Journal::read(journal_path) else {
            return false;
        };
        if j.protocol < 2
            || j.txn != txn
            || j.state != State::Swapped
            || j.rollback
            || !j.failed.is_empty()
            || candidate_matches(&j).is_err()
        {
            return false;
        }
        j.state = State::Confirmed;
        j.at = now_s();
        if j.write(journal_path).is_err() {
            return false;
        }
        if let Some(_fin) = finisher_lock(journal_path) {
            let _ = std::fs::remove_file(journal_path);
            Some((j.dir, j.app))
        } else {
            None
        }
    };
    if let Some((dir, app)) = dir_to_clean {
        let _ = remove_journal_staging(&dir, &app);
    }
    true
}

/// Protocol 2: confirm the update in the journal. Returns false if a rollback or failure was
/// already recorded (never overrides it), or if the running image no longer matches the
/// installed candidate at `<journal.app>`. Removes the journal under lock and cleans up the
/// backup outside the lock when no finisher is running.
pub fn commit(journal_path: &Path, txn: &str) -> bool {
    commit_with(journal_path, txn, running_image_matches_installed_candidate)
}

/// Protocol 2: record the first startup failure reason for the finisher to roll back on.
pub fn report_failure(journal_path: &Path, txn: &str, reason: &str) {
    if txn.is_empty() || journal_path.symlink_metadata().is_err() {
        return;
    }
    let Ok(_lock) = lock_journal(journal_path) else {
        return;
    };
    let Some(mut j) = Journal::read(journal_path) else {
        return;
    };
    if j.protocol >= 2
        && j.txn == txn
        && j.state == State::Swapped
        && !j.rollback
        && j.failed.is_empty()
    {
        j.failed = reason.chars().take(300).collect();
        let _ = j.write(journal_path);
    }
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb
}

fn staging_in_app_parent(dir: &Path, app: &Path) -> bool {
    let named = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(STAGING_PREFIX) && !n.contains('/'));
    let (Some(dp), Some(ap)) = (dir.parent(), app.parent()) else {
        return false;
    };
    named && dir.is_absolute() && app.is_absolute() && paths_equal(dp, ap)
}

fn remove_journal_staging(dir: &Path, app: &Path) -> Result<(), String> {
    if !staging_in_app_parent(dir, app) {
        return Err(format!(
            "staging directory {} is not in {}'s parent",
            dir.display(),
            app.display()
        ));
    }
    remove_staging(dir)
}

/// Ambient cleanup: only remove proven stale, owned, EMPTY `.vmmate-update-*` sibling directories
/// (`rmdir` only — never recursively delete a nonempty staging directory that may hold the only
/// backup). Fails closed if the journal file is present but unreadable or malformed.
pub fn cleanup_stale(app: &Path, journal_path: &Path) {
    let Some(parent) = app.parent() else { return };
    let live = match Journal::read_file(journal_path) {
        JournalFile::Unreadable(_) => return,
        JournalFile::Valid(j) => Some(j.dir),
        JournalFile::Missing => None,
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return;
    };
    // SAFETY: getuid(2) takes no arguments and cannot fail.
    let my_uid = unsafe { libc::getuid() };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(n) = name.to_str() else { continue };
        if !n.starts_with(STAGING_PREFIX) {
            continue;
        }
        let p = e.path();
        if live.as_ref().is_some_and(|l| paths_equal(l, &p)) {
            continue;
        }
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !m.file_type().is_dir() {
            continue;
        }
        let old = m
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|d| d > Duration::from_secs(3600));
        let ours = std::os::unix::fs::MetadataExt::uid(&m) == my_uid;
        if old && ours {
            // Never use recursive remove_staging in ambient sweep: rmdir removes only empty dirs.
            let _ = std::fs::remove_dir(&p);
        }
    }
}

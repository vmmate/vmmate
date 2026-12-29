//! The frames directory's doorbell: how an on-screen presenter (crates/vmmate-present)
//! learns that a frame changed without polling every header 30 times a second.
//!
//! The presenter creates a FIFO `<VMMATE_FRAMES>/.doorbell` and keeps it open for reading
//! (and once for writing, so it never sees end-of-file). Every publication into a frame
//! (`Mapping::end_write`: CPU flushes, cross-process drawing, GPU presents) and every change of
//! a frame's placement or shown state writes one byte into it, non-blocking: a full pipe means
//! a wake-up is pending already, so the byte is dropped. Without a presenter nothing reads it;
//! the writer then tries to open it at most every [`RETRY`] (an `open` that fails with ENXIO or
//! ENOENT), so a headless run without a presenter pays one clock read per publication.
//!
//! The byte carries no data: the presenter re-reads the headers it shows. A guest may write
//! into the FIFO itself (it is the guest's directory), which only wakes the presenter, whose
//! refresh is rate limited; it may also remove it, and the presenter then falls back to polling.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The doorbell's file name inside the frames directory (not a `.frame`, so listings skip it).
pub const NAME: &str = ".doorbell";

/// How long a writer waits before it tries to open a doorbell that was not there (or had no
/// reader) again.
const RETRY: Duration = Duration::from_millis(500);

/// <sys/fcntl.h> F_SETNOSIGPIPE (not in the libc crate).
#[cfg(target_os = "macos")]
const F_SETNOSIGPIPE: libc::c_int = 73;

struct Bell {
    path: Option<PathBuf>,
    fd: Option<OwnedFd>,
    last_try: Option<Instant>,
}

static BELL: Mutex<Bell> = Mutex::new(Bell {
    path: None,
    fd: None,
    last_try: None,
});

/// Open the doorbell of `dir` for writing: a FIFO with a reader, non-blocking, never
/// following a link, and without SIGPIPE when the reader goes.
fn open(path: &Path) -> Option<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: c is a valid NUL-terminated path; the result is checked.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_WRONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd was just opened and is owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: fstat into a zeroed struct on our own descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is the descriptor opened above and still owned; st is a writable stat for fstat to fill.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFIFO
    {
        return None;
    }
    #[cfg(target_os = "macos")]
    // SAFETY: F_SETNOSIGPIPE on our own descriptor: a write after the reader closed returns
    // EPIPE instead of killing the process.
    if unsafe { libc::fcntl(fd.as_raw_fd(), F_SETNOSIGPIPE, 1) } != 0 {
        return None; // never write where a reader's exit could kill the app
    }
    Some(fd)
}

/// Whether a presenter reads this process's doorbell: the FIFO is open for writing here (opened at
/// a ring, dropped when the reader went). The in-process present's sign of a presenter before it
/// writes its first ack (PR1).
#[cfg_attr(
    not(all(feature = "gpu", target_os = "macos")),
    allow(
        dead_code,
        reason = "used only by the in-process present and the headless frame cap (gpu feature on macOS)"
    )
)]
pub(crate) fn has_reader() -> bool {
    BELL.lock().is_ok_and(|b| b.fd.is_some())
}

/// Ring the doorbell of the process's frames directory (`VMMATE_FRAMES`).
pub(crate) fn ring() {
    let Ok(mut b) = BELL.lock() else { return };
    if b.path.is_none() {
        match std::env::var_os("VMMATE_FRAMES") {
            Some(d) => b.path = Some(PathBuf::from(d).join(NAME)),
            None => return,
        }
    }
    ring_locked(&mut b, Instant::now());
}

fn ring_locked(b: &mut Bell, now: Instant) {
    if b.fd.is_none() {
        if b.last_try.is_some_and(|t| now.duration_since(t) < RETRY) {
            return;
        }
        b.last_try = Some(now);
        b.fd = b.path.as_deref().and_then(open);
    }
    let Some(fd) = b.fd.as_ref() else { return };
    // SAFETY: a one-byte write from a stack byte into our own descriptor.
    let n = unsafe { libc::write(fd.as_raw_fd(), [1u8].as_ptr().cast(), 1) };
    if n < 0 {
        let e = std::io::Error::last_os_error().raw_os_error();
        // full pipe: a wake-up is pending already; anything else (EPIPE: the presenter went)
        // drops the descriptor, retried after RETRY
        if e != Some(libc::EAGAIN) {
            b.fd = None;
            b.last_try = Some(now);
        }
    }
}

/// Ring the doorbell of `dir` (tests and readers that are not the guest).
#[cfg(test)]
fn ring_at(dir: &Path, b: &mut Bell, now: Instant) {
    b.path = Some(dir.join(NAME));
    ring_locked(b, now);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mkfifo(p: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    }

    fn read_avail(fd: &OwnedFd) -> usize {
        let mut buf = [0u8; 256];
        // SAFETY: read into a stack buffer from our own non-blocking descriptor.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        n.max(0) as usize
    }

    #[test]
    fn rings_reach_a_reader_and_absence_is_cheap() {
        let dir = std::env::temp_dir().join(format!("vmm-bell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut b = Bell {
            path: None,
            fd: None,
            last_try: None,
        };
        let t0 = Instant::now();
        // no doorbell: nothing happens, and no new open before RETRY
        ring_at(&dir, &mut b, t0);
        assert!(b.fd.is_none());
        let p = dir.join(NAME);
        mkfifo(&p);
        // a FIFO without a reader: open fails (ENXIO)
        ring_at(&dir, &mut b, t0 + RETRY);
        assert!(b.fd.is_none());
        let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: valid path; owned below.
        let r = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        assert!(r >= 0);
        // SAFETY: just opened.
        let r = unsafe { OwnedFd::from_raw_fd(r) };
        // within RETRY of the failed try: still not opened
        ring_at(&dir, &mut b, t0 + RETRY + Duration::from_millis(1));
        assert!(b.fd.is_none());
        ring_at(&dir, &mut b, t0 + RETRY * 2);
        assert!(b.fd.is_some());
        ring_at(&dir, &mut b, t0 + RETRY * 2);
        assert_eq!(read_avail(&r), 2);
        // a full pipe keeps the descriptor (EAGAIN)
        for _ in 0..100_000 {
            ring_at(&dir, &mut b, t0 + RETRY * 2);
        }
        assert!(b.fd.is_some());
        while read_avail(&r) > 0 {}
        // the reader goes: EPIPE (no SIGPIPE), descriptor dropped
        drop(r);
        ring_at(&dir, &mut b, t0 + RETRY * 3);
        assert!(b.fd.is_none());
        // a regular file in its place is never written
        std::fs::remove_file(&p).unwrap();
        std::fs::write(&p, b"").unwrap();
        ring_at(&dir, &mut b, t0 + RETRY * 5);
        assert!(b.fd.is_none());
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

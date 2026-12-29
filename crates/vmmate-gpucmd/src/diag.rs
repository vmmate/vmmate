//! One always-on diagnostic line to the process's standard error, written so that it can never
//! panic, never block and never be split by another writer.
//!
//! `eprintln!` is the wrong tool for a line that prints in release builds: it panics on every
//! write error but EBADF, and release builds abort on panic, so a log reader that has gone away
//! (EPIPE; Wine ignores SIGPIPE) aborts the process. It blocks while stderr is a full pipe (at
//! a DLL detach, with the loader lock and our session locks held), and a formatted line takes
//! several write(2) calls, so lines of different threads and processes mix.
//!
//! [`line`] formats the whole line first, ending in `\n`, and writes it with one write of at
//! most [`MAX_LINE`] bytes (PIPE_BUF on macOS: a write that size to a pipe is atomic). A longer
//! line is split into lines of at most [`MAX_LINE`] bytes, each `<head>part=<k>/<n>.<seq> <text>`
//! (part k of n, the way the stats line splits; `seq` numbers the split lines of the process, so
//! the parts of two writers on one pipe pair up by it); a message over [`MAX_TEXT`] bytes ends in
//! ` (cut)`. Results are ignored and no Rust stderr lock is taken.
//!
//! Routes ([`write`]):
//! - Unix (vmmate-display, vmmate-gpu, the GPU host): a zero-timeout `poll(2, POLLOUT, 0)`
//!   first, then one `write(2)` only if stderr is writable with no error or hangup, so a full
//!   pipe or a gone reader (Linux reports POLLERR) drops the line. POLLOUT on a pipe means at
//!   least PIPE_BUF bytes are free on macOS (a free page on Linux), so the write does not wait.
//!   Residual: another writer can fill the pipe between the poll and the write (the write then
//!   waits for the reader); a reader that closes in that gap makes the write fail with EPIPE
//!   and raise SIGPIPE, which Rust programs and Wine ignore.
//! - Windows (vmmate-d3d inside Wine): ntdll's `__wine_dbg_write`, the route Wine's own log
//!   lines take: one unix `write(2, line, len)` (dlls/ntdll/unix/debug.c), whatever the app did
//!   to its Win32 standard handles (SetStdHandle, msvcrt's `freopen`); SIGPIPE is ignored, so
//!   EPIPE and EBADF just return -1. Without that export (Windows, an older Wine), one
//!   `WriteFile` on the standard error handle, errors ignored ([`write_std_handle`]). PE code
//!   has no readiness check: Wine exposes no unix-side poll of fd 2 to PE code, and
//!   PeekNamedPipe reads only a pipe's read side. Both routes write to pipes too: in a vmmate
//!   run the Wine process's unix fd 2 is the write end of the controller's engine-log pipe
//!   (crates/vmmate/src/runtime.rs `engine_log_pipe_for`), which a pump thread drains
//!   continuously. Residual: both are blocking writes, so the line waits while stderr is a pipe
//!   whose buffer is full and whose reader is alive but not reading (64 KiB on Linux, 16 to
//!   64 KiB on macOS: the controller's pump behind a compaction or a slow disk, or a hung
//!   controller), or a console that does not drain; that wait holds whatever the caller holds
//!   (the loader lock in DllMain). A reader that is gone returns EPIPE at once.

use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};

/// The longest single write, its newline included: PIPE_BUF on macOS (512 bytes; 4096 on
/// Linux), so one write of a line to a pipe is atomic and lines of different writers never mix.
pub const MAX_LINE: usize = 512;

/// The most message bytes one [`line`] keeps (every part together); a longer message is cut
/// and ends in ` (cut)`.
pub const MAX_TEXT: usize = 4096;

/// The longest head a split line repeats; a longer head is cut to this many bytes.
const MAX_HEAD: usize = 128;

/// Room a split line keeps after its head for `part=<k>/<n>.<seq> ` (k and n at most two digits
/// each: a part holds at least half its room, and the room is at least 351 bytes).
const PART_RESERVE: usize = "part=99/99.18446744073709551615 ".len();

/// The next split line's `seq`: per process, shared by every writer of it.
static SEQ: AtomicU64 = AtomicU64::new(0);

const CUT: &[u8] = b" (cut)";

/// Formats `<head><msg>\n` and writes it to stderr in one write of at most [`MAX_LINE`]
/// bytes (split into numbered parts when longer). Never panics, never blocks on unix (the
/// module notes say what can block on Windows), ignores every error. Newlines inside `msg`
/// become spaces and trailing ones are dropped, so one call is one line (or its parts).
pub fn line(head: &str, msg: fmt::Arguments<'_>) {
    lines(head, msg, &mut |l| write(l));
}

/// Formats and splits as [`line`] does, handing each finished line (newline included, at most
/// [`MAX_LINE`] bytes) to `out`.
fn lines(head: &str, msg: fmt::Arguments<'_>, out: &mut dyn FnMut(&[u8])) {
    let head = &head.as_bytes()[..fit(head.as_bytes(), MAX_HEAD)];
    let mut text = Text {
        b: [0; MAX_TEXT],
        n: 0,
        cut: false,
    };
    let _ = fmt::write(&mut text, msg);
    let mut n = text.n;
    while n > 0 && matches!(text.b[n - 1], b'\n' | b'\r') {
        n -= 1;
    }
    for c in &mut text.b[..n] {
        if matches!(*c, b'\n' | b'\r') {
            *c = b' ';
        }
    }
    if text.cut {
        text.b[n..n + CUT.len()].copy_from_slice(CUT);
        n += CUT.len();
    }
    let msg = &text.b[..n];
    let mut buf = [0u8; MAX_LINE];
    if head.len() + msg.len() < MAX_LINE {
        let mut l = Line { b: &mut buf, n: 0 };
        l.put(head);
        l.put(msg);
        out(l.done());
        return;
    }
    let room = MAX_LINE - 1 - head.len() - PART_RESERVE;
    let parts = chunks(msg, room).count();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    for (k, c) in chunks(msg, room).enumerate() {
        let mut l = Line { b: &mut buf, n: 0 };
        l.put(head);
        l.put(b"part=");
        l.num(k as u64 + 1);
        l.put(b"/");
        l.num(parts as u64);
        l.put(b".");
        l.num(seq);
        l.put(b" ");
        l.put(c);
        out(l.done());
    }
}

/// Writes one finished line (at most [`MAX_LINE`] bytes; a longer slice is cut) to stderr in
/// one write, by the route the module notes describe, ignoring the result.
pub fn write(line: &[u8]) {
    let line = &line[..line.len().min(MAX_LINE)];
    #[cfg(unix)]
    write_fd(2, line);
    #[cfg(windows)]
    win::write(line);
    #[cfg(not(any(unix, windows)))]
    let _ = line;
}

/// The message as formatted: at most [`MAX_TEXT`] bytes, cut at a char boundary with room
/// left for [`CUT`]; nothing after the first cut is kept.
struct Text {
    b: [u8; MAX_TEXT],
    n: usize,
    cut: bool,
}

impl fmt::Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.cut {
            return Ok(());
        }
        let free = MAX_TEXT - CUT.len() - self.n;
        let take = fit(s.as_bytes(), free);
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        self.cut |= take < s.len();
        Ok(())
    }
}

/// One output line being built in a [`MAX_LINE`] buffer, the last byte kept for its newline.
struct Line<'a> {
    b: &'a mut [u8; MAX_LINE],
    n: usize,
}

impl<'a> Line<'a> {
    fn put(&mut self, s: &[u8]) {
        let take = fit(s, MAX_LINE - 1 - self.n);
        self.b[self.n..self.n + take].copy_from_slice(&s[..take]);
        self.n += take;
    }

    fn num(&mut self, v: u64) {
        let mut d = [0u8; 20];
        let mut i = d.len();
        let mut v = v;
        loop {
            i -= 1;
            d[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.put(&d[i..]);
    }

    /// The line with its newline.
    fn done(self) -> &'a [u8] {
        let Line { b, n } = self;
        b[n] = b'\n';
        &b[..=n]
    }
}

/// The longest prefix of `s` of at most `max` bytes that ends on a UTF-8 char boundary.
fn fit(s: &[u8], max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    let mut n = max;
    while n > 0 && s[n] & 0xc0 == 0x80 {
        n -= 1;
    }
    n
}

/// `msg` in pieces of at most `room` bytes, each ending after the last space inside its room
/// when that space lies in the room's second half (so `key=value` words stay whole), else at a
/// char boundary.
fn chunks(msg: &[u8], room: usize) -> impl Iterator<Item = &[u8]> {
    let mut rest = msg;
    core::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut end = fit(rest, room);
        if end < rest.len()
            && let Some(sp) = rest[..end].iter().rposition(|&c| c == b' ')
            && sp >= room / 2
        {
            end = sp + 1;
        }
        let (c, r) = rest.split_at(end.max(1));
        rest = r;
        Some(c)
    })
}

#[cfg(unix)]
mod sys {
    use core::ffi::{c_int, c_short, c_void};

    #[repr(C)]
    pub struct PollFd {
        pub fd: c_int,
        pub events: c_short,
        pub revents: c_short,
    }

    #[cfg(target_vendor = "apple")]
    pub type Nfds = core::ffi::c_uint;
    #[cfg(not(target_vendor = "apple"))]
    pub type Nfds = core::ffi::c_ulong;

    pub const POLLOUT: c_short = 0x4;
    pub const POLLERR: c_short = 0x8;
    pub const POLLHUP: c_short = 0x10;
    pub const POLLNVAL: c_short = 0x20;

    unsafe extern "C" {
        pub fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
        pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    }
}

/// The unix route on `fd`: one write only if a zero-timeout poll finds it writable with no
/// error, hangup or invalid descriptor.
#[cfg(unix)]
fn write_fd(fd: core::ffi::c_int, line: &[u8]) {
    let mut p = sys::PollFd {
        fd,
        events: sys::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid pollfd, no wait.
    let ready = unsafe { sys::poll(&mut p, 1, 0) } == 1
        && p.revents & sys::POLLOUT != 0
        && p.revents & (sys::POLLERR | sys::POLLHUP | sys::POLLNVAL) == 0;
    if ready {
        // SAFETY: `line` is valid for its length; the result is ignored on purpose.
        let _ = unsafe { sys::write(fd, line.as_ptr().cast(), line.len()) };
    }
}

/// One `WriteFile` of `line` (at most [`MAX_LINE`] bytes; a longer slice is cut) on the
/// process's standard error handle, errors ignored: the route when ntdll has no
/// `__wine_dbg_write`. Blocks while that handle is a full pipe with a live reader.
#[cfg(windows)]
pub fn write_std_handle(line: &[u8]) {
    win::write_handle(&line[..line.len().min(MAX_LINE)]);
}

#[cfg(windows)]
mod win {
    use core::ffi::c_void;
    use core::sync::atomic::{AtomicUsize, Ordering};

    type DbgWrite = unsafe extern "system" fn(*const u8, u32) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn WriteFile(
            file: *mut c_void,
            buf: *const u8,
            len: u32,
            written: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }

    const STD_ERROR_HANDLE: u32 = -12i32 as u32;

    /// `__wine_dbg_write`'s address once looked up: 0 not yet, 1 absent.
    static DBG: AtomicUsize = AtomicUsize::new(0);

    fn dbg_write() -> Option<DbgWrite> {
        let mut a = DBG.load(Ordering::Acquire);
        if a == 0 {
            // SAFETY: NUL-terminated names; ntdll stays loaded for the process's life.
            a = unsafe {
                let nt = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
                if nt.is_null() {
                    core::ptr::null_mut()
                } else {
                    GetProcAddress(nt, c"__wine_dbg_write".as_ptr().cast())
                }
            } as usize;
            a = a.max(1);
            DBG.store(a, Ordering::Release);
        }
        // SAFETY: any other value is the export's address, whose signature is
        // `int __wine_dbg_write(const char *str, unsigned int len)` (wine/debug.h, WINAPI).
        (a > 1).then(|| unsafe { core::mem::transmute::<usize, DbgWrite>(a) })
    }

    pub fn write(line: &[u8]) {
        match dbg_write() {
            // SAFETY: Wine reads `len` bytes at the pointer (at most MAX_LINE, so it fits).
            Some(f) => unsafe {
                f(line.as_ptr(), line.len() as u32);
            },
            None => write_handle(line),
        }
    }

    pub fn write_handle(line: &[u8]) {
        // SAFETY: the process's standard error handle, checked; `line` is valid for its length.
        unsafe {
            let h = GetStdHandle(STD_ERROR_HANDLE);
            if h.is_null() || h as isize == -1 {
                return;
            }
            let mut n = 0;
            WriteFile(
                h,
                line.as_ptr(),
                line.len() as u32,
                &mut n,
                core::ptr::null_mut(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;
    use std::vec::Vec;

    fn collect(head: &str, msg: fmt::Arguments<'_>) -> Vec<String> {
        let mut v = Vec::new();
        lines(head, msg, &mut |l| {
            v.push(String::from_utf8(l.to_vec()).expect("UTF-8 line"))
        });
        v
    }

    #[test]
    fn short_line_is_one_write_with_its_newline() {
        let v = collect("vmmate-d3d: ", format_args!("a {} b\n", 7));
        assert_eq!(v, ["vmmate-d3d: a 7 b\n"]);
        let v = collect("x: ", format_args!("one\ntwo\r\n\n"));
        assert_eq!(v, ["x: one two\n"]);
        let exact = "y".repeat(MAX_LINE - 1 - 3);
        assert_eq!(collect("x: ", format_args!("{exact}")).len(), 1);
        assert_eq!(collect("x: ", format_args!("{exact}z")).len(), 2);
    }

    /// A line over PIPE_BUF: numbered parts of at most MAX_LINE bytes that hold the message
    /// once, words kept whole, multi-byte chars never split; an over-long message ends cut.
    #[test]
    fn long_line_splits_into_numbered_parts() {
        let mut msg = String::new();
        for i in 0..200 {
            msg.push_str(&std::format!("key{i}=é{i} "));
        }
        let msg = msg.trim_end();
        let v = collect("vmmate-gpu: ", format_args!("{msg}"));
        let n = v.len();
        assert!(n > 1, "{n}");
        let seq_of = |l: &str| {
            let (_, rest) = l.split_once('.').expect("part=<k>/<n>.<seq>");
            rest.split_once(' ')
                .expect("seq")
                .0
                .parse::<u64>()
                .expect("seq number")
        };
        let seq = seq_of(&v[0]["vmmate-gpu: part=".len()..]);
        let mut back = String::new();
        for (k, l) in v.iter().enumerate() {
            assert!(l.len() <= MAX_LINE && l.ends_with('\n'), "{}: {l}", l.len());
            let p = std::format!("vmmate-gpu: part={}/{n}.{seq} ", k + 1);
            let body = l.strip_prefix(&p).expect("part header with the line's seq");
            assert!(!body.trim_end().contains('\n'));
            back.push_str(body.strip_suffix('\n').unwrap());
        }
        assert_eq!(back, msg);
        let again = collect("vmmate-gpu: ", format_args!("{msg}"));
        assert!(
            again
                .iter()
                .all(|l| seq_of(&l["vmmate-gpu: part=".len()..]) > seq),
            "the next split line takes a later seq: {:?}",
            again[0]
        );
        let huge = "é".repeat(MAX_TEXT);
        let v = collect("h: ", format_args!("{huge}"));
        assert!(v.iter().all(|l| l.len() <= MAX_LINE));
        assert!(v.last().unwrap().ends_with(" (cut)\n"), "{:?}", v.last());
        let long_head = "h".repeat(600);
        let v = collect(&long_head, format_args!("{msg}"));
        assert!(v.iter().all(|l| l.len() <= MAX_LINE && l.ends_with('\n')));
    }

    #[cfg(unix)]
    mod unix {
        use super::super::*;
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        unsafe extern "C" {
            fn fcntl(fd: core::ffi::c_int, cmd: core::ffi::c_int, ...) -> core::ffi::c_int;
        }
        const F_GETFL: core::ffi::c_int = 3;
        const F_SETFL: core::ffi::c_int = 4;
        #[cfg(target_vendor = "apple")]
        const O_NONBLOCK: core::ffi::c_int = 0x4;
        #[cfg(not(target_vendor = "apple"))]
        const O_NONBLOCK: core::ffi::c_int = 0o4000;

        /// A pipe whose buffer is full: written without blocking until EAGAIN, then made
        /// blocking again (the state a stalled log reader leaves stderr in).
        fn full_pipe() -> (std::io::PipeReader, std::io::PipeWriter) {
            let (r, w) = std::io::pipe().unwrap();
            let fd = w.as_raw_fd();
            // SAFETY: fcntl on our own pipe's write end.
            unsafe {
                let fl = fcntl(fd, F_GETFL);
                fcntl(fd, F_SETFL, fl | O_NONBLOCK);
                let chunk = [b'f'; 4096];
                while sys::write(fd, chunk.as_ptr().cast(), chunk.len()) > 0 {}
                let mut one = 1;
                while sys::write(fd, (&raw const one).cast(), 1) > 0 {
                    one = 1;
                }
                fcntl(fd, F_SETFL, fl);
            }
            (r, w)
        }

        #[test]
        fn full_pipe_returns_at_once() {
            let (_r, w) = full_pipe();
            let t = Instant::now();
            for _ in 0..1000 {
                write_fd(w.as_raw_fd(), b"diag: full pipe\n");
            }
            assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        }

        #[test]
        fn long_line_reaches_a_pipe_as_whole_parts() {
            let (mut r, w) = std::io::pipe().unwrap();
            let msg = "word ".repeat(300);
            lines("t: ", format_args!("{msg}"), &mut |l| {
                write_fd(w.as_raw_fd(), l)
            });
            drop(w);
            let mut got = std::string::String::new();
            r.read_to_string(&mut got).unwrap();
            let v: std::vec::Vec<&str> = got.split_inclusive('\n').collect();
            assert!(v.len() > 2, "{got}");
            let seq = v[0]
                .split_once('.')
                .and_then(|(_, r)| r.split_once(' '))
                .unwrap()
                .0;
            for (k, l) in v.iter().enumerate() {
                assert!(l.len() <= MAX_LINE, "{}", l.len());
                assert!(
                    l.starts_with(&std::format!("t: part={}/{}.{seq} ", k + 1, v.len())),
                    "{l}"
                );
            }
        }

        /// Runs this test binary's `child` test with stderr on `err`: `mode` says what
        /// it prints. Returns its exit status, failing the test after 20 s.
        fn child(mode: &str, err: Stdio) -> std::process::ExitStatus {
            let mut c = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "diag::tests::unix::child_writer",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("VMMATE_DIAG_TEST_CHILD", mode)
                .stdout(Stdio::null())
                .stderr(err)
                .spawn()
                .unwrap();
            let t = Instant::now();
            loop {
                if let Some(s) = c.try_wait().unwrap() {
                    return s;
                }
                if t.elapsed() > Duration::from_secs(20) {
                    let _ = c.kill();
                    let _ = c.wait();
                    panic!("child {mode} still running after 20 s (blocked on stderr)");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// The child side of the tests below (does nothing in a normal run).
        #[test]
        fn child_writer() {
            match std::env::var("VMMATE_DIAG_TEST_CHILD").as_deref() {
                Ok("diag") => {
                    for i in 0..2000 {
                        line(
                            "diag-test: ",
                            format_args!("line {i} {}", "x".repeat(i % 700)),
                        );
                    }
                }
                Ok("eprintln") => {
                    for i in 0..2000 {
                        std::eprintln!("diag-test: line {i}");
                    }
                }
                _ => {}
            }
        }

        /// stderr is a pipe whose reader is gone (EPIPE): the lines are dropped, the process
        /// neither panics nor dies of SIGPIPE. eprintln! on the same pipe panics (the control).
        #[test]
        fn closed_pipe_neither_panics_nor_aborts() {
            let (r, w) = std::io::pipe().unwrap();
            drop(r);
            assert!(child("diag", Stdio::from(w.try_clone().unwrap())).success());
            let control = child("eprintln", Stdio::from(w));
            assert!(
                !control.success(),
                "eprintln! on a closed pipe: {control:?}"
            );
        }

        /// stderr is a full pipe nobody reads: every line returns at once.
        #[test]
        fn full_pipe_never_blocks_the_process() {
            let (_r, w) = full_pipe();
            assert!(child("diag", Stdio::from(w)).success());
        }
    }
}

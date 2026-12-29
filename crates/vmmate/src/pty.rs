//! Pseudo-terminal for `run`: Windows gives every console program a console, even when its
//! output is redirected; Wine only creates one when stdin is a terminal. Without it, console
//! hosts that query the console (PowerShell's ConsoleHost, many .NET CLIs) crash or silently
//! do nothing (compat suite: `pwsh -Version` -> NullReferenceException in ConsoleHost.Start).
//! The child gets the pty slave as stdin/stdout, not as its controlling terminal (Wine's
//! conhost renders the console to stdout; stderr carries the engine's diagnostics to the engine
//! log); the parent pumps the master into the console log with escape sequences stripped.
//! Without a controlling terminal, nothing revokes the slave when the program exits: the pump
//! reaches end of file once every holder closed it, and `Console::finish` bounds the wait for a
//! holder that outlives the environment's stop (a Unix child such as `open`).

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::mpsc::{Receiver, channel};

use crate::error::{Error, Result};

pub struct Pty {
    master: OwnedFd,
    slave: OwnedFd,
}

impl Pty {
    /// A pty with a wide window so console programs don't wrap their output at 80 columns.
    pub fn open() -> Result<Self> {
        let (mut m, mut s) = (-1, -1);
        let mut ws = libc::winsize {
            ws_row: 25,
            ws_col: COLS as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: out-pointers are valid; name and termios may be null.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            return Err(Error::io("openpty", std::io::Error::last_os_error()));
        }
        // SAFETY: openpty returned two fresh descriptors we now own.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        for fd in [&master, &slave] {
            // SAFETY: valid fd; FD_CLOEXEC keeps them out of unrelated children.
            unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Ok(Self { master, slave })
    }

    /// The program side's descriptor, for passing to the environment host (which gives
    /// the child its own copies).
    pub fn slave_fd(&self) -> std::os::fd::RawFd {
        self.slave.as_raw_fd()
    }

    /// stdin and stdout for the child (Command dup2()s them; CLOEXEC does not apply).
    pub fn stdio(&self) -> Result<(Stdio, Stdio)> {
        let d = || {
            self.slave
                .try_clone()
                .map(Stdio::from)
                .map_err(|e| Error::io("dup pty", e))
        };
        Ok((d()?, d()?))
    }

    /// Type `input` into the console (the pty's input side) on a thread: what a person at
    /// the terminal would type. The write blocks while the program does not read; it ends
    /// with an error once every slave descriptor is closed (`Console::finish`), so the
    /// thread never outlives the run.
    ///
    /// The terminal is put into the input mode Wine's console sets when a program first
    /// reads (`server/console.c`, IOCTL_CONDRV_SETUP_INPUT: no echo, no line editing, CR
    /// kept as CR) before anything is written: typed ahead in the default canonical mode,
    /// the line discipline would echo the text into the output and turn Enter into ^J.
    pub fn feed(&self, input: Vec<u8>) -> Result<()> {
        if input.is_empty() {
            return Ok(());
        }
        // SAFETY: termios is plain data filled by tcgetattr on our own slave fd.
        unsafe {
            let fd = self.slave.as_raw_fd();
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) != 0 {
                return Err(Error::io("tcgetattr", std::io::Error::last_os_error()));
            }
            t.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::IEXTEN | libc::ISIG);
            t.c_iflag &= !(libc::BRKINT | libc::ICRNL | libc::INPCK | libc::ISTRIP | libc::IXON);
            t.c_cflag &= !(libc::CSIZE | libc::PARENB);
            t.c_cflag |= libc::CS8;
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &t) != 0 {
                return Err(Error::io("tcsetattr", std::io::Error::last_os_error()));
            }
        }
        let mut w = File::from(
            self.master
                .try_clone()
                .map_err(|e| Error::io("dup pty", e))?,
        );
        std::thread::Builder::new()
            .name("run-stdin".into())
            .spawn(move || {
                // Small chunks: a terminal in canonical mode holds at most one line of
                // MAX_INPUT bytes; the console host reads raw, so each chunk goes through.
                for chunk in input.chunks(256) {
                    if w.write_all(chunk).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| Error::io("spawn stdin writer", e))?;
        Ok(())
    }

    /// Copy everything the child writes into `log` (escape sequences stripped) on a thread.
    /// macOS discards unread pty output once the last slave descriptor closes, so the
    /// returned `Console` keeps one open until `finish`, which first waits for the pump to
    /// drain whatever the child wrote.
    pub fn pump(self, mut log: File) -> Result<Console> {
        let probe = self
            .master
            .try_clone()
            .map_err(|e| Error::io("dup pty", e))?;
        let mut master = File::from(self.master);
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut strip = AnsiStrip {
                wrap: COLS,
                ..AnsiStrip::default()
            };
            // what a program prints can hold the same tokens as its logs: masked before it is
            // written (logcap.rs; console.log is what `run` returns as output)
            let mut masker = crate::logcap::LineMasker::default();
            let mut buf = [0u8; 16 * 1024];
            // at most CONSOLE_CAP bytes reach the file, then the end in memory (host-hygiene)
            let mut capped = ConsoleCap::default();
            loop {
                let mut write = |l: &[u8]| capped.write(&mut log, l);
                // poll, not FIONREAD: on macOS FIONREAD on a master counts the input queue
                let mut p = libc::pollfd {
                    fd: master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd.
                match unsafe { libc::poll(&mut p, 1, 75) } {
                    0 => {
                        // quiet: a prompt without its line end is written now (a trailing
                        // token run on the next quiet turn)
                        masker.quiet(&mut write);
                        continue;
                    }
                    r if r < 0
                        && std::io::Error::last_os_error().kind()
                            == std::io::ErrorKind::Interrupted =>
                    {
                        continue;
                    }
                    _ => {}
                }
                // EIO (macOS) or 0 once the last slave fd closes.
                match master.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        masker.push(&strip.feed(&buf[..n]));
                        masker.take(&mut write);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            masker.finish(&mut |l| capped.write(&mut log, l));
            capped.finish(&mut log);
            let _ = tx.send(());
        });
        Ok(Console {
            done: rx,
            slave: self.slave,
            probe,
        })
    }
}

/// Bytes of a program's console output written to console.log before the rest is held back
/// (a program printing in a loop wrote it without bound).
const CONSOLE_CAP: u64 = 16 << 20;
/// The end of the output kept after the cap and appended at the end of the run.
const CONSOLE_TAIL: usize = 256 * 1024;

/// console.log's cap: the first CONSOLE_CAP bytes, then a marker and the last CONSOLE_TAIL.
#[derive(Default)]
struct ConsoleCap {
    written: u64,
    held: std::collections::VecDeque<u8>,
    left_out: u64,
}

impl ConsoleCap {
    fn write(&mut self, log: &mut File, l: &[u8]) {
        let room = CONSOLE_CAP.saturating_sub(self.written).min(l.len() as u64) as usize;
        if room > 0 {
            let _ = log.write_all(&l[..room]);
            self.written += room as u64;
        }
        for &b in &l[room..] {
            if self.held.len() == CONSOLE_TAIL {
                self.held.pop_front();
                self.left_out += 1;
            }
            self.held.push_back(b);
        }
    }

    fn finish(&mut self, log: &mut File) {
        if self.held.is_empty() {
            return;
        }
        let note = format!(
            "\n[vmmate: console output over its {} MiB cap: {} bytes left out here; the end follows]\n",
            CONSOLE_CAP >> 20,
            self.left_out
        );
        let _ = log.write_all(note.as_bytes());
        let (a, b) = self.held.as_slices();
        let _ = log.write_all(a);
        let _ = log.write_all(b);
    }
}

/// The pty's width (`Pty::open`): wide, so the console host rarely wraps a row (its screen
/// buffer is width x 25 cells), and a wrap it does make is joined again (`AnsiStrip::wrap`).
const COLS: usize = 1000;

/// The parent's hold on a run's console; see `Pty::pump`.
pub struct Console {
    done: Receiver<()>,
    slave: OwnedFd,
    probe: OwnedFd,
}

impl Console {
    /// Call once every engine process is gone: waits (up to `limit`) until no unread
    /// output is queued, releases the console, and waits for the pump to finish.
    pub fn finish(self, limit: std::time::Duration) {
        let deadline = std::time::Instant::now() + limit;
        // typed-ahead input nobody read is of no use now
        // SAFETY: plain call on our slave descriptor.
        unsafe { libc::tcflush(self.slave.as_raw_fd(), libc::TCIFLUSH) };
        loop {
            // unread output (poll: FIONREAD on a macOS master counts the input queue)
            let mut p = libc::pollfd {
                fd: self.probe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let pending = unsafe { libc::poll(&mut p, 1, 0) } > 0;
            if !pending || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        drop(self.slave);
        // the pump writes its last (held) bytes once it sees the end: give it that time
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let _ = self
            .done
            .recv_timeout(left.max(std::time::Duration::from_millis(500)));
    }
}

/// Longest `stdin` a `run` accepts (it is typed into the console, not streamed).
pub const STDIN_CAP: usize = 64 * 1024;

/// What `run`'s `stdin` becomes on the console: line ends as the Enter key (CR, what a
/// terminal sends; a bare LF would be Ctrl+J), then, with `eof`, Ctrl+Z + Enter, which a
/// Windows console read takes as end of input.
pub fn console_input(text: &str, eof: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 2);
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\r' if b.get(i + 1) == Some(&b'\n') => {
                out.push(b'\r');
                i += 1;
            }
            b'\n' => out.push(b'\r'),
            c => out.push(c),
        }
        i += 1;
    }
    if eof {
        out.extend_from_slice(b"\x1a\r");
    }
    out
}

/// Removes CSI (`ESC [ ... final`), OSC (`ESC ] ... BEL | ESC \`), other two-byte escapes
/// and carriage returns. Stateful across chunk boundaries.
#[derive(Default)]
pub struct AnsiStrip {
    state: u8, // 0 text, 1 after ESC, 2 in CSI, 3 in OSC, 4 ESC inside OSC
    /// First numeric CSI parameter (`None` = absent), for cursor-forward.
    param: Option<u16>,
    /// Past the first CSI parameter (a ';' or other non-digit was seen).
    param_done: bool,
    /// The second numeric CSI parameter (a cursor position's column).
    param2: Option<u16>,
    /// Which parameter is being read (0 first, 1 second, 2 later ones).
    param_index: u8,
    /// Join soft wraps: a line break that ends a row of this many columns (0: never).
    pub wrap: usize,
    /// The cursor's column as the console host moves it.
    col: usize,
    /// A row was filled to `wrap` columns and no other row was reached since: the next line
    /// break is the console host's soft wrap ("\r\n", possibly after cursor moves within the
    /// row such as "\r" + CSI 999 C when a write ended at the row's end).
    wrapped: bool,
}

/// Cap for one cursor-forward expansion: console output is untrusted.
const MAX_FORWARD: u16 = 256;

impl AnsiStrip {
    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            self.state = match (self.state, b) {
                (0, 0x1b) => 1,
                (0, b'\r') => {
                    self.col = 0;
                    0
                }
                (0, b'\n') => {
                    // Wine's console host ends a row that fills the width with "\r\n" (a
                    // soft wrap): dropped, so a long printed line stays one line (and a token
                    // in it is never split for masking). A real line end of exactly the
                    // width looks the same; the wide pty makes that rare.
                    self.col = 0;
                    if !self.wrapped {
                        out.push(b);
                    }
                    self.wrapped = false;
                    0
                }
                (0, 0x08) => {
                    self.col = self.col.saturating_sub(1);
                    out.push(b);
                    0
                }
                (0, _) => {
                    if b & 0xC0 != 0x80 {
                        // one column per character (not per UTF-8 continuation byte); text
                        // after a full row without a line break: not a soft wrap
                        self.wrapped = false;
                        self.col += 1;
                        if self.wrap > 0 && self.col == self.wrap {
                            self.wrapped = true;
                        }
                    }
                    out.push(b);
                    0
                }
                (1, b'[') => {
                    self.param = None;
                    self.param_done = false;
                    self.param2 = None;
                    self.param_index = 0;
                    2
                }
                (1, b']') => 3,
                (1, _) => 0,
                // Wine's console renders runs of spaces as "cursor forward" (CSI n C):
                // keep them as spaces so "git version 2.56" stays readable.
                (2, b'C') => {
                    let n = usize::from(self.param.unwrap_or(1).max(1));
                    // after a full row it repositions over text already written: no spaces
                    if !self.wrapped {
                        let shown = n.min(usize::from(MAX_FORWARD));
                        out.extend(std::iter::repeat_n(b' ', shown));
                    }
                    // capped at the row: a program's own CSI 2000 C (conhost passes it through) must
                    // not make the next character look like a full row
                    self.col =
                        (self.col + n).min(if self.wrap > 0 { self.wrap } else { usize::MAX });
                    0
                }
                (2, b'A') => {
                    // another row
                    self.wrapped = false;
                    0
                }
                (2, b'D') => {
                    let n = self.param.unwrap_or(1).max(1);
                    self.col = self.col.saturating_sub(n as usize);
                    0
                }
                (2, b'H' | b'f') => {
                    self.col = usize::from(self.param2.unwrap_or(1).max(1)) - 1;
                    self.wrapped = false;
                    0
                }
                (2, b'G') => {
                    self.col = usize::from(self.param.unwrap_or(1).max(1)) - 1;
                    0
                }
                (2, 0x40..=0x7e) => 0,
                (2, b'0'..=b'9') if self.param_index < 2 => {
                    let d = u16::from(b - b'0');
                    let p = if self.param_index == 0 {
                        &mut self.param
                    } else {
                        &mut self.param2
                    };
                    if self.param_index == 1 || !self.param_done {
                        *p = Some(p.unwrap_or(0).saturating_mul(10).saturating_add(d));
                    }
                    2
                }
                (2, b';') => {
                    self.param_done = true;
                    self.param_index = self.param_index.saturating_add(1);
                    2
                }
                (2, _) => {
                    // a private marker: no parameters that count
                    self.param_done = true;
                    self.param_index = 2;
                    2
                }
                (3, 0x07) => 0,
                (3, 0x1b) => 4,
                (3, _) => 3,
                (4, b'\\') => 0,
                (4, _) => 3,
                _ => 0,
            };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_log_is_capped_and_keeps_its_end() {
        let p = std::env::temp_dir().join(format!("vmm-concap-{}", std::process::id()));
        let mut f = File::create(&p).unwrap();
        let mut c = ConsoleCap::default();
        let line = [b'x'; 1023]
            .iter()
            .copied()
            .chain(*b"\n")
            .collect::<Vec<u8>>();
        for _ in 0..(CONSOLE_CAP as usize / 1024 + 1024) {
            c.write(&mut f, &line);
        }
        c.write(&mut f, b"THE END\n");
        c.finish(&mut f);
        drop(f);
        let len = std::fs::metadata(&p).unwrap().len();
        assert!(len <= CONSOLE_CAP + CONSOLE_TAIL as u64 + 200, "{len}");
        let b = std::fs::read(&p).unwrap();
        assert!(b.ends_with(b"xx\nTHE END\n"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn strips_csi_osc_and_cr() {
        let mut s = AnsiStrip::default();
        let got = s.feed(b"\x1b]0;Administrator: pwsh\x07\x1b[?25lvmmate-ok \x1b[32m42\x1b[0m\r\n");
        assert_eq!(got, b"vmmate-ok 42\n");
    }

    #[test]
    fn soft_wraps_are_joined_and_redraws_do_not_count() {
        let mut s = AnsiStrip {
            wrap: 10,
            ..AnsiStrip::default()
        };
        // a 25-character line the console host wrapped at 10 columns
        assert_eq!(
            s.feed(b"0123456789\r\nabcdefghij\r\nXYZ\r\nnext\r\n"),
            b"0123456789abcdefghijXYZ\nnext\n"
        );
        // a progress counter redrawn with \r, cursor-left and an absolute column: the real
        // line end after it is kept
        let mut s = AnsiStrip {
            wrap: 10,
            ..AnsiStrip::default()
        };
        let mut input = Vec::new();
        for i in 0..20 {
            input.extend_from_slice(format!("\r{i:3}%").as_bytes());
        }
        input.extend_from_slice(b"\x1b[4Ddone\x1b[1;3Hx\r\nnext line\r\n");
        let out = String::from_utf8(s.feed(&input)).unwrap();
        assert!(out.ends_with("\nnext line\n"), "{out:?}");
        // a write that ended exactly at the row's end: conhost puts its cursor back with "\r"
        // and CSI 9 C (cursor-show/hide around it), then breaks the row on the next write
        let mut s = AnsiStrip {
            wrap: 10,
            ..AnsiStrip::default()
        };
        assert_eq!(
            s.feed(b"0123456789\r\x1b[9C\x1b[?25h\x1b[?25l\r\nabc\r\n"),
            b"0123456789abc\n"
        );
    }

    #[test]
    fn cursor_forward_becomes_spaces() {
        let mut s = AnsiStrip::default();
        let got = s.feed(b"git\x1b[1Cversion\x1b[C2.56\x1b[3C!\x1b[99999Cx");
        let mut want = b"git version 2.56   !".to_vec();
        want.extend(std::iter::repeat_n(b' ', MAX_FORWARD as usize));
        want.push(b'x');
        assert_eq!(got, want);
        // split across chunks, and other CSI finals still vanish
        let mut s = AnsiStrip::default();
        let mut got = s.feed(b"a\x1b[1");
        got.extend(s.feed(b"2Cb\x1b[12mc"));
        assert_eq!(got, b"a            bc");
        // only the first parameter is the count
        let mut s = AnsiStrip::default();
        assert_eq!(s.feed(b"x\x1b[2;9Cy"), b"x  y");
    }

    #[test]
    fn state_survives_chunk_boundaries() {
        let mut s = AnsiStrip::default();
        let mut got = s.feed(b"a\x1b[3");
        got.extend(s.feed(b"1mb\x1b]0;ti"));
        got.extend(s.feed(b"tle\x1b\\c"));
        assert_eq!(got, b"abc");
    }

    #[test]
    fn stdin_line_ends_become_enter_and_eof_is_ctrl_z() {
        assert_eq!(console_input("y\n", false), b"y\r");
        assert_eq!(console_input("a\r\nb\nc\r", true), b"a\rb\rc\r\x1a\r");
        assert_eq!(console_input("", true), b"\x1a\r");
        assert_eq!(console_input("é", false), "é".as_bytes());
    }

    #[test]
    fn fed_input_reaches_the_program_side() {
        let p = Pty::open().unwrap();
        // More than one canonical line (MAX_INPUT), with CRs and a Ctrl+Z.
        let input = console_input(&"x".repeat(3000), true);
        p.feed(input.clone()).unwrap();
        let mut r = File::from(p.slave.try_clone().unwrap());
        let mut got = vec![0u8; input.len()];
        r.read_exact(&mut got).unwrap();
        assert_eq!(got, input, "bytes arrive unchanged (CR stays CR)");
        // Nothing was echoed back towards the output side.
        let mut queued: libc::c_int = 0;
        // SAFETY: FIONREAD writes one c_int on a valid fd.
        unsafe { libc::ioctl(p.master.as_raw_fd(), libc::FIONREAD, &mut queued) };
        assert_eq!(queued, 0);
    }

    #[test]
    fn pty_round_trip() {
        let p = Pty::open().unwrap();
        drop(p.stdio().unwrap());
        let tmp = std::env::temp_dir().join(format!("vmmate-pty-{}", std::process::id()));
        let log = File::create(&tmp).unwrap();
        let mut w = File::from(p.slave.try_clone().unwrap());
        let console = p.pump(log).unwrap();
        w.write_all(b"\x1b[1mhello\x1b[0m\r\n").unwrap();
        drop(w); // the child exits right after its last write
        console.finish(std::time::Duration::from_secs(5));
        let text = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(text, "hello\n");
    }
}

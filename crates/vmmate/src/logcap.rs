//! Run logs through the controller: engine processes write their stderr
//! (Wine's channels, MoltenVK, the loader) and a `run` program its own stderr into pipes the
//! controller drains here, instead of into files they hold themselves. A Steam Spacewar run's
//! engine.log reached 12.9 GB in 30 minutes (2026-10-20), and `status` read all of it per call.
//!
//! - **Masking, before anything is written**: SteamIDs (SteamID64 `7656119…` 17 digits, `[U:1:n]`,
//!   `STEAM_x:y:n`) and JSON Web Tokens (Steam's refresh and access tokens are JWTs: three
//!   base64url segments, the first starting `ey`) become `<steamid>` / `<jwt>` (`mask`). Of a link
//!   macOS did not open, its error line keeps only the scheme and the site (`refused_link`).
//! - **The engine log is capped** (`CappedLog`, default 64 MiB, `VMMATE_RUN_LOG_CAP_MB`): the
//!   first half is kept as written (the start-up, where missing DLLs show), then one marker line
//!   counting what was left out, then the most recent lines (a crash's last lines). The file
//!   stays at or under the cap (a line written in pieces of at most 64 KiB); every cut is at a
//!   line end, so the file stays valid text.
//! - **A program's stderr** (`StderrLog`): at most 8 MiB in the file, the last 64 KiB in memory.
//! - **Disk writes are bounded too** (host-hygiene lane): a Steam run
//!   wrote 0.28 GB of engine.log per 2 minutes through the cap (every compaction rewrote the
//!   tail). Once the head is full, the tail is kept in memory and written at most every
//!   `VMMATE_RUN_LOG_PERSIST_S` (default 60 s; 0: every batch, as before) and whenever a reader
//!   drains the pump; what overflows the tail in between never reaches the disk. A line seen more
//!   than `VMMATE_RUN_LOG_REPEATS` times in tail mode (default 50; 0: off; digit runs and 0x
//!   numbers aside, so a frame counter or a pointer does not make a line new) is counted, not
//!   written; one note line says how many were left out. The head keeps every line; executor
//!   profile lines (`winemagic gpu ...`, ` profile `) and Wine trace lines are never left out,
//!   and a run whose `WINEDEBUG` turns on trace channels keeps every line (hygiene-3 review).
//!   At most about one tail (8 MiB) a minute reaches the disk.
//!
//! A pump writes once per batch (a writer blocks only while a compaction copies the tail, at
//! most cap/8 bytes, or the disk is slow; the stderr log reads and drops its excess), never
//! waits for a pipe's end it does not need (a wineserver started by a run holds the write end
//! as long as it lives), and notices `stop` on every turn.

use std::borrow::Cow;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Default cap of a run's engine.log.
pub const ENGINE_LOG_CAP: u64 = 64 << 20;
/// A line longer than this is written in pieces (each masked on its own).
const LINE_MAX: usize = 64 * 1024;

/// The engine log cap for this controller (`VMMATE_RUN_LOG_CAP_MB`, 4..4096, else 64 MiB).
pub fn engine_log_cap() -> u64 {
    std::env::var("VMMATE_RUN_LOG_CAP_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|m| (4..=4096).contains(m))
        .map_or(ENGINE_LOG_CAP, |m| m << 20)
}

fn b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// The length of an escape at `i` that separates tokens like a delimiter: `%XX` (URL) or
/// `\uXXXX` (JSON).
fn escape_at(s: &[u8], i: usize) -> usize {
    let hex = |o: usize, n: usize| {
        s.get(o..o + n)
            .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit))
    };
    match s.get(i) {
        Some(b'%') if hex(i + 1, 2) => 3,
        Some(b'\\') if s.get(i + 1) == Some(&b'u') && hex(i + 2, 4) => 6,
        _ => 0,
    }
}

/// A JWT starting at `i` (`ey…` . segment . segment): its length. The caller checks the left
/// boundary (start, a non-base64url byte, or an escape).
fn jwt_at(s: &[u8], i: usize) -> Option<usize> {
    if !s[i..].starts_with(b"ey") {
        return None;
    }
    let seg = |from: usize| s[from..].iter().take_while(|&&b| b64url(b)).count();
    let a = seg(i);
    if a < 10 || s.get(i + a) != Some(&b'.') {
        return None;
    }
    let b = seg(i + a + 1);
    if b < 10 || s.get(i + a + 1 + b) != Some(&b'.') {
        return None;
    }
    let c = seg(i + a + b + 2);
    Some(a + b + c + 2)
}

/// `ch` (':', '[' or ']') at `i`, plain or URL-encoded: its length.
fn sep_at(s: &[u8], i: usize, ch: u8) -> Option<usize> {
    if s.get(i) == Some(&ch) {
        return Some(1);
    }
    let code: &[u8] = match ch {
        b':' => b"%3a",
        b'[' => b"%5b",
        b']' => b"%5d",
        _ => return None,
    };
    s.get(i..i + 3)
        .filter(|w| w.eq_ignore_ascii_case(code))
        .map(|_| 3)
}

fn digits_at(s: &[u8], i: usize) -> usize {
    s.get(i..)
        .map_or(0, |r| r.iter().take_while(|b| b.is_ascii_digit()).count())
}

/// A SteamID3 `[U:1:n]` at `i` (separators plain or URL-encoded): its length, and whether it
/// was all plain.
fn steam3_at(s: &[u8], i: usize) -> Option<(usize, bool)> {
    let a = sep_at(s, i, b'[')?;
    let mut j = i + a;
    if s.get(j) != Some(&b'U') {
        return None;
    }
    j += 1;
    let b = sep_at(s, j, b':')?;
    j += b;
    let u = digits_at(s, j);
    if u == 0 {
        return None;
    }
    j += u;
    let c = sep_at(s, j, b':')?;
    j += c;
    let d = digits_at(s, j);
    if d == 0 {
        return None;
    }
    j += d;
    let e = sep_at(s, j, b']')?;
    j += e;
    Some((j - i, a + b + c + e == 4))
}

/// A legacy SteamID `STEAM_x:y:n` at `i` (colons plain or URL-encoded): its length.
fn legacy_at(s: &[u8], i: usize) -> Option<usize> {
    if !s.get(i..)?.starts_with(b"STEAM_") {
        return None;
    }
    let mut j = i + 6;
    if digits_at(s, j) != 1 {
        return None;
    }
    j += 1;
    j += sep_at(s, j, b':')?;
    if digits_at(s, j) != 1 {
        return None;
    }
    j += 1;
    j += sep_at(s, j, b':')?;
    let d = digits_at(s, j);
    (d > 0).then_some(j + d - i)
}

/// How macOS begins its line about a link it did not open, and what comes before the address.
const LINK_LINE: &[u8] = b"_LSOpenURLs";
const LINK_AT: &[u8] = b" for the URL ";

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// macOS's line about a link it did not open, with the address (it can hold a sign-in code) cut
/// to its scheme, and for a web address its site: the end of the line goes. None for any other
/// line.
fn refused_link(line: &[u8]) -> Option<Vec<u8>> {
    let mark = find(line, LINK_LINE)?;
    let at = mark + find(&line[mark..], LINK_AT)? + LINK_AT.len();
    let (addr, end) = match line[at..].strip_suffix(b"\n") {
        Some(a) => (a, &b"\n"[..]),
        None => (&line[at..], &b""[..]),
    };
    let mut out = line[..at].to_vec();
    let scheme = addr.iter().position(|&b| b == b':').filter(|&n| {
        n > 0
            && addr[..n]
                .iter()
                .all(|&b| b64url(b) || b == b'+' || b == b'.')
    });
    if let Some(n) = scheme {
        out.extend_from_slice(&addr[..=n]);
        let web =
            addr[..n].eq_ignore_ascii_case(b"http") || addr[..n].eq_ignore_ascii_case(b"https");
        if let Some(rest) = addr[n + 1..].strip_prefix(b"//").filter(|_| web) {
            let site = rest
                .iter()
                .position(|b| matches!(b, b'/' | b'?' | b'#' | b'\\' | b' '))
                .map_or(rest, |i| &rest[..i]);
            // a name and password before the site go too
            let site = site.rsplit(|&b| b == b'@').next().unwrap_or_default();
            out.extend_from_slice(b"//");
            out.extend_from_slice(site);
            out.push(b'/');
        }
    }
    out.extend_from_slice(b"<address>");
    out.extend_from_slice(end);
    Some(out)
}

/// `line` with SteamIDs and JWTs replaced, and the address of a link macOS did not open cut
/// (borrowed when there is none).
pub fn mask(line: &[u8]) -> Cow<'_, [u8]> {
    match refused_link(line) {
        Some(cut) => Cow::Owned(mask_tokens(&cut).into_owned()),
        None => mask_tokens(line),
    }
}

fn mask_tokens(line: &[u8]) -> Cow<'_, [u8]> {
    let lower_has = |n: &[u8]| line.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    if !(contains(line, b"7656119")
        || contains(line, b"ey")
        || contains(line, b"[U:")
        || lower_has(b"%5bU")
        || lower_has(b"[U%3a")
        || contains(line, b"STEAM_"))
    {
        return Cow::Borrowed(line);
    }
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    let mut changed = false;
    // the previous byte was a separator for a JWT / for a number (or there was none)
    let (mut word_start, mut number_start) = (true, true);
    while i < line.len() {
        let rest = &line[i..];
        // before the escapes: `%5B` opens an encoded SteamID3
        let e = if steam3_at(line, i).is_some() {
            0
        } else {
            escape_at(line, i)
        };
        if e > 0 {
            // `%22`, `%3D`, `"`: a delimiter, whatever its hex digits look like
            out.extend_from_slice(&rest[..e]);
            i += e;
            (word_start, number_start) = (true, true);
            continue;
        }
        let (ws, ns) = (word_start, number_start);
        word_start = !b64url(line[i]);
        number_start = !line[i].is_ascii_digit();
        if line[i].is_ascii_digit() && ns {
            let n = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            if n == 17 && rest.starts_with(b"7656119") {
                out.extend_from_slice(b"<steamid>");
                changed = true;
            } else {
                out.extend_from_slice(&rest[..n]);
            }
            i += n;
            (word_start, number_start) = (false, false);
            continue;
        }
        if let Some((n, plain)) = steam3_at(line, i) {
            // [U:1:12345] (SteamID3), also URL-encoded (%5BU%3A1%3A12345%5D)
            out.extend_from_slice(if plain {
                b"[U:<steamid>]"
            } else {
                b"<steamid>"
            });
            i += n;
            changed = true;
            (word_start, number_start) = (true, true);
            continue;
        }
        if let Some(n) = legacy_at(line, i) {
            // STEAM_0:1:12345 (legacy SteamID), also with %3A for the colons
            out.extend_from_slice(b"STEAM_<steamid>");
            i += n;
            changed = true;
            (word_start, number_start) = (false, false);
            continue;
        }
        if ws && let Some(n) = jwt_at(line, i) {
            out.extend_from_slice(b"<jwt>");
            i += n;
            changed = true;
            (word_start, number_start) = (false, false);
            continue;
        }
        out.push(line[i]);
        i += 1;
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(line)
    }
}

/// A byte that can be part of a masked token or of the escape before one: a cut never falls
/// between two of them.
fn token_byte(b: u8) -> bool {
    b64url(b) || matches!(b, b'.' | b':' | b'[' | b']' | b'%' | b'\\')
}

/// How far back from a forced cut a piece looks for a place between tokens.
const OVERLAP: usize = 8 * 1024;

/// Where to end a piece of `p` (a forced cut of an over-long line): just after the last byte
/// within OVERLAP of its end that is no token byte; else just before the last `%`, `\` or `[`
/// there (no token contains one, and the next piece then starts with the escape or bracket
/// that opens one: an URL- or JSON-encoded body is one long run of token bytes); all of it
/// only when there is neither.
fn safe_cut(p: &[u8]) -> usize {
    let from = p.len().saturating_sub(OVERLAP);
    let w = &p[from..];
    if let Some(i) = w.iter().rposition(|&b| !token_byte(b)) {
        return from + i + 1;
    }
    // an encoded SteamID3 or legacy id has `%3A`s inside: if one may be open near the end,
    // cut before its opener (`[`, `%5B`, `STEAM_`), the longest such id being under 48 bytes
    let near = w.len().saturating_sub(48);
    let opener = (near..w.len()).rev().find(|&i| {
        let r = &w[i..];
        r.starts_with(b"[")
            || r.get(..3).is_some_and(|x| x.eq_ignore_ascii_case(b"%5b"))
            // what follows it to the cut must look like the start of a legacy id (digits and
            // colons, plain or %3A): "STEAM_" can also occur inside a JWT's base64
            || (r.starts_with(b"STEAM_")
                // a word of its own (or after an escape): not inside a JWT's base64
                && (i == 0 || !b64url(w[i - 1]) || (i >= 3 && escape_at(w, i - 3) == 3)
                    || (i >= 6 && escape_at(w, i - 6) == 6))
                && r[6..]
                    .iter()
                    .all(|&b| b.is_ascii_digit() || matches!(b, b':' | b'%' | b'A' | b'a')))
    });
    if let Some(i) = opener
        && from + i > 0
    {
        return from + i;
    }
    match w.iter().rposition(|&b| matches!(b, b'%' | b'\\' | b'[')) {
        Some(i) if from + i > 0 => from + i,
        _ => p.len(),
    }
}

/// A byte stream turned into masked pieces: whole lines; an over-long line in pieces cut only
/// between tokens; on a quiet stream, a partial line, except a trailing run of token bytes,
/// which waits one more quiet turn for its writer's next bytes (masking never sees half a
/// token unless the writer stops in the middle of one). macOS's line about a link it did not open
/// waits for its end, and the rest of one that had to be cut is left out.
#[derive(Default)]
pub struct LineMasker {
    pending: Vec<u8>,
    held: bool,
    /// The rest of the current line belongs to an address: left out up to its end.
    skip: bool,
}

impl LineMasker {
    pub fn push(&mut self, b: &[u8]) {
        if !b.is_empty() {
            self.pending.extend_from_slice(b);
            self.held = false;
        }
    }

    /// Complete lines and pieces of over-long ones.
    pub fn take(&mut self, out: &mut dyn FnMut(&[u8])) {
        let mut start = 0;
        if self.skip {
            let Some(nl) = self.pending.iter().position(|&b| b == b'\n') else {
                self.pending.clear();
                return;
            };
            out(b"\n");
            start = nl + 1;
            self.skip = false;
        }
        while let Some(nl) = self.pending[start..].iter().position(|&b| b == b'\n') {
            let end = start + nl + 1;
            out(&mask(&self.pending[start..end]));
            start = end;
        }
        while self.pending.len() - start >= LINE_MAX {
            if contains(&self.pending[start..], LINK_LINE) {
                out(&mask(&self.pending[start..]));
                start = self.pending.len();
                self.skip = true;
                break;
            }
            let end = start + safe_cut(&self.pending[start..start + LINE_MAX]);
            out(&mask(&self.pending[start..end]));
            start = end;
        }
        self.pending.drain(..start);
    }

    /// The stream is quiet: the partial line goes, but a trailing token run only on the
    /// second quiet turn in a row.
    pub fn quiet(&mut self, out: &mut dyn FnMut(&[u8])) {
        self.take(out);
        if self.pending.is_empty() {
            return;
        }
        if self.held {
            self.finish(out);
            return;
        }
        let cut = if contains(&self.pending, LINK_LINE) {
            0
        } else {
            self.pending
                .iter()
                .rposition(|&b| !token_byte(b))
                .map_or(0, |i| i + 1)
        };
        if cut > 0 {
            out(&mask(&self.pending[..cut]));
            self.pending.drain(..cut);
        }
        self.held = !self.pending.is_empty();
    }

    /// The end: everything goes.
    pub fn finish(&mut self, out: &mut dyn FnMut(&[u8])) {
        self.take(out);
        if !self.pending.is_empty() {
            out(&mask(&self.pending));
            self.skip = contains(&self.pending, LINK_LINE);
            self.pending.clear();
        }
        self.held = false;
    }

    /// Bytes waiting.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

/// Where a pump's lines go.
pub trait LineSink: Send + 'static {
    /// One line, with its `\n` when it had one (already masked).
    fn line(&mut self, line: &[u8]);
    /// The end of a batch: write what is buffered (a sink may hold some back, see `sync`).
    fn flush(&mut self) {}
    /// A reader waits (a drain, the pipe's end): write everything now.
    fn sync(&mut self) {
        self.flush();
    }
}

/// A pipe for engine or program output: the write end (for the spawn) and the read end.
pub fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    // SAFETY: fds is a valid out-array of two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(Error::io("pipe", std::io::Error::last_os_error()));
    }
    // SAFETY: both are fresh descriptors of ours, owned at once.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&r, &w] {
        // SAFETY: flag changes on our own descriptors (confined spawns get only what they are
        // given under CLOEXEC_DEFAULT; this keeps every other child from holding the pipe).
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: as above.
    unsafe { libc::fcntl(r.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
    Ok((w, r))
}

struct Shared {
    stop: AtomicBool,
    /// Bumped each time the pump finds the pipe empty with every line handed to the sink.
    settled: AtomicU64,
    ended: AtomicBool,
    /// A drain wants everything written now (held token runs included).
    flush: AtomicBool,
}

/// A thread draining a pipe into a `LineSink`, line by line, masked.
pub struct Pump<S: LineSink> {
    sink: Arc<Mutex<S>>,
    shared: Arc<Shared>,
    done: Mutex<Receiver<()>>,
}

fn lk<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<S: LineSink> Pump<S> {
    pub fn start(read: OwnedFd, sink: S, name: &str) -> Result<Self> {
        let sink = Arc::new(Mutex::new(sink));
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            settled: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            flush: AtomicBool::new(false),
        });
        let (tx, done) = channel();
        let (s2, sh2) = (sink.clone(), shared.clone());
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                pump_loop(File::from(read), &s2, &sh2);
                sh2.ended.store(true, Ordering::SeqCst);
                let _ = tx.send(());
            })
            .map_err(|e| Error::io("log pump thread", e))?;
        Ok(Self {
            sink,
            shared,
            done: Mutex::new(done),
        })
    }

    /// Wait (up to `limit`) until everything written to the pipe before this call has reached
    /// the sink, or the pipe has ended. True when it has.
    pub fn drain(&self, limit: Duration) -> bool {
        let start = self.shared.settled.load(Ordering::SeqCst);
        self.shared.flush.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + limit;
        loop {
            if self.shared.ended.load(Ordering::SeqCst)
                || self.shared.settled.load(Ordering::SeqCst) >= start + 2
            {
                self.shared.flush.store(false, Ordering::SeqCst);
                return true;
            }
            if Instant::now() >= deadline {
                self.shared.flush.store(false, Ordering::SeqCst);
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Drain (up to `limit`), then stop: the read end closes, later writes fail (EPIPE; Wine
    /// ignores SIGPIPE).
    pub fn stop(&self, limit: Duration) {
        self.drain(limit);
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = lk(&self.done).recv_timeout(Duration::from_millis(500));
    }

    /// Run `f` on the sink (e.g. to append what another source logged for the run).
    pub fn with_sink<T>(&self, f: impl FnOnce(&mut S) -> T) -> T {
        f(&mut lk(&self.sink))
    }
}

/// The run (or launch, or session) the pump belongs to is over: its thread reads what is
/// queued and ends, so a guest process left running (in a warm or joined session) cannot keep
/// writing into a finished run's log.
impl<S: LineSink> Drop for Pump<S> {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

fn pump_loop<S: LineSink>(mut pipe: File, sink: &Mutex<S>, shared: &Shared) {
    let mut buf = vec![0u8; 64 * 1024];
    let mut pending = LineMasker::default();
    // reads after `stop`: bounded, so a writer that never pauses cannot hold the pump
    let mut after_stop = 0u32;
    // a drain asked for a flush: the next quiet turn arms it, the one after flushes
    let mut flush_armed = false;
    // how: 0 lines so far, 1 a quiet pipe, 2 everything
    let emit = |pending: &mut LineMasker, how: u8| {
        let mut s = lk(sink);
        {
            let mut out = |l: &[u8]| s.line(l);
            match how {
                0 => pending.take(&mut out),
                1 => pending.quiet(&mut out),
                _ => pending.finish(&mut out),
            }
        }
        if how == 2 {
            s.sync();
        } else {
            s.flush();
        }
    };
    loop {
        let stopping = shared.stop.load(Ordering::SeqCst);
        let mut p = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut p, 1, if stopping { 0 } else { 50 }) };
        if ready == 0 {
            // quiet: what is pending is complete as far as anyone can tell
            // a drain waiting: what is held goes on this turn if it was already held on the
            // last one (one quiet turn of grace for a token's writer; a stream that keeps adding
            // token bytes would otherwise never settle)
            let mut flush = false;
            if shared.flush.load(Ordering::SeqCst) {
                if flush_armed {
                    flush = true;
                    flush_armed = false;
                    shared.flush.store(false, Ordering::SeqCst);
                } else {
                    flush_armed = true;
                }
            } else {
                // the drain that asked is over: the next one gets its own turn of grace
                flush_armed = false;
            }
            emit(&mut pending, if stopping || flush { 2 } else { 1 });
            // settled only with nothing held back: a drain then sees every byte in the sink
            if pending.pending() == 0 {
                shared.settled.fetch_add(1, Ordering::SeqCst);
            }
            if stopping {
                return;
            }
            continue;
        }
        match pipe.read(&mut buf) {
            Ok(0) => {
                emit(&mut pending, 2);
                return;
            }
            Ok(n) => {
                pending.push(&buf[..n]);
                emit(&mut pending, 0);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => {
                emit(&mut pending, 2);
                return;
            }
        }
        if stopping {
            // stop: what was there when it was asked is read; nothing more is waited for
            let mut queued: libc::c_int = 0;
            // SAFETY: FIONREAD writes one c_int on our pipe.
            let rc = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut queued) };
            after_stop += 1;
            if rc != 0 || queued == 0 || after_stop >= 16 {
                emit(&mut pending, 2);
                return;
            }
        }
    }
}

/// A run's engine log: head kept, then a marker, then the most recent lines; never above `cap`.
pub struct CappedLog {
    file: File,
    len: u64,
    head: u64,
    tail: u64,
    /// Offset of the marker line and of the tail after it, once the head is full.
    marker: Option<(u64, u64)>,
    dropped: u64,
    failed: bool,
    /// Lines not written yet (one write per pump batch, not per line); counted in `len`.
    out: Vec<u8>,
    /// The last byte handed to the log ('\n' at the start).
    last: u8,
    policy: Policy,
    /// Bytes of the file that stay (`len` minus `out`); a cut of the tail moves it to the tail's
    /// start before the file is truncated there (`trunc`).
    disk: u64,
    /// The file is to be truncated at the tail's start before `out` is written.
    trunc: bool,
    /// `dropped` as the marker on disk says it.
    marker_dropped: u64,
    persisted: Instant,
    /// Copies seen per line shape (`shape_key`), bounded.
    seen: std::collections::HashMap<u64, u32>,
    repeats: u64,
    repeats_noted: u64,
    /// A launch's fault tap (crashnotice.rs, `VMMATE_CRASH_NOTICE=1`): every line is offered to
    /// it before anything is left out.
    tap: Option<Arc<crate::crashnotice::Tap>>,
}

/// How a `CappedLog` spares the disk.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Tail mode: write at most this often (zero: every batch).
    pub persist_every: Duration,
    /// Copies of one line shape written before the rest are counted only (0: all written).
    pub repeat_keep: u32,
}

impl Policy {
    /// From `VMMATE_RUN_LOG_PERSIST_S` (0..=3600, default 60) and `VMMATE_RUN_LOG_REPEATS`
    /// (default 50, 0 off).
    pub fn from_env() -> Self {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        Self {
            persist_every: Duration::from_secs(
                num("VMMATE_RUN_LOG_PERSIST_S")
                    .filter(|s| *s <= 3600)
                    .unwrap_or(60),
            ),
            repeat_keep: num("VMMATE_RUN_LOG_REPEATS")
                .map_or(50, |n| n.min(u32::MAX as u64) as u32),
        }
        .traced(std::env::var("WINEDEBUG").is_ok_and(|v| winedebug_traces(&v)))
    }

    /// No repeat limiting when the run is traced (its `WINEDEBUG` turns on trace channels).
    pub fn traced(mut self, traced: bool) -> Self {
        if traced {
            self.repeat_keep = 0;
        }
        self
    }

    /// Every batch written, every line kept (the log before the host-hygiene lane).
    pub const EAGER: Policy = Policy {
        persist_every: Duration::ZERO,
        repeat_keep: 0,
    };
}

/// Lines the repeat limiter always writes: the executor's per-interval `winemagic gpu {h}
/// profile ...` lines (scripts/d3d-bench.py reads the last ones), anything else starting
/// `winemagic gpu`, and Wine's trace-class lines (`0024:trace:seh:...`: `+relay` and `+seh`
/// lose nothing).
fn never_collapsed(line: &[u8]) -> bool {
    if line.starts_with(b"winemagic gpu") || contains(line, b" profile ") {
        return true;
    }
    // the class comes after one or two hex ids (pid, tid) and an optional timestamp
    let head = &line[..line.len().min(48)];
    contains(head, b":trace:")
}

/// True when a `WINEDEBUG` value turns on a trace-class channel (`+seh`, `trace+all`, `relay`,
/// `wineboot.exe:+module`): the run is being traced, so its log keeps every line.
pub fn winedebug_traces(value: &str) -> bool {
    value.split(',').any(|item| {
        let item = item.trim();
        // a per-process item: `name.exe:+chan`
        let item = item.rsplit(':').next().unwrap_or(item);
        if item.is_empty() {
            return false;
        }
        match item.find(['+', '-']) {
            // a bare channel name turns it on, all classes
            None => true,
            Some(i) => {
                let class = &item[..i];
                item.as_bytes()[i] == b'+'
                    && (class.is_empty() || class.eq_ignore_ascii_case("trace"))
            }
        }
    })
}

/// Distinct line shapes counted (`CappedLog::seen`); later new shapes are not limited.
const SHAPES_MAX: usize = 1 << 16;

/// A line's shape: its bytes with every digit run and `0x` hex number as one `#` (FNV-1a).
fn shape_key(line: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut put = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    let mut i = 0;
    while i < line.len() {
        let b = line[i];
        if b.is_ascii_digit() {
            let hex = b == b'0' && matches!(line.get(i + 1), Some(b'x' | b'X'));
            i += if hex { 2 } else { 1 };
            while i < line.len()
                && (line[i].is_ascii_digit() || (hex && line[i].is_ascii_hexdigit()))
            {
                i += 1;
            }
            put(b'#');
            continue;
        }
        put(b);
        i += 1;
    }
    h
}

/// Room kept for the line that ends a batch, so the file stays at or under its cap.
const SLACK: u64 = 2 * LINE_MAX as u64 + 4096;

/// The marker line (fixed width, rewritten in place as more is left out).
fn marker_line(dropped: u64, cap: u64) -> Vec<u8> {
    format!(
        "[vmmate: engine log over its {} MiB cap: {dropped:>20} bytes left out here; the start and the latest lines are kept]\n",
        cap >> 20
    )
    .into_bytes()
}

impl CappedLog {
    /// A new log at `path` (created or truncated) capped at `cap` bytes, sparing the disk as
    /// the environment says ([`Policy::from_env`]).
    pub fn create(path: &Path, cap: u64) -> Result<Self> {
        Self::with_policy(path, cap, Policy::from_env())
    }

    /// [`CappedLog::create`] for a run whose engine environment is `env`: every line kept when
    /// its `WINEDEBUG` turns on trace channels.
    pub fn for_run<'a>(
        path: &Path,
        cap: u64,
        env: impl IntoIterator<Item = (&'a str, &'a std::ffi::OsStr)>,
    ) -> Result<Self> {
        let traced = env
            .into_iter()
            .any(|(k, v)| k == "WINEDEBUG" && winedebug_traces(&v.to_string_lossy()));
        Self::with_policy(path, cap, Policy::from_env().traced(traced))
    }

    /// [`CappedLog::create`] with an explicit policy.
    pub fn with_policy(path: &Path, cap: u64, policy: Policy) -> Result<Self> {
        // read too: a compaction moves the tail down
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| Error::io_path("create", path, e))?;
        let cap = cap.max(1 << 20);
        Ok(Self {
            file,
            len: 0,
            head: cap / 2,
            tail: cap / 8,
            marker: None,
            dropped: 0,
            failed: false,
            out: Vec::with_capacity(256 * 1024),
            last: b'\n',
            policy,
            disk: 0,
            trunc: false,
            marker_dropped: 0,
            persisted: Instant::now(),
            seen: std::collections::HashMap::new(),
            repeats: 0,
            repeats_noted: 0,
            tap: None,
        })
    }

    /// The launch's fault tap: from now on every line is offered to it (crashnotice.rs).
    pub fn set_tap(&mut self, tap: Arc<crate::crashnotice::Tap>) {
        self.tap = Some(tap);
    }

    /// Lines left out as repeats so far.
    pub fn repeats(&self) -> u64 {
        self.repeats
    }

    /// True when `line` is a repeat to leave out (counted). Only in tail mode (the head keeps
    /// every line), and never a line a reader counts on (`never_collapsed`).
    fn repeated(&mut self, line: &[u8]) -> bool {
        let keep = self.policy.repeat_keep;
        if keep == 0 || line.len() <= 1 || self.marker.is_none() || never_collapsed(line) {
            return false;
        }
        let k = shape_key(line);
        let full = self.seen.len() >= SHAPES_MAX;
        match self.seen.get_mut(&k) {
            Some(n) if *n >= keep => {
                self.repeats += 1;
                true
            }
            Some(n) => {
                *n += 1;
                false
            }
            None => {
                if !full {
                    self.seen.insert(k, 1);
                }
                false
            }
        }
    }

    /// Write everything now: a note of the repeats left out since the last one, the pending
    /// truncation, what is buffered and the marker.
    pub fn sync(&mut self) {
        if self.repeats > self.repeats_noted {
            let n = self.repeats - self.repeats_noted;
            self.repeats_noted = self.repeats;
            if self.last != b'\n' {
                self.write_at_end(b"\n");
            }
            let note = format!(
                "[vmmate: {n} more copies of lines seen over {} times left out ({} in all)]\n",
                self.policy.repeat_keep, self.repeats
            );
            self.write_at_end(note.as_bytes());
        }
        if !self.failed && self.persist().is_err() {
            self.failed = true;
        }
    }

    fn cap(&self) -> u64 {
        self.head * 2
    }

    /// Append another source's log for this run (a warm session's lines): masked, on lines
    /// of its own, in LINE_MAX pieces.
    pub fn append(&mut self, bytes: &[u8]) {
        if self.last != b'\n' {
            self.line(b"\n");
        }
        let mut m = LineMasker::default();
        m.push(bytes);
        m.finish(&mut |l| self.line(l));
        self.flush();
    }

    /// Bytes left out so far.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Bytes handed to the log so far, the left-out ones included: a position in this count
    /// survives compactions (`slice_from`).
    pub fn written(&self) -> u64 {
        self.len + self.dropped
    }

    /// What was written since `written()` returned `from` (at most `max` bytes; what a
    /// compaction left out since then is skipped).
    pub fn slice_from(&mut self, from: u64, max: usize) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        // compactions remove bytes right after the marker: a later position moved down by
        // what was dropped, one inside the dropped range now starts at the tail
        let off = match self.marker {
            Some((_, tail_at)) if from > tail_at => from.saturating_sub(self.dropped).max(tail_at),
            _ => from,
        };
        if off >= self.len {
            return Vec::new();
        }
        let want = ((self.len - off) as usize).min(max);
        let mut b = Vec::with_capacity(want);
        if off < self.disk {
            // the part on disk, then what is still in memory
            let on_disk = ((self.disk - off) as usize).min(want);
            b.resize(on_disk, 0);
            let n = self.file.read_at(&mut b, off).unwrap_or(0);
            b.truncate(n);
            if n < on_disk {
                return b;
            }
        }
        let from_out = (off.max(self.disk) - self.disk) as usize;
        let rest = want - b.len();
        if from_out < self.out.len() {
            b.extend_from_slice(&self.out[from_out..(from_out + rest).min(self.out.len())]);
        }
        b
    }

    fn write_at_end(&mut self, b: &[u8]) {
        if self.failed || b.is_empty() {
            return;
        }
        self.out.extend_from_slice(b);
        self.len += b.len() as u64;
        self.last = b[b.len() - 1];
        match self.marker {
            None => {
                if self.out.len() >= 256 * 1024 {
                    self.flush();
                }
            }
            // the tail waits in memory: what overflows it is left out before it reaches the disk
            Some((_, tail_at)) if self.out.len() as u64 > self.tail + LINE_MAX as u64 => {
                let keep_from = self.out.len() - self.tail as usize;
                let cut = match self.out[keep_from..].iter().position(|&c| c == b'\n') {
                    Some(nl) => keep_from + nl + 1,
                    None => self.out.len(),
                };
                // everything on disk after the marker is older than `out`: left out too
                self.dropped += (self.disk - tail_at) + cut as u64;
                self.out.drain(..cut);
                self.disk = tail_at;
                self.trunc = true;
                self.len = self.disk + self.out.len() as u64;
            }
            Some(_) => {}
        }
    }

    /// Make the file what the log holds: truncated at the tail's start when the tail was cut,
    /// `out` appended, the marker rewritten when its count changed.
    fn persist(&mut self) -> std::io::Result<()> {
        self.persisted = Instant::now();
        if self.trunc {
            self.file.set_len(self.disk)?;
            self.file.seek(SeekFrom::Start(self.disk))?;
            self.trunc = false;
        }
        self.flush_out()?;
        if let Some((marker_at, _)) = self.marker
            && self.marker_dropped != self.dropped
        {
            let m = marker_line(self.dropped, self.cap());
            self.file.seek(SeekFrom::Start(marker_at))?;
            self.file.write_all(&m)?;
            self.file.seek(SeekFrom::End(0))?;
            self.marker_dropped = self.dropped;
        }
        Ok(())
    }

    /// Write what is buffered.
    pub fn flush_out(&mut self) -> std::io::Result<()> {
        if !self.out.is_empty() {
            let r = self.file.write_all(&self.out);
            self.disk += self.out.len() as u64;
            self.out.clear();
            r?;
        }
        Ok(())
    }

    /// Keep the last `tail` bytes (from a line start) right after the marker.
    fn compact(&mut self) -> std::io::Result<()> {
        let Some((marker_at, tail_at)) = self.marker else {
            return Ok(());
        };
        self.persist()?;
        let mut from = self.len.saturating_sub(self.tail);
        // to the next line start
        let mut probe = vec![0u8; 64 * 1024];
        self.file.seek(SeekFrom::Start(from))?;
        let n = self.file.read(&mut probe)?;
        match probe[..n].iter().position(|&b| b == b'\n') {
            Some(nl) => from += nl as u64 + 1,
            None => from = self.len, // one giant line: drop it whole
        }
        let keep = self.len - from;
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        while done < keep {
            let k = (keep - done).min(buf.len() as u64) as usize;
            self.file.seek(SeekFrom::Start(from + done))?;
            self.file.read_exact(&mut buf[..k])?;
            self.file.seek(SeekFrom::Start(tail_at + done))?;
            self.file.write_all(&buf[..k])?;
            done += k as u64;
        }
        self.dropped += from - tail_at;
        self.file.set_len(tail_at + keep)?;
        self.len = tail_at + keep;
        self.disk = self.len;
        let m = marker_line(self.dropped, self.cap());
        self.file.seek(SeekFrom::Start(marker_at))?;
        self.file.write_all(&m)?;
        self.file.seek(SeekFrom::End(0))?;
        self.marker_dropped = self.dropped;
        Ok(())
    }
}

impl LineSink for CappedLog {
    fn line(&mut self, line: &[u8]) {
        if let Some(t) = &self.tap {
            t.offer(line);
        }
        if self.repeated(line) {
            return;
        }
        self.write_at_end(line);
        let over = match self.marker {
            None => {
                // the head is full: the marker on a line of its own (output without line
                // ends, a progress meter, still gets one)
                if self.len >= self.head {
                    if self.last != b'\n' {
                        self.write_at_end(b"\n");
                    }
                    let at = self.len;
                    let m = marker_line(0, self.cap());
                    self.write_at_end(&m);
                    self.marker = Some((at, at + m.len() as u64));
                    // the head and the marker go to disk now: only the tail waits in memory
                    if !self.failed && self.persist().is_err() {
                        self.failed = true;
                    }
                }
                false
            }
            // the tail may use the rest of the cap; compaction keeps its last `tail` bytes
            Some((_, tail_at)) => self.len + SLACK > tail_at + (self.cap() - self.head),
        };
        // a failed compaction stops the log (it never grows past the cap)
        if over && self.compact().is_err() {
            self.failed = true;
        }
    }

    fn flush(&mut self) {
        // tail mode: at most every `persist_every` (a reader's drain syncs)
        if self.marker.is_some() && self.persisted.elapsed() < self.policy.persist_every {
            return;
        }
        if !self.failed && self.persist().is_err() {
            self.failed = true;
        }
    }

    fn sync(&mut self) {
        CappedLog::sync(self);
    }
}

/// The run is over: what the log holds reaches the file.
impl Drop for CappedLog {
    fn drop(&mut self) {
        self.sync();
        if let Some(t) = &self.tap {
            t.close();
        }
    }
}

/// A `run` program's own stderr: the file (at most `cap` bytes) and the last bytes in memory.
pub struct StderrLog {
    file: File,
    kept: u64,
    cap: u64,
    tail: std::collections::VecDeque<u8>,
    total: u64,
}

/// Bytes of a program's stderr kept in memory for the report (its end).
pub const STDERR_TAIL: usize = 64 * 1024;

impl StderrLog {
    pub fn new(file: File, cap: u64) -> Self {
        Self {
            file,
            kept: 0,
            cap,
            tail: std::collections::VecDeque::with_capacity(STDERR_TAIL),
            total: 0,
        }
    }

    /// The last bytes and the total written (both after masking).
    pub fn snapshot(&self) -> (Vec<u8>, u64) {
        (self.tail.iter().copied().collect(), self.total)
    }
}

impl LineSink for StderrLog {
    fn line(&mut self, line: &[u8]) {
        self.total += line.len() as u64;
        let room = self.cap.saturating_sub(self.kept).min(line.len() as u64) as usize;
        if room > 0 && self.file.write_all(&line[..room]).is_ok() {
            self.kept += room as u64;
        }
        let skip = line.len().saturating_sub(STDERR_TAIL);
        for &b in &line[skip..] {
            if self.tail.len() == STDERR_TAIL {
                self.tail.pop_front();
            }
            self.tail.push_back(b);
        }
    }
}

/// A log for reading: at most `head` bytes from its start and `tail` from its end (lossy
/// UTF-8, cut at line boundaries, with a note between when something was skipped).
pub fn read_bounded(path: &Path, head: usize, tail: usize) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= (head + tail) as u64 {
        let mut b = Vec::with_capacity(len as usize);
        let _ = f.take((head + tail) as u64).read_to_end(&mut b);
        return String::from_utf8_lossy(&b).into_owned();
    }
    let mut h = vec![0u8; head];
    let hn = f.read(&mut h).unwrap_or(0);
    h.truncate(hn);
    if let Some(nl) = h.iter().rposition(|&b| b == b'\n') {
        h.truncate(nl + 1);
    }
    let mut t = Vec::with_capacity(tail);
    if f.seek(SeekFrom::Start(len - tail as u64)).is_ok() {
        let _ = f.take(tail as u64).read_to_end(&mut t);
    }
    let start = t.iter().position(|&b| b == b'\n').map_or(0, |p| p + 1);
    let mut s = String::from_utf8_lossy(&h).into_owned();
    s.push_str(&format!(
        "[vmmate: {} bytes of this log not read here]\n",
        len.saturating_sub(h.len() as u64 + (t.len() - start) as u64)
    ));
    s.push_str(&String::from_utf8_lossy(&t[start..]));
    s
}

/// How much of an engine log the controller reads for its reports: the start (missing DLLs,
/// the loader) and the end (a crash).
pub fn read_engine_log(path: &Path) -> String {
    read_bounded(path, 2 << 20, 8 << 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-logcap-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn masks_steam_ids_and_jwts() {
        let jwt = "eyAidHlwIjogIkpXVCIsICJhbGciOiAiRWREU0EiIH0.eyJpc3MiOiJzdGVhbSIsInN1YiI6Ijc2NTYxMTk4MDAwMDAwMDAwIn0.c2lnbmF0dXJlLXZhbHVl";
        let line = format!(
            "0024:trace:steam login for 76561198012345678 [U:1:52079950] STEAM_0:1:26039975 token={jwt}&x=1\n"
        );
        let m = mask(line.as_bytes());
        assert_eq!(
            String::from_utf8_lossy(&m),
            "0024:trace:steam login for <steamid> [U:<steamid>] STEAM_<steamid> token=<jwt>&x=1\n"
        );
        // not ids: other numbers, 18 digits, a short base64 word, a plain "ey"
        for keep in [
            "pid 76561 at 1234567890123456789\n",
            "x 765611980123456789 y\n",
            "keyboard eyes.eyelid.they\n",
            "[U:1:] STEAM_x\n",
        ] {
            assert_eq!(&*mask(keep.as_bytes()), keep.as_bytes(), "{keep}");
        }
        assert!(matches!(mask(b"plain line\n"), Cow::Borrowed(_)));
        let enc = format!("GET /x?token%3D{jwt}&y\n");
        assert_eq!(
            String::from_utf8_lossy(&mask(enc.as_bytes())),
            "GET /x?token%3D<jwt>&y\n"
        );
        // left boundaries: any %XX escape, a JSON \uXXXX escape, a quote; ids after escapes too
        for (raw, want) in [
            (
                format!("{{%22token%22%3A%22{jwt}%22}}\n"),
                "{%22token%22%3A%22<jwt>%22}\n",
            ),
            (
                format!("{{\\u0022t\\u0022:\\u0022{jwt}\\u0022}}\n"),
                "{\\u0022t\\u0022:\\u0022<jwt>\\u0022}\n",
            ),
            (format!("{{\"t\":\"{jwt}\"}}\n"), "{\"t\":\"<jwt>\"}\n"),
            ("id%2276561198012345678%22\n".into(), "id%22<steamid>%22\n"),
            (
                "id\\u002276561198012345678\n".into(),
                "id\\u0022<steamid>\n",
            ),
            // encoded SteamID3 and legacy ids
            ("a=%5BU%3A1%3A52079950%5D&b\n".into(), "a=<steamid>&b\n"),
            ("a=[U%3a1%3a52079950]\n".into(), "a=<steamid>\n"),
            ("a=STEAM_0%3A1%3A26039975&\n".into(), "a=STEAM_<steamid>&\n"),
        ] {
            assert_eq!(
                String::from_utf8_lossy(&mask(raw.as_bytes())),
                want,
                "{raw}"
            );
        }
    }

    #[test]
    fn the_address_of_a_link_macos_did_not_open_is_cut() {
        const HEAD: &str = "_LSOpenURLsWithCompletionHandler() failed with error -54 for the URL ";
        for (addr, want) in [
            (
                "https://www.example.org/cb?code=secret#s.",
                "https://www.example.org/<address>",
            ),
            (
                "https://www.example.org?code=secret.",
                "https://www.example.org/<address>",
            ),
            (
                "HTTP://me:secret@example.org:8080/a.",
                "HTTP://example.org:8080/<address>",
            ),
            ("mailto:me@example.org?subject=secret.", "mailto:<address>"),
            ("app://secret/x.", "app:<address>"),
            ("file:///Users/me/secret.", "file:<address>"),
            ("secret.", "<address>"),
            ("", "<address>"),
        ] {
            for (before, end) in [("", "\n"), ("0024:", ""), ("", "\r\n")] {
                let line = format!("{before}{HEAD}{addr}{end}");
                let nl = if end.ends_with('\n') { "\n" } else { "" };
                let want = format!("{before}{HEAD}{want}{nl}");
                let once = mask(line.as_bytes()).into_owned();
                assert_eq!(String::from_utf8_lossy(&once), want, "{line:?}");
                // a session's log is masked again when it joins the launch's
                assert_eq!(&*mask(&once), &once[..]);
            }
        }
        // a program's own output keeps its addresses
        for keep in [
            "Downloading https://example.org/a?b=c\n",
            "error for the URL https://example.org/a?b=c\n",
            "_LSOpenURLsWithCompletionHandler() done\n",
        ] {
            assert_eq!(&*mask(keep.as_bytes()), keep.as_bytes(), "{keep}");
        }
    }

    /// However the line arrives (two parts with the pipe quiet between them, or longer than a
    /// piece), nothing of the address passes, and the next line does.
    #[test]
    fn a_refused_links_address_in_parts_never_passes() {
        let head = "_LSOpenURLsWithCompletionHandler() failed with error -54 for the URL ";
        let line = format!("before\n{head}https://example.org/cb?code=secret&x=secret.\nafter\n");
        for at in 0..=line.len() {
            for flushed in [false, true] {
                let mut m = LineMasker::default();
                let mut out = Vec::new();
                m.push(&line.as_bytes()[..at]);
                m.take(&mut |l| out.extend_from_slice(l));
                m.quiet(&mut |l| out.extend_from_slice(l));
                // a log read in between makes the pump hand over what it holds
                if flushed && line[..at].contains("_LSOpenURLs") {
                    m.finish(&mut |l| out.extend_from_slice(l));
                    assert_eq!(m.pending(), 0);
                }
                m.push(&line.as_bytes()[at..]);
                m.finish(&mut |l| out.extend_from_slice(l));
                let s = String::from_utf8_lossy(&out);
                assert!(!s.contains("secret"), "at {at}, flushed {flushed}: {s}");
                assert!(
                    s.starts_with("before\n_LSOpenURLs") && s.ends_with("\nafter\n"),
                    "at {at}, flushed {flushed}: {s}"
                );
            }
        }
        let long = "secret/".repeat(3 * LINE_MAX / 7);
        let mut m = LineMasker::default();
        let mut out = Vec::new();
        for part in format!("{head}https://example.org/{long}.\nafter\n")
            .as_bytes()
            .chunks(10_000)
        {
            m.push(part);
            m.take(&mut |l| out.extend_from_slice(l));
        }
        m.finish(&mut |l| out.extend_from_slice(l));
        assert_eq!(
            String::from_utf8_lossy(&out),
            format!("{head}https://example.org/<address>\nafter\n")
        );
    }

    const JWT: &str = "eyAidHlwIjogIkpXVCIsICJhbGciOiAiRWREU0EiIH0.eyJpc3MiOiJzdGVhbSIsInN1YiI6Ijc2NTYxMTk4MDAwMDAwMDAwIn0.c2lnbmF0dXJlLXZhbHVl";

    #[test]
    fn a_token_across_a_forced_cut_is_masked() {
        // an over-long line whose forced cut would fall inside a JWT and inside a SteamID64
        // (the line arrives in two parts, so `take` has to cut it before its end is there),
        // also inside an URL-encoded body that is one long run of token bytes
        let enc_body = "%7B%22k%22%3A%22v%2C".repeat(1000);
        for (token, filler, sep) in [
            (JWT, "a", " "),
            ("76561198012345678", "a", " "),
            (JWT, enc_body.as_str(), "%22"),
            ("76561198012345678", enc_body.as_str(), "%22"),
        ] {
            let mut line = filler
                .as_bytes()
                .iter()
                .copied()
                .cycle()
                .take(LINE_MAX - token.len() / 2 - sep.len())
                .collect::<Vec<u8>>();
            line.extend_from_slice(sep.as_bytes());
            line.extend_from_slice(token.as_bytes());
            line.extend_from_slice(b" end\n");
            let mut m = LineMasker::default();
            let mut out = Vec::new();
            m.push(&line[..line.len() - 5]);
            m.take(&mut |l| out.extend_from_slice(l));
            m.push(&line[line.len() - 5..]);
            m.finish(&mut |l| out.extend_from_slice(l));
            let s = String::from_utf8_lossy(&out);
            assert!(!s.contains(token), "unmasked across the cut");
            assert!(
                s.contains("<jwt> end\n") || s.contains("<steamid> end\n"),
                "{}",
                &s[s.len() - 30..]
            );
        }
    }

    #[test]
    fn encoded_ids_across_a_forced_cut_in_an_encoded_body_are_masked() {
        let body = "%7B%22k%22%3A%22v%2C".repeat(4000);
        for (id, secret) in [
            ("%5BU%3A1%3A52079950%5D", "52079950"),
            ("%22STEAM_0%3A1%3A26039975", "26039975"),
            (
                "%22eyAidHlwIjogIkpXVCIsICJhbGciOiAiRWREU0EiIH0.eyJzdWIiOiJ4In0.c2lnbmF0dXJl",
                "eyJzdWIiOiJ4In0",
            ),
        ] {
            for shift in 0..id.len() + 2 {
                let mut line = body.as_bytes()[..LINE_MAX - shift].to_vec();
                line.extend_from_slice(id.as_bytes());
                line.extend_from_slice(b"%22 end\n");
                let mut m = LineMasker::default();
                let mut out = Vec::new();
                m.push(&line[..line.len() - 5]);
                m.take(&mut |l| out.extend_from_slice(l));
                m.push(&line[line.len() - 5..]);
                m.finish(&mut |l| out.extend_from_slice(l));
                assert!(!contains(&out, secret.as_bytes()), "{id} at shift {shift}");
            }
        }
    }

    /// A `CappedLog` whose pump stops at the end of a batch once the lines so far end with the
    /// next of `gates`: it sends them to the test and waits for its go, so the pump takes no
    /// further quiet turn until the test has written what comes next.
    struct Gated {
        log: CappedLog,
        seen: Vec<u8>,
        gates: std::collections::VecDeque<&'static str>,
        reached: std::sync::mpsc::Sender<String>,
        go: Receiver<()>,
    }

    impl LineSink for Gated {
        fn line(&mut self, line: &[u8]) {
            self.seen.extend_from_slice(line);
            self.log.line(line);
        }

        fn flush(&mut self) {
            self.log.flush();
            if self
                .gates
                .front()
                .is_some_and(|g| self.seen.ends_with(g.as_bytes()))
            {
                self.gates.pop_front();
                let _ = self
                    .reached
                    .send(String::from_utf8_lossy(&self.seen).into_owned());
                // a test that panicked drops its sender: the pump goes on
                let _ = self.go.recv();
            }
        }

        fn sync(&mut self) {
            self.log.sync();
        }
    }

    #[test]
    fn a_token_written_in_two_parts_across_a_quiet_pipe_is_masked() {
        let d = scratch("split");
        let (w, r) = pipe().unwrap();
        let (reached_tx, reached) = channel();
        let (go, go_rx) = channel();
        let sink = Gated {
            log: CappedLog::create(&d.join("e.log"), 64 << 20).unwrap(),
            seen: Vec::new(),
            gates: ["token=", " and steam "].into(),
            reached: reached_tx,
            go: go_rx,
        };
        let pump = Pump::start(r, sink, "test-split").unwrap();
        let mut w = File::from(w);
        let quiet_turn = || reached.recv_timeout(Duration::from_secs(20)).unwrap();
        let (a, b) = JWT.split_at(40);
        w.write_all(format!("token={a}").as_bytes()).unwrap();
        // the pump's quiet turn has written the line up to the token and holds its first part
        assert_eq!(quiet_turn(), "token=");
        w.write_all(format!("{b} and steam 7656119").as_bytes())
            .unwrap();
        go.send(()).unwrap();
        assert_eq!(quiet_turn(), "token=<jwt> and steam ");
        w.write_all(b"8012345678 done\n").unwrap();
        go.send(()).unwrap();
        assert!(pump.drain(Duration::from_secs(2)));
        assert_eq!(
            std::fs::read_to_string(d.join("e.log")).unwrap(),
            "token=<jwt> and steam <steamid> done\n"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_dropped_pump_ends_its_thread_while_a_writer_lives() {
        let d = scratch("dropped");
        let (w, r) = pipe().unwrap();
        let log = CappedLog::create(&d.join("e.log"), 64 << 20).unwrap();
        let pump = Pump::start(r, log, "test-drop").unwrap();
        let shared = pump.shared.clone();
        let mut w = File::from(w); // a guest process still holding the pipe
        w.write_all(b"last line of the run\n").unwrap();
        drop(pump);
        let t0 = Instant::now();
        while !shared.ended.load(Ordering::SeqCst) {
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "pump thread still running"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // its later writes go nowhere (EPIPE), the finished run's log is not touched
        let _ = w.write_all(b"after the run\n");
        assert_eq!(
            std::fs::read_to_string(d.join("e.log")).unwrap(),
            "last line of the run\n"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn output_without_line_ends_is_capped_too() {
        let d = scratch("nonl");
        let p = d.join("engine.log");
        let cap = 1u64 << 20;
        let mut log = CappedLog::with_policy(&p, cap, Policy::EAGER).unwrap();
        // a progress meter: \r, never \n, in LINE_MAX pieces as the pump hands them over
        let piece = b"\r42% done ".repeat(LINE_MAX / 10);
        for _ in 0..200 {
            log.line(&piece);
            log.flush();
            assert!(std::fs::metadata(&p).unwrap().len() <= cap);
        }
        let b = std::fs::read(&p).unwrap();
        assert!(contains(&b, b"\n[vmmate: engine log over its 1 MiB cap:"));
        assert!(log.dropped() > 0);
        // a session's lines appended after a partial line start on a line of their own
        log.line(b"partial");
        log.append(b"session line for 76561198012345678\n");
        let b = std::fs::read(&p).unwrap();
        assert!(b.ends_with(b"partial\nsession line for <steamid>\n"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn engine_log_keeps_head_marker_and_latest_lines_under_the_cap() {
        let d = scratch("cap");
        let p = d.join("engine.log");
        let cap = 1u64 << 20; // head 512 KiB, tail 256 KiB
        let mut log = CappedLog::with_policy(&p, cap, Policy::EAGER).unwrap();
        let mut total = 0u64;
        for i in 0..200_000u32 {
            let l = format!("{i:08} 0024:err:module:something happened here\n");
            total += l.len() as u64;
            log.line(l.as_bytes());
            assert!(std::fs::metadata(&p).unwrap().len() <= cap + 1024);
        }
        log.flush();
        assert!(std::fs::metadata(&p).unwrap().len() <= cap);
        let text = std::fs::read_to_string(&p).unwrap(); // whole lines: valid text
        assert!(text.starts_with("00000000 0024:err"));
        assert!(text.ends_with("00199999 0024:err:module:something happened here\n"));
        let marker = text
            .lines()
            .find(|l| l.starts_with("[vmmate: engine log over its 1 MiB cap:"))
            .unwrap();
        let n: u64 = marker
            .split(':')
            .nth(2)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(n, log.dropped());
        assert_eq!(n + text.len() as u64 - marker.len() as u64 - 1, total);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Past the head the tail waits in memory: nothing reaches the file until a sync, what
    /// overflowed the tail meanwhile never does, and the accounting still adds up.
    #[test]
    fn tail_is_written_only_when_due() {
        let d = scratch("lazy");
        let p = d.join("engine.log");
        let cap = 1u64 << 20; // head 512 KiB, tail 128 KiB
        let policy = Policy {
            persist_every: Duration::from_secs(3600),
            repeat_keep: 0,
        };
        let mut log = CappedLog::with_policy(&p, cap, policy).unwrap();
        let mut total = 0u64;
        let mut at_marker = None;
        for i in 0..200_000u32 {
            let l = format!("{i:08} 0024:err:module:something happened here\n");
            total += l.len() as u64;
            log.line(l.as_bytes());
            log.flush();
            let len = std::fs::metadata(&p).unwrap().len();
            match at_marker {
                None if log.dropped() > 0 || len > cap / 2 => at_marker = Some(len),
                Some(m) => assert_eq!(len, m, "the file did not change before the sync"),
                None => {}
            }
        }
        assert!(at_marker.is_some());
        // a reader's slice comes from memory
        let last = b"00199999 0024:err:module:something happened here\n";
        let w = log.written();
        assert_eq!(
            log.slice_from(w - last.len() as u64, 1 << 20),
            last.to_vec()
        );
        log.sync();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.len() as u64 <= cap);
        assert!(text.starts_with("00000000 0024:err"));
        assert!(text.ends_with("00199999 0024:err:module:something happened here\n"));
        let marker = text
            .lines()
            .find(|l| l.starts_with("[vmmate: engine log over its 1 MiB cap:"))
            .unwrap();
        let n: u64 = marker
            .split(':')
            .nth(2)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(n, log.dropped());
        assert_eq!(n + text.len() as u64 - marker.len() as u64 - 1, total);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn repeated_lines_are_counted_not_written() {
        let d = scratch("rep");
        let p = d.join("engine.log");
        let policy = Policy {
            persist_every: Duration::ZERO,
            repeat_keep: 3,
        };
        let mut log = CappedLog::with_policy(&p, 1 << 20, policy).unwrap();
        // the head (512 KiB here) keeps every line, repeats too
        let mut i = 0u32;
        while log.marker.is_none() {
            log.line(format!("head copy {i}\n").as_bytes());
            i += 1;
        }
        log.sync();
        let head = std::fs::read_to_string(&p).unwrap();
        assert_eq!(head.matches("head copy ").count() as u32, i);
        assert_eq!(log.repeats(), 0);
        // tail mode: repeats counted; executor profile lines and trace lines always written
        for i in 0..100u32 {
            log.line(format!("frame {i} at 0x{:x}: fps 60\n", 0x7f00_0000u32 + i).as_bytes());
            log.line(b"0094:err:sm6_parser_read_bits Failed assertion\n");
            log.line(format!("winemagic gpu 1 profile 1.0s: drains {i}.0/s\n").as_bytes());
            log.line(format!("0024:0028:trace:seh:dispatch_exception code={i:x}\n").as_bytes());
        }
        log.line(b"the last line\n");
        log.sync();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("frame ").count(), 3, "{text}");
        assert_eq!(text.matches("sm6_parser").count(), 3);
        assert_eq!(text.matches("winemagic gpu 1 profile").count(), 100);
        assert!(text.contains("profile 1.0s: drains 99.0/s\n"));
        assert_eq!(text.matches(":trace:seh:").count(), 100);
        assert_eq!(log.repeats(), 194);
        assert!(text.ends_with(
            "the last line\n[vmmate: 194 more copies of lines seen over 3 times left out (194 in all)]\n"
        ));
        // shapes: digit runs and 0x numbers aside, words count
        assert_eq!(
            shape_key(b"a 12 b 0x1f\n"),
            shape_key(b"a 7 b 0xdeadbeef\n")
        );
        assert_ne!(shape_key(b"a 12 b\n"), shape_key(b"a 12 c\n"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_traced_run_keeps_every_line() {
        for v in [
            "+seh",
            "-all,+relay",
            "trace+all",
            "relay",
            "wineboot.exe:+module",
            "warn+module,+loaddll",
        ] {
            assert!(winedebug_traces(v), "{v}");
        }
        for v in [
            "",
            "-all",
            "err+all",
            "-all,err+all,fixme-all",
            "warn+module",
            "fixme-all,-trace",
        ] {
            assert!(!winedebug_traces(v), "{v}");
        }
        let d = scratch("traced");
        let p = d.join("engine.log");
        let env = [("WINEDEBUG", std::ffi::OsStr::new("err+all,+seh"))];
        let mut log = CappedLog::for_run(&p, 1 << 20, env).unwrap();
        assert_eq!(log.policy.repeat_keep, 0);
        let mut i = 0u32;
        while log.marker.is_none() {
            log.line(format!("head copy {i}\n").as_bytes());
            i += 1;
        }
        for _ in 0..100 {
            log.line(b"0094:warn:seh:same line\n");
        }
        log.sync();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches("same line").count(), 100);
        assert_eq!(log.repeats(), 0);
        // not traced: the default limit applies (in tail mode)
        let env = [("WINEDEBUG", std::ffi::OsStr::new("-all"))];
        let log = CappedLog::for_run(&d.join("e2.log"), 1 << 20, env).unwrap();
        assert_eq!(log.policy.repeat_keep, Policy::from_env().repeat_keep);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pump_masks_lines_drains_without_eof_and_stops() {
        let d = scratch("pump");
        let (w, r) = pipe().unwrap();
        let log = CappedLog::create(&d.join("e.log"), 64 << 20).unwrap();
        let pump = Pump::start(r, log, "test-pump").unwrap();
        let mut w = File::from(w);
        w.write_all(b"first for 76561198012345678\nsecond, no newline yet")
            .unwrap();
        // the write end stays open (a wineserver may hold it)
        assert!(pump.drain(Duration::from_secs(2)));
        assert_eq!(
            std::fs::read_to_string(d.join("e.log")).unwrap(),
            "first for <steamid>\nsecond, no newline yet"
        );
        pump.with_sink(|s| s.append(b"appended line\n"));
        // a writer that never stops does not keep stop() waiting
        let writer = std::thread::spawn(move || {
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs(3) {
                if w.write_all(b"noise\n").is_err() {
                    break; // EPIPE once the pump is gone
                }
            }
        });
        let t0 = Instant::now();
        pump.stop(Duration::from_millis(300));
        assert!(t0.elapsed() < Duration::from_secs(2));
        writer.join().unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stderr_log_caps_the_file_and_keeps_the_real_end() {
        let d = scratch("stderr");
        let (w, r) = pipe().unwrap();
        let sink = StderrLog::new(File::create(d.join("s.log")).unwrap(), 100);
        let pump = Pump::start(r, sink, "test-stderr").unwrap();
        let mut w = File::from(w);
        let line = [b"0123456789abcde".as_slice(), b"\n"].concat(); // 16 bytes
        for _ in 0..8192 {
            w.write_all(&line).unwrap();
        }
        w.write_all(b"LAST LINE\n").unwrap();
        assert!(pump.drain(Duration::from_secs(5)));
        let (tail, total) = pump.with_sink(|s| s.snapshot());
        assert_eq!(total, 8192 * 16 + 10);
        assert_eq!(tail.len(), STDERR_TAIL);
        assert!(tail.ends_with(b"\nLAST LINE\n"));
        assert_eq!(std::fs::read(d.join("s.log")).unwrap().len(), 100);
        pump.stop(Duration::from_millis(100));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn read_bounded_keeps_both_ends_at_line_starts() {
        let d = scratch("read");
        let p = d.join("l");
        let body: String = (0..1000).map(|i| format!("line {i:04}\n")).collect();
        std::fs::write(&p, &body).unwrap();
        assert_eq!(read_bounded(&p, 1 << 20, 1 << 20), body);
        let s = read_bounded(&p, 25, 25);
        assert!(s.starts_with("line 0000\nline 0001\n[vmmate: "));
        assert!(s.ends_with("line 0998\nline 0999\n"));
        let _ = std::fs::remove_dir_all(&d);
    }
}

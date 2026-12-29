//! vmmate-fontmetrics, the font metrics helper (docs/specs/font-metrics-helper.md, GPL-3.0-or-later).
//!
//! The controller starts it while it builds its font index and sends it the font files of one
//! build; for each file it answers which faces win32u would add, of which type, with the metrics
//! `get_face_enum_data` would compute and, for FreeType-branch and Windows FNT faces, the fields
//! engine patch 0041 needs. The parsing and metrics are `fontindex` and `hostfaces`, moved from
//! the controller; this file is the program around them: the command line (section 2), the
//! request and response framing (sections 3 and 4), and the bounds a file from a guest-writable
//! prefix needs: every path opened without following links, files read only up to 256 MiB, a
//! deadline per file after which the file is answered in-process, and a size limit on every
//! answer. In-process (status 0) is always a correct answer.

mod fontindex;
mod hostfaces;

use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fontindex::{IndexFace, MAX_FACES, METRICS_SIZE, PAYLOAD_LIMIT};

const PROTOCOL: u32 = 1;
/// Bumped whenever the same font file could give a different answer (contract section 2).
const REVISION: u32 = 2;
const MAX_PATH: usize = 4096;
/// A record's fixed fields: length, type, declared faces, sfnt offset, has metrics, the
/// metrics, payload length.
const RECORD_FIXED: usize = 5 * 4 + METRICS_SIZE + 4;
const MAX_RECORD: usize = 65536 + 112;
/// Magic, status, face count, and at most 256 records of at most `MAX_RECORD` bytes.
const MAX_RESPONSE: usize = 12 + MAX_FACES as usize * MAX_RECORD;
/// The contract gives the helper 2 s per request; a file whose parse takes longer than this
/// is answered in-process, and its parse stops at its next deadline check.
const PARSE_DEADLINE: Duration = Duration::from_millis(1500);
/// While this many abandoned parses still run, every further file is answered in-process
/// without parsing (only hostile files get here; it bounds the CPU they take).
const MAX_ABANDONED: usize = 2;

const FACE_SFNT: u32 = 1;
const FACE_BITMAP: u32 = 2;
const FACE_FT: u32 = 3;

const EXIT_USAGE: i32 = 2;
const EXIT_REQUEST: i32 = 3;
const EXIT_OUTPUT: i32 = 4;
/// Every request was answered, but at least one file only in-process because of the deadline:
/// the index side treats the build as degraded and retries later (IDX-6, CACHE-3).
const EXIT_DEADLINE: i32 = 5;

/// Whether standard output was closed when the process started. Rust's runtime reopens a closed
/// descriptor 1 on /dev/null before `main`, where every write would succeed, so this is noted
/// by a constructor, which runs before the runtime.
static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);

extern "C" fn note_closed_stdout() {
    // SAFETY: F_GETFD only reads the flags of descriptor 1, open or not.
    if unsafe { libc::fcntl(1, libc::F_GETFD) } == -1 {
        STDOUT_CLOSED.store(true, Ordering::Relaxed);
    }
}

#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
static NOTE_CLOSED_STDOUT: extern "C" fn() = note_closed_stdout;

fn main() {
    let args: Vec<String> = match std::env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect()
    {
        Ok(a) => a,
        Err(_) => std::process::exit(EXIT_USAGE),
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["--version" | "--batch", ..] if STDOUT_CLOSED.load(Ordering::Relaxed) => {
            std::process::exit(EXIT_OUTPUT)
        }
        ["--version"] => {
            let line = format!("vmmate-fontmetrics {PROTOCOL} {REVISION}\n");
            let mut out = std::io::stdout().lock();
            if out
                .write_all(line.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                std::process::exit(EXIT_OUTPUT);
            }
        }
        ["--batch", "1"] => {
            let code = batch(&mut std::io::stdin().lock(), &mut std::io::stdout().lock());
            std::process::exit(code);
        }
        _ => std::process::exit(EXIT_USAGE),
    }
}

/// Answers every request of `input` in order (contract section 3); the exit status.
fn batch(input: &mut impl Read, output: &mut impl Write) -> i32 {
    let mut abandoned: Vec<JoinHandle<()>> = Vec::new();
    let mut late = false;
    loop {
        let path = match read_request(input) {
            Ok(Some(p)) => p,
            Ok(None) if late => return EXIT_DEADLINE,
            Ok(None) => return 0,
            Err(()) => return EXIT_REQUEST,
        };
        let (response, in_time) = answer(path, &mut abandoned);
        late |= !in_time;
        if output
            .write_all(&response)
            .and_then(|()| output.flush())
            .is_err()
        {
            return EXIT_OUTPUT;
        }
    }
}

/// The next request's path; `Ok(None)` at end of input between requests, `Err` for a request
/// that ends the batch (a length outside 1 to 4096, a path that is not absolute UTF-8 without
/// NUL, or input that ends inside a request).
fn read_request(input: &mut impl Read) -> Result<Option<String>, ()> {
    let mut len = [0u8; 4];
    match read_full(input, &mut len) {
        0 => return Ok(None),
        4 => {}
        _ => return Err(()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if !(1..=MAX_PATH).contains(&len) {
        return Err(());
    }
    let mut path = vec![0u8; len];
    if read_full(input, &mut path) != len {
        return Err(());
    }
    let path = String::from_utf8(path).map_err(|_| ())?;
    if !path.starts_with('/') || path.contains('\0') {
        return Err(());
    }
    Ok(Some(path))
}

/// Reads until `buf` is full or the input ends (or fails); the bytes read.
fn read_full(input: &mut impl Read, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        match input.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    n
}

/// The response for one path, from a parse on its own thread under `PARSE_DEADLINE`, and
/// whether the parse finished in time (false: answered in-process because of the deadline).
fn answer(path: String, abandoned: &mut Vec<JoinHandle<()>>) -> (Vec<u8>, bool) {
    answer_with(
        path,
        abandoned,
        std::thread::Builder::new().name("parse".into()),
    )
}

/// `answer`, starting the parse thread with `builder`. A parse that reached its deadline, or
/// a thread that could not be started, is late: its file is answered in-process or from a
/// parse that gave up, and the batch exits 5.
fn answer_with(
    path: String,
    abandoned: &mut Vec<JoinHandle<()>>,
    builder: std::thread::Builder,
) -> (Vec<u8>, bool) {
    abandoned.retain(|h| !h.is_finished());
    if abandoned.len() >= MAX_ABANDONED {
        eprintln!("vmmate-fontmetrics: {path}: in-process (earlier parses still running)");
        return (in_process(), false);
    }
    let deadline = Instant::now() + PARSE_DEADLINE;
    let (tx, rx) = mpsc::sync_channel(1);
    let worker = {
        let path = path.clone();
        builder.spawn(move || {
            fontindex::set_deadline(deadline);
            let r = response_for(&path);
            let _ = tx.send((r, !fontindex::expired()));
        })
    };
    let Ok(worker) = worker else {
        eprintln!("vmmate-fontmetrics: {path}: in-process (no parse thread)");
        return (in_process(), false);
    };
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok((r, in_time)) => {
            let _ = worker.join();
            (r, in_time)
        }
        Err(_) => {
            eprintln!("vmmate-fontmetrics: {path}: in-process (parse over {PARSE_DEADLINE:?})");
            abandoned.push(worker);
            (in_process(), false)
        }
    }
}

fn in_process() -> Vec<u8> {
    let mut r = Vec::with_capacity(12);
    r.extend_from_slice(b"MFM1");
    r.extend_from_slice(&0u32.to_le_bytes());
    r.extend_from_slice(&0u32.to_le_bytes());
    r
}

fn response_for(path: &str) -> Vec<u8> {
    let Some(file) = open_no_links(path) else {
        return in_process();
    };
    let Ok(meta) = file.metadata() else {
        return in_process();
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > hostfaces::MAX_FONT_FILE {
        return in_process();
    }
    let Some(map) = hostfaces::Mapped::new(&file, meta.len() as usize) else {
        return in_process();
    };
    let d = map.bytes();
    fontindex::parse_bytes(d)
        .and_then(|faces| encode(d, &faces))
        .unwrap_or_else(in_process)
}

/// Opens an absolute path one component at a time, following no symbolic link (the controller
/// sends canonical paths, so a link found now was put there since), without blocking on a FIFO
/// or device. None for anything else.
fn open_no_links(path: &str) -> Option<File> {
    let rest = path.strip_prefix('/')?;
    let parts: Vec<&str> = rest.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return None;
    }
    // SAFETY: a NUL-terminated path; the result is checked before it is owned.
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a descriptor this function just opened and nothing else owns.
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let name = CString::new(*part).ok()?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if last { 0 } else { libc::O_DIRECTORY };
        // SAFETY: `dir` is an open directory descriptor and `name` a NUL-terminated name.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return None;
        }
        // SAFETY: as above, a descriptor just opened and owned by nothing else.
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    Some(File::from(dir))
}

/// The response for a file's faces (contract section 4), or None when a face does not fit the
/// format (the file is then answered in-process).
fn encode(d: &[u8], faces: &[IndexFace]) -> Option<Vec<u8>> {
    if faces.len() > MAX_FACES as usize {
        return None;
    }
    let mut r = Vec::with_capacity(12 + faces.len() * (RECORD_FIXED + 128));
    r.extend_from_slice(b"MFM1");
    r.extend_from_slice(&1u32.to_le_bytes());
    r.extend_from_slice(&(faces.len() as u32).to_le_bytes());
    for (index, face) in faces.iter().enumerate() {
        let (ty, sfnt, metrics, payload) = match face {
            IndexFace::Sfnt(f, m) => (FACE_SFNT, f.sfnt, *m, Vec::new()),
            IndexFace::Ft(f) => {
                let (sfnt, _) = fontindex::ft_sfnt_offset(d, index as u32)?;
                (FACE_FT, sfnt, f.metrics, fontindex::ft_payload(f))
            }
            IndexFace::Bitmap(b) => (
                FACE_BITMAP,
                0,
                Some(b.metrics),
                fontindex::bitmap_payload(b)?,
            ),
        };
        if ty != FACE_SFNT && !(1..=PAYLOAD_LIMIT).contains(&payload.len()) {
            return None;
        }
        let start = r.len();
        r.extend_from_slice(&[0; 4]);
        r.extend_from_slice(&ty.to_le_bytes());
        r.extend_from_slice(&face.num_faces().to_le_bytes());
        r.extend_from_slice(&u32::try_from(sfnt).ok()?.to_le_bytes());
        r.extend_from_slice(&u32::from(metrics.is_some()).to_le_bytes());
        match metrics {
            Some(m) => m.encode(&mut r),
            None => r.extend_from_slice(&[0; METRICS_SIZE]),
        }
        r.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        r.extend_from_slice(&payload);
        while !r.len().is_multiple_of(4) {
            r.push(0);
        }
        let len = r.len() - start;
        if len > MAX_RECORD {
            return None;
        }
        r[start..start + 4].copy_from_slice(&(len as u32).to_le_bytes());
    }
    (r.len() <= MAX_RESPONSE).then_some(r)
}

#[cfg(test)]
mod tests;

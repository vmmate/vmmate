// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/cabinet/fdi.c
//   Copyright 2000-2002 Stuart Caie
//   Copyright 2002 Patrik Stridvall
//   Copyright 2003 Greg Turner
// - dlls/cabinet/cabinet.h
//   Copyright 2002 Greg Turner
//   Copyright 2005 Gerold Jens Wucherpfennig
//! FDI (cabinet extraction) in Rust: Wine's FDICopy and FDIIsCabinet contract over an abstract
//! Host (the app's callbacks), with a decode-ahead pipeline underneath (msi-rust.md section 11).
//!
//! Every Host method runs on the caller's thread, in Wine's order: notifications, then the file's
//! writes, in CFFILE order. Workers only decode blocks the caller's thread has read. A folder's
//! decoded stream is deterministic, so a file's bytes are stream[offset..offset+len] whether Wine
//! would continue or restart the folder. A failure is kept at the stream position of the frame
//! that failed and reported only when the caller needs a byte past it.

use crate::lzx::{self, Lzx};
use crate::mszip::MsZip;
use crate::qtm::Quantum;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const FDINT_CABINET_INFO: i32 = 0;
pub const FDINT_PARTIAL_FILE: i32 = 1;
pub const FDINT_COPY_FILE: i32 = 2;
pub const FDINT_CLOSE_FILE_INFO: i32 = 3;

pub const FDIERROR_NONE: i32 = 0;
pub const FDIERROR_CABINET_NOT_FOUND: i32 = 1;
pub const FDIERROR_NOT_A_CABINET: i32 = 2;
pub const FDIERROR_UNKNOWN_CABINET_VERSION: i32 = 3;
pub const FDIERROR_CORRUPT_CABINET: i32 = 4;
pub const FDIERROR_ALLOC_FAIL: i32 = 5;
pub const FDIERROR_TARGET_FILE: i32 = 8;
pub const FDIERROR_USER_ABORT: i32 = 11;

pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_BAD_ARGUMENTS: u32 = 160;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;

pub const O_RDONLY_BINARY: i32 = 0x8000;
pub const S_IREAD_IWRITE: i32 = 0x0180;
pub const SEEK_SET: i32 = 0;
pub const SEEK_CUR: i32 = 1;

const MAX_PATH: usize = 260;
const CFHEAD_SIZE: usize = 36;
const CFFOLD_SIZE: usize = 8;
const CFFILE_SIZE: usize = 16;
const CFDATA_SIZE: usize = 8;
const CAB_INPUTMAX: usize = 32768 + 6144;
const FLAG_PREV: u16 = 1;
const FLAG_NEXT: u16 = 2;
const FLAG_RESERVE: u16 = 4;
const CONTINUED_FROM_PREV: u16 = 0xFFFD;
const CONTINUED_TO_NEXT: u16 = 0xFFFE;
const A_EXEC: u16 = 0x40;
/// Wine allocates its decompression state through the app's allocator at the start of FDICopy;
/// so does this, so an allocator that fails there fails at the same place. Later allocations
/// (folder and file tables, strings, decoder windows) use Rust's allocator, where Wine uses the
/// app's; an allocator that fails only at its Nth call fails at a different point here.
const DECOMP_STATE_SIZE: u32 = 0x9a00;
/// A worker hands decoded bytes over in chunks of about this size.
const OUT_CHUNK: usize = 256 << 10;

/// FDINOTIFICATION.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Notification {
    pub cb: i32,
    pub psz1: *mut u8,
    pub psz2: *mut u8,
    pub psz3: *mut u8,
    pub pv: *mut c_void,
    pub hf: isize,
    pub date: u16,
    pub time: u16,
    pub attribs: u16,
    pub set_id: u16,
    pub i_cabinet: u16,
    pub i_folder: u16,
    pub fdie: i32,
}

impl Notification {
    fn zeroed(pv: *mut c_void) -> Self {
        Notification {
            cb: 0,
            psz1: core::ptr::null_mut(),
            psz2: core::ptr::null_mut(),
            psz3: core::ptr::null_mut(),
            pv,
            hf: 0,
            date: 0,
            time: 0,
            attribs: 0,
            set_id: 0,
            i_cabinet: 0,
            i_folder: 0,
            fdie: 0,
        }
    }
}

/// FDICABINETINFO.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CabinetInfo {
    pub cb_cabinet: i32,
    pub c_folders: u16,
    pub c_files: u16,
    pub set_id: u16,
    pub i_cabinet: u16,
    pub f_reserve: i32,
    pub hasprev: i32,
    pub hasnext: i32,
}

/// The app's side of an FDI context. Called on the caller's thread only.
pub trait Host {
    fn alloc(&mut self, cb: u32) -> *mut c_void;
    fn free(&mut self, p: *mut c_void);
    /// name is NUL-terminated.
    fn open(&mut self, name: &mut [u8], oflag: i32, pmode: i32) -> isize;
    fn read(&mut self, hf: isize, buf: &mut [u8]) -> u32;
    fn write(&mut self, hf: isize, buf: &[u8]) -> u32;
    fn close(&mut self, hf: isize) -> i32;
    fn seek(&mut self, hf: isize, dist: i32, kind: i32) -> i32;
    fn notify(&mut self, kind: i32, n: &mut Notification) -> isize;
    /// Wine's set_error: the ERF fields, and SetLastError(err) when err != 0.
    fn set_error(&mut self, oper: i32, err: u32);
    fn set_last_error(&mut self, err: u32);
}

/// Pipeline settings (the face reads them from VMMATE_CABINET_*).
#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Decode workers; 0 decodes on the caller's thread, lazily, as Wine does.
    pub threads: usize,
    /// Largest write callback, bytes; pieces split at multiples of it in the folder's stream
    /// (32768 gives Wine's per-frame writes).
    pub write_max: usize,
    /// Bytes per bulk read of CFDATA.
    pub read_chunk: usize,
    /// Per job: decoded bytes held before its worker waits, and compressed bytes read ahead.
    pub job_out_cap: usize,
    pub job_in_cap: usize,
    /// Cabinets smaller than this (cbCabinet) decode inline.
    pub inline_below: u32,
}

impl Config {
    pub fn for_host() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        let small = cfg!(target_pointer_width = "32");
        Config {
            threads: cores.saturating_sub(1).min(if small { 2 } else { 4 }),
            write_max: lzx::FRAME,
            read_chunk: if small { 256 << 10 } else { 1 << 20 },
            job_out_cap: if small { 2 << 20 } else { 4 << 20 },
            job_in_cap: if small { 1 << 20 } else { 2 << 20 },
            inline_below: 1 << 20,
        }
    }
}

/// Process-wide counters (VMMATE_CABINET_STATS).
#[derive(Default)]
pub struct Stats {
    pub copies: AtomicU64,
    pub fallbacks: AtomicU64,
    pub jobs: AtomicU64,
    pub blocks: AtomicU64,
    pub decoded: AtomicU64,
    pub written: AtomicU64,
    pub write_calls: AtomicU64,
    pub read_calls: AtomicU64,
    pub caller_wait_ns: AtomicU64,
    pub worker_decode_ns: AtomicU64,
    pub inline_blocks: AtomicU64,
}

pub static STATS: Stats = Stats {
    copies: AtomicU64::new(0),
    fallbacks: AtomicU64::new(0),
    jobs: AtomicU64::new(0),
    blocks: AtomicU64::new(0),
    decoded: AtomicU64::new(0),
    written: AtomicU64::new(0),
    write_calls: AtomicU64::new(0),
    read_calls: AtomicU64::new(0),
    caller_wait_ns: AtomicU64::new(0),
    worker_decode_ns: AtomicU64::new(0),
    inline_blocks: AtomicU64::new(0),
};

/// The process totals as one line (VMMATE_CABINET_STATS).
pub fn stats_line() -> String {
    let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
    format!(
        "vmmate-cabinet: copies {} fallbacks {} jobs {} blocks {} decoded {} written {} writes {} reads {} inline_blocks {} worker_decode_ms {} caller_wait_ms {}",
        g(&STATS.copies),
        g(&STATS.fallbacks),
        g(&STATS.jobs),
        g(&STATS.blocks),
        g(&STATS.decoded),
        g(&STATS.written),
        g(&STATS.write_calls),
        g(&STATS.read_calls),
        g(&STATS.inline_blocks),
        g(&STATS.worker_decode_ns) / 1_000_000,
        g(&STATS.caller_wait_ns) / 1_000_000,
    )
}

fn bump(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Ordering::Relaxed);
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// The cabinet's header as Wine's FDI_read_entries reads it.
#[derive(Default)]
struct Entries {
    info: CabinetInfo,
    flags: u16,
    folder_resv: u8,
    block_resv: u8,
    prevname: Option<Vec<u8>>,
    previnfo: Option<Vec<u8>>,
    nextname: Option<Vec<u8>>,
    nextinfo: Option<Vec<u8>>,
}

/// Wine's FDI_read_string: reads 256 bytes (doubling while no NUL), bounded by the cabinet size,
/// then seeks past the string. The result keeps its NUL.
fn read_string(h: &mut dyn Host, hf: isize, cabsize: i32) -> Option<Vec<u8>> {
    let base = h.seek(hf, 0, SEEK_CUR);
    let maxlen = (cabsize as u32).wrapping_sub(base as u32) as usize;
    let mut len = 256usize;
    loop {
        len = len.min(maxlen);
        let mut buf = Vec::new();
        buf.try_reserve_exact(len).ok()?;
        buf.resize(len, 0);
        let got = (h.read(hf, &mut buf) as usize).min(len);
        if got == 0 {
            return None;
        }
        if let Some(n) = buf[..got].iter().position(|&c| c == 0) {
            // the whole read buffer stays, as Wine hands it to the app (psz1 of a notification
            // is at least 256 bytes there; an app may edit the name in place)
            h.seek(hf, base.wrapping_add(n as i32 + 1), SEEK_SET);
            return Some(buf);
        }
        // Wine doubles up to the cabinet's declared size and then searches bytes the read never
        // filled; a short read here is the end of the data, so a longer read cannot find the NUL
        if len == maxlen || got < len {
            return None;
        }
        h.seek(hf, base, SEEK_SET);
        len = len.saturating_mul(2);
    }
}

/// Wine's FDI_read_entries. copy: FDICopy's call (errors set). FDIIsCabinet's call sets no error
/// except where Wine's does too (a missing next-cabinet name).
fn read_entries(h: &mut dyn Host, hf: isize, copy: bool) -> Option<Entries> {
    let mut b = [0u8; CFHEAD_SIZE];
    if h.read(hf, &mut b) as usize != CFHEAD_SIZE || le32(&b, 0) != 0x4643_534d {
        if copy {
            h.set_error(FDIERROR_NOT_A_CABINET, 0);
        }
        return None;
    }
    let mut e = Entries::default();
    let cabsize = le32(&b, 8) as i32;
    e.info.cb_cabinet = cabsize;
    e.info.c_folders = le16(&b, 26);
    e.info.c_files = le16(&b, 28);
    e.info.set_id = le16(&b, 32);
    e.info.i_cabinet = le16(&b, 34);
    let (minor, major) = (b[24], b[25]);
    if major > 1 || (major == 1 && minor > 3) {
        if copy {
            h.set_error(FDIERROR_UNKNOWN_CABINET_VERSION, 0);
        }
        return None;
    }
    e.flags = le16(&b, 30);
    if e.flags & FLAG_RESERVE != 0 {
        let mut r = [0u8; 4];
        if h.read(hf, &mut r) != 4 {
            if copy {
                h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            }
            return None;
        }
        let header_resv = le16(&r, 0);
        e.folder_resv = r[2];
        e.block_resv = r[3];
        if header_resv != 0 && h.seek(hf, i32::from(header_resv), SEEK_CUR) == -1 {
            if copy {
                h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            }
            return None;
        }
    }
    if e.flags & FLAG_PREV != 0 {
        let Some(name) = read_string(h, hf, cabsize) else {
            if copy {
                h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            }
            return None;
        };
        e.prevname = Some(name);
        e.previnfo = read_string(h, hf, cabsize);
    }
    if e.flags & FLAG_NEXT != 0 {
        let Some(name) = read_string(h, hf, cabsize) else {
            h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            return None;
        };
        e.nextname = Some(name);
        e.nextinfo = read_string(h, hf, cabsize);
    }
    e.info.f_reserve = i32::from(e.flags & FLAG_RESERVE != 0);
    e.info.hasprev = i32::from(e.flags & FLAG_PREV != 0);
    e.info.hasnext = i32::from(e.flags & FLAG_NEXT != 0);
    Some(e)
}

/// FDIIsCabinet after the handle check.
pub fn is_cabinet(h: &mut dyn Host, hf: isize, out: &mut CabinetInfo) -> bool {
    match read_entries(h, hf, false) {
        Some(e) => {
            *out = e.info;
            out.hasnext = 0;
            true
        }
        None => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    /// DECR_NOMEMORY: FDIERROR_ALLOC_FAIL.
    NoMemory,
    /// Every other DECR_*: FDIERROR_CORRUPT_CABINET.
    Corrupt,
    /// The app's write callback wrote less than it was given: FDIERROR_TARGET_FILE.
    Write,
}

/// A decoder's init error as Wine maps DECR_*: no memory for the window is FDIERROR_ALLOC_FAIL.
fn init_fail(e: lzx::Error) -> Fail {
    match e {
        lzx::Error::NoMemory => Fail::NoMemory,
        _ => Fail::Corrupt,
    }
}

enum Decoder {
    None,
    Zip(Box<MsZip>),
    Qtm(Box<Quantum>),
    Lzx(Box<Lzx>),
}

impl Decoder {
    /// Wine's per-folder init (cffoldCOMPTYPE_*): an unknown type or window is DECR_DATAFORMAT.
    /// An LZX folder reuses a retired job's decoder from spare (its history buffer is the cost).
    fn new(comp: u16, spare: &Mutex<Vec<Lzx>>) -> Result<Self, Fail> {
        let w = u32::from((comp >> 8) & 0x1f);
        if comp & 0x000f == 3 {
            let reused = spare.lock().unwrap_or_else(|e| e.into_inner()).pop();
            if let Some(mut l) = reused {
                l.reset(w).map_err(init_fail)?;
                return Ok(Decoder::Lzx(Box::new(l)));
            }
        }
        Ok(match comp & 0x000f {
            0 => Decoder::None,
            1 => Decoder::Zip(Box::default()),
            2 => Decoder::Qtm(Box::new(Quantum::new(w).map_err(init_fail)?)),
            3 => Decoder::Lzx(Box::new(Lzx::new(w).map_err(init_fail)?)),
            _ => return Err(Fail::Corrupt),
        })
    }

    fn decode(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), lzx::Error> {
        match self {
            Decoder::None => {
                if input.len() != out.len() {
                    return Err(lzx::Error::IllegalData);
                }
                if out.len() > lzx::FRAME {
                    return Err(lzx::Error::DataFormat);
                }
                out.copy_from_slice(input);
                Ok(())
            }
            Decoder::Zip(z) => z.decode_frame(input, out),
            Decoder::Qtm(q) => q.decode_frame(input, out),
            Decoder::Lzx(l) => l.decode_frame(input, out),
        }
    }
}

/// One CFDATA block as the caller's thread read it, or the read failure in its place.
enum Block {
    Data {
        hdr: [u8; CFDATA_SIZE],
        data: Vec<u8>,
    },
    Fail(Fail),
}

/// Decodes b and appends the frame to out. The checksum is Wine's: over the data, then the two
/// size fields.
fn decode_block(dec: &mut Decoder, b: Block, out: &mut Vec<u8>) -> Result<(), Fail> {
    let (hdr, data) = match b {
        Block::Data { hdr, data } => (hdr, data),
        Block::Fail(f) => return Err(f),
    };
    let csum = le32(&hdr, 0);
    if csum != 0 && csum != crate::cab::checksum(&hdr[4..8], crate::cab::checksum(&data, 0)) {
        return Err(Fail::Corrupt);
    }
    let ulen = usize::from(le16(&hdr, 6));
    let at = out.len();
    out.try_reserve(ulen).map_err(|_| Fail::NoMemory)?;
    out.resize(at + ulen, 0);
    if dec.decode(&data, &mut out[at..]).is_err() {
        out.truncate(at);
        return Err(Fail::Corrupt);
    }
    bump(&STATS.blocks, 1);
    bump(&STATS.decoded, ulen as u64);
    Ok(())
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Runner {
    Free,
    Worker,
    Caller,
}

struct JobState {
    /// Blocks read by the caller's thread, not yet decoded.
    input: VecDeque<Block>,
    in_bytes: usize,
    /// No more speculative input: the folder's cCFData blocks are read, or a read failed. The
    /// caller still reads on demand past it, as Wine does.
    input_parked: bool,
    out: VecDeque<Vec<u8>>,
    out_bytes: usize,
    /// Consumed output buffers, back from the caller for the worker to fill again (a fresh
    /// buffer of this size is a fresh mapping: page faults on every chunk).
    free: Vec<Vec<u8>>,
    /// Decoded bytes produced so far.
    produced: u64,
    /// The stream's failure, at stream position produced.
    fail: Option<Fail>,
    /// The decoder failed to initialise (reported at the job's first use).
    init_fail: Option<Fail>,
    runner: Runner,
    /// The decoder, out of the state while a runner holds it.
    dec: Option<Decoder>,
    /// A worker stops after this many bytes; the caller continues inline past it.
    need: u64,
}

struct Job {
    folder: usize,
    comp: u16,
    st: Mutex<JobState>,
    cv: Condvar,
    admitted: AtomicBool,
}

fn lock(j: &Job) -> MutexGuard<'_, JobState> {
    j.st.lock().unwrap_or_else(|e| e.into_inner())
}

fn wait<'a>(j: &Job, g: MutexGuard<'a, JobState>) -> MutexGuard<'a, JobState> {
    j.cv.wait(g).unwrap_or_else(|e| e.into_inner())
}

struct Shared {
    jobs: Vec<Job>,
    /// The caller's current job: workers look from here on.
    front: AtomicUsize,
    /// Workers waiting for work.
    idle_workers: AtomicUsize,
    spare: Mutex<Vec<Lzx>>,
    cancel: AtomicBool,
    idle: Mutex<()>,
    wake: Condvar,
}

impl Shared {
    /// Wakes idle workers: a job got input or output room.
    fn kick(&self) {
        let _g = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        self.wake.notify_all();
    }

    fn worker(&self, out_cap: usize) {
        while !self.cancel.load(Ordering::Acquire) {
            let front = self.front.load(Ordering::Acquire);
            let picked = self.jobs[front.min(self.jobs.len())..]
                .iter()
                .take_while(|j| j.admitted.load(Ordering::Acquire))
                .find(|j| {
                    let mut st = lock(j);
                    let free = st.runner == Runner::Free
                        && st.fail.is_none()
                        && st.produced < st.need
                        && st.dec.is_some()
                        && !st.input.is_empty()
                        && st.out_bytes < out_cap;
                    if free {
                        st.runner = Runner::Worker;
                    }
                    free
                });
            match picked {
                Some(j) => self.run(j, out_cap),
                None => {
                    let g = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.cancel.load(Ordering::Acquire) {
                        self.idle_workers.fetch_add(1, Ordering::AcqRel);
                        let _ = self.wake.wait_timeout(g, Duration::from_millis(20));
                        self.idle_workers.fetch_sub(1, Ordering::AcqRel);
                    }
                }
            }
        }
    }

    fn run(&self, j: &Job, out_cap: usize) {
        let mut st = lock(j);
        let Some(mut dec) = st.dec.take() else {
            st.runner = Runner::Free;
            return;
        };
        let mut chunk = st.free.pop().unwrap_or_default();
        chunk.clear();
        if chunk.capacity() < OUT_CHUNK + lzx::FRAME
            && chunk.try_reserve_exact(OUT_CHUNK + lzx::FRAME).is_err()
        {
            st.dec = Some(dec);
            st.runner = Runner::Free;
            j.cv.notify_all();
            return;
        }
        while !self.cancel.load(Ordering::Acquire) && st.fail.is_none() {
            if st.produced + chunk.len() as u64 >= st.need {
                break;
            }
            // a worker keeps its job to the end of the stream it needs, waiting for room or input
            // (the caller's thread tops both up as it consumes)
            if st.out_bytes >= out_cap {
                st = wait(j, st);
                continue;
            }
            let Some(b) = st.input.pop_front() else {
                if st.input_parked {
                    break;
                }
                if !chunk.is_empty() {
                    st.push_out(std::mem::take(&mut chunk));
                    chunk = st.free.pop().unwrap_or_default();
                    chunk.clear();
                }
                j.cv.notify_all();
                st = wait(j, st);
                continue;
            };
            if let Block::Data { data, .. } = &b {
                st.in_bytes -= data.len();
            }
            j.cv.notify_all();
            drop(st);
            let t = Instant::now();
            let r = decode_block(&mut dec, b, &mut chunk);
            bump(&STATS.worker_decode_ns, t.elapsed().as_nanos() as u64);
            st = lock(j);
            if r.is_err() || chunk.len() >= OUT_CHUNK {
                st.push_out(std::mem::take(&mut chunk));
                j.cv.notify_all();
                chunk = st.free.pop().unwrap_or_default();
                chunk.clear();
            }
            if let Err(f) = r {
                st.fail = Some(f);
            }
        }
        st.push_out(chunk);
        st.dec = Some(dec);
        st.runner = Runner::Free;
        j.cv.notify_all();
    }
}

impl JobState {
    fn push_out(&mut self, c: Vec<u8>) {
        if c.is_empty() {
            return;
        }
        self.produced += c.len() as u64;
        self.out_bytes += c.len();
        self.out.push_back(c);
    }
}

/// The caller's view of one job's CFDATA: where the next block starts, and a carry buffer of
/// bytes read but not yet parsed.
struct Reader {
    next: u32,
    blocks: u32,
    max_blocks: u32,
    buf: Vec<u8>,
    buf_at: u32,
    eof: bool,
    /// Where the next folder's data (or the cabinet) starts: bulk reads stop there.
    limit: u32,
}

struct Ctx<'a> {
    h: &'a mut dyn Host,
    cabhf: isize,
    /// The handle's position as far as this code knows.
    hpos: Option<u32>,
    block_resv: u8,
    cfg: Config,
}

impl Ctx<'_> {
    /// Reads at least want more bytes into r.buf (fewer at EOF): one bulk read of read_chunk
    /// bytes, or more when a block needs it.
    fn fill(&mut self, r: &mut Reader, want: usize) {
        let end = r.buf_at.wrapping_add(r.buf.len() as u32);
        if self.hpos != Some(end) {
            let p = self.h.seek(self.cabhf, end as i32, SEEK_SET);
            if p as u32 != end {
                self.hpos = None;
                r.eof = true;
                return;
            }
            self.hpos = Some(end);
        }
        let n = want.max(
            self.cfg
                .read_chunk
                .min(r.limit.saturating_sub(end) as usize),
        );
        let at = r.buf.len();
        if r.buf.try_reserve(n).is_err() {
            r.eof = true;
            return;
        }
        r.buf.resize(at + n, 0);
        let mut got = 0usize;
        while got < want {
            bump(&STATS.read_calls, 1);
            let k = self.h.read(self.cabhf, &mut r.buf[at + got..at + n]) as usize;
            if k == 0 || k > n - got {
                r.eof = true;
                break;
            }
            got += k;
        }
        r.buf.truncate(at + got);
        self.hpos = Some(end.wrapping_add(got as u32));
    }

    /// Makes len bytes from buffer offset at available, dropping the consumed front first when it
    /// has to read (so the buffer moves once per bulk read, not once per block).
    fn ensure(&mut self, r: &mut Reader, at: usize, len: usize) -> bool {
        if r.buf.len() - at >= len {
            return true;
        }
        if r.eof {
            return false;
        }
        if at > 0 {
            r.buf.drain(..at);
            r.buf_at = r.buf_at.wrapping_add(at as u32);
        }
        self.fill(r, len - r.buf.len());
        r.buf.len() >= len
    }

    /// The next CFDATA block of r, as Wine's fdi_decomp reads it: a short header or data, an
    /// input over CAB_INPUTMAX, or a zero-size continuation block (this path never serves a
    /// cabinet set) is DECR_INPUT.
    fn next_block(&mut self, r: &mut Reader) -> Block {
        let hdr_len = CFDATA_SIZE + usize::from(self.block_resv);
        let off = r.next.wrapping_sub(r.buf_at) as usize;
        if off >= r.buf.len() {
            r.buf.clear();
            r.buf_at = r.next;
        }
        let at = r.next.wrapping_sub(r.buf_at) as usize;
        if !self.ensure(r, at, hdr_len) {
            return Block::Fail(Fail::Corrupt);
        }
        let at = r.next.wrapping_sub(r.buf_at) as usize;
        let mut hdr = [0u8; CFDATA_SIZE];
        hdr.copy_from_slice(&r.buf[at..at + CFDATA_SIZE]);
        let clen = usize::from(le16(&hdr, 4));
        if clen > CAB_INPUTMAX || le16(&hdr, 6) == 0 {
            return Block::Fail(Fail::Corrupt);
        }
        if !self.ensure(r, at, hdr_len + clen) {
            return Block::Fail(Fail::Corrupt);
        }
        let at = r.next.wrapping_sub(r.buf_at) as usize;
        let mut data = Vec::new();
        if data.try_reserve_exact(clen).is_err() {
            return Block::Fail(Fail::NoMemory);
        }
        data.extend_from_slice(&r.buf[at + hdr_len..at + hdr_len + clen]);
        r.next = r.next.wrapping_add((hdr_len + clen) as u32);
        r.blocks += 1;
        Block::Data { hdr, data }
    }
}

/// The caller's cursor in one job's stream.
#[derive(Default)]
struct Cursor {
    /// Stream bytes consumed (Wine's CAB(offset) within the folder).
    pos: u64,
    cur: Vec<u8>,
    cur_at: usize,
}

enum Took {
    Done,
    Fail(Fail),
}

struct Pipeline<'a> {
    shared: Arc<Shared>,
    readers: Vec<Reader>,
    ctx: Ctx<'a>,
}

impl Pipeline<'_> {
    /// Admits jobs front..front+threads+1 (making their decoders) and reads ahead: input for the
    /// front job, then for the first later job short of input.
    fn pump(&mut self, front: usize) {
        let shared = Arc::clone(&self.shared);
        shared.front.store(front, Ordering::Release);
        let last = (front + self.ctx.cfg.threads + 1).min(shared.jobs.len());
        let mut fed_other = false;
        for i in front..last {
            let j = &shared.jobs[i];
            if !j.admitted.load(Ordering::Acquire) {
                let mut st = lock(j);
                match Decoder::new(j.comp, &shared.spare) {
                    Ok(d) => st.dec = Some(d),
                    Err(f) => st.init_fail = Some(f),
                }
                drop(st);
                j.admitted.store(true, Ordering::Release);
                let _g = shared.idle.lock().unwrap_or_else(|e| e.into_inner());
                shared.wake.notify_all();
            }
            if i != front && (fed_other || self.ctx.cfg.threads == 0) {
                continue;
            }
            let st = lock(j);
            if st.input_parked
                || st.fail.is_some()
                || st.init_fail.is_some()
                || st.in_bytes >= self.ctx.cfg.job_in_cap
            {
                continue;
            }
            if i != front && st.produced >= st.need {
                continue;
            }
            drop(st);
            let r = &mut self.readers[i];
            let mut batch = Vec::new();
            let mut bytes = 0usize;
            let mut parked = false;
            while bytes < self.ctx.cfg.read_chunk {
                if r.blocks >= r.max_blocks {
                    parked = true;
                    break;
                }
                let b = self.ctx.next_block(r);
                match &b {
                    Block::Data { data, .. } => bytes += data.len(),
                    Block::Fail(_) => parked = true,
                }
                batch.push(b);
                if parked {
                    break;
                }
            }
            let mut st = lock(j);
            st.in_bytes += bytes;
            st.input.extend(batch);
            st.input_parked = parked;
            j.cv.notify_all();
            drop(st);
            shared.kick();
            if i != front {
                fed_other = true;
            }
        }
    }

    /// Ends job ji after its last planned file: stops its worker, drops its buffers and keeps
    /// its LZX decoder for a later folder.
    fn retire(&mut self, ji: usize) {
        let shared = Arc::clone(&self.shared);
        let j = &shared.jobs[ji];
        let mut st = lock(j);
        st.need = 0;
        st.input_parked = true;
        j.cv.notify_all();
        while st.runner == Runner::Worker {
            st = wait(j, st);
        }
        // after the worker stopped: its last chunk lands in out first, and goes with the rest
        st.input.clear();
        st.in_bytes = 0;
        st.out.clear();
        st.out_bytes = 0;
        st.free.clear();
        if let Some(Decoder::Lzx(l)) = st.dec.take() {
            let mut spare = shared.spare.lock().unwrap_or_else(|e| e.into_inner());
            if spare.len() <= self.ctx.cfg.threads + 1 {
                spare.push(*l);
            }
        }
        self.readers[ji].buf = Vec::new();
    }

    /// Consumes n stream bytes of job ji, handing each piece and its stream position to sink.
    fn take(
        &mut self,
        ji: usize,
        c: &mut Cursor,
        mut n: u64,
        sink: &mut dyn FnMut(&mut Ctx<'_>, u64, &[u8]) -> bool,
    ) -> Took {
        let shared = Arc::clone(&self.shared);
        let j = &shared.jobs[ji];
        let threads = self.ctx.cfg.threads;
        let (mut pumped, mut yielded) = (false, false);
        while n > 0 {
            if c.cur_at < c.cur.len() {
                let k = ((c.cur.len() - c.cur_at) as u64).min(n) as usize;
                if !sink(&mut self.ctx, c.pos, &c.cur[c.cur_at..c.cur_at + k]) {
                    return Took::Fail(Fail::Write);
                }
                c.cur_at += k;
                c.pos += k as u64;
                n -= k as u64;
                continue;
            }
            let mut st = lock(j);
            if let Some(chunk) = st.out.pop_front() {
                let was_full = st.out_bytes >= self.ctx.cfg.job_out_cap;
                st.out_bytes -= chunk.len();
                if was_full {
                    j.cv.notify_all();
                }
                let old = std::mem::replace(&mut c.cur, chunk);
                if old.capacity() >= OUT_CHUNK && st.free.len() < 4 {
                    st.free.push(old);
                }
                let top_up =
                    threads > 0 && !st.input_parked && st.in_bytes < self.ctx.cfg.job_in_cap / 2;
                drop(st);
                if was_full {
                    shared.kick();
                }
                if top_up {
                    self.pump(ji);
                }
                c.cur_at = 0;
                (pumped, yielded) = (false, false);
                continue;
            }
            if let Some(f) = st.fail {
                return Took::Fail(f);
            }
            if st.runner == Runner::Free && threads > 0 {
                // keep the job's input topped up so a worker can run ahead of the caller
                if !pumped && !st.input_parked && st.in_bytes < self.ctx.cfg.job_in_cap / 2 {
                    drop(st);
                    self.pump(ji);
                    pumped = true;
                    continue;
                }
                // an idle worker takes it rather than the caller (the caller decodes when every
                // worker is busy, so the job never waits on the budget or a busy pool)
                if !yielded
                    && !st.input.is_empty()
                    && st.produced < st.need
                    && shared.idle_workers.load(Ordering::Acquire) > 0
                {
                    yielded = true;
                    shared.kick();
                    let t = Instant::now();
                    let (g, _) =
                        j.cv.wait_timeout_while(st, Duration::from_micros(500), |s| {
                            s.runner == Runner::Free
                        })
                        .unwrap_or_else(|e| e.into_inner());
                    drop(g);
                    bump(&STATS.caller_wait_ns, t.elapsed().as_nanos() as u64);
                    continue;
                }
            }
            if st.runner == Runner::Free {
                // nobody decodes it: the caller does, one block, reading it on demand
                let Some(mut dec) = st.dec.take() else {
                    return Took::Fail(Fail::Corrupt);
                };
                st.runner = Runner::Caller;
                let queued = st.input.pop_front();
                if let Some(Block::Data { data, .. }) = &queued {
                    st.in_bytes -= data.len();
                }
                drop(st);
                let b = queued.unwrap_or_else(|| self.ctx.next_block(&mut self.readers[ji]));
                let mut out = std::mem::take(&mut c.cur);
                out.clear();
                c.cur_at = 0;
                let r = decode_block(&mut dec, b, &mut out);
                bump(&STATS.inline_blocks, 1);
                let mut st = lock(j);
                st.push_out(out);
                if let Err(f) = r {
                    st.fail = Some(f);
                }
                st.dec = Some(dec);
                st.runner = Runner::Free;
                continue;
            }
            // a worker runs it: feed it, then wait for output, a failure, a stop, or a request
            // for input
            let starving = st.input.is_empty() && !st.input_parked;
            drop(st);
            if starving {
                self.pump(ji);
            }
            let t = Instant::now();
            let mut st = lock(j);
            while st.out.is_empty()
                && st.fail.is_none()
                && st.runner == Runner::Worker
                && !(st.input.is_empty() && !st.input_parked)
            {
                st = wait(j, st);
            }
            drop(st);
            bump(&STATS.caller_wait_ns, t.elapsed().as_nanos() as u64);
        }
        Took::Done
    }
}

pub enum CopyResult {
    Done(bool),
    /// A cabinet set: the caller hands the call to Wine's FDICopy (nothing notified yet).
    Fallback,
}

struct FileEntry {
    length: u32,
    offset: u32,
    index: u16,
    time: u16,
    date: u16,
    attribs: u16,
    name: Vec<u8>,
}

/// FDICopy after the handle check. cabinet and path are the caller's strings without their NUL
/// (None for NULL); path_ptr goes back as psz3 of fdintCABINET_INFO.
pub fn copy(
    h: &mut dyn Host,
    cabinet: Option<&[u8]>,
    path: Option<&[u8]>,
    path_ptr: *mut u8,
    pv: *mut c_void,
    cfg: Config,
) -> CopyResult {
    bump(&STATS.copies, 1);
    let state = h.alloc(DECOMP_STATE_SIZE);
    if state.is_null() {
        h.set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return CopyResult::Done(false);
    }
    let r = copy_cabinet(h, cabinet, path, path_ptr, pv, cfg);
    h.free(state);
    r
}

fn copy_cabinet(
    h: &mut dyn Host,
    cabinet: Option<&[u8]>,
    path: Option<&[u8]>,
    path_ptr: *mut u8,
    pv: *mut c_void,
    cfg: Config,
) -> CopyResult {
    let p = path.unwrap_or_default();
    let c = cabinet.unwrap_or_default();
    if p.len() + c.len() + 3 > MAX_PATH {
        h.set_error(FDIERROR_CABINET_NOT_FOUND, ERROR_FILE_NOT_FOUND);
        return CopyResult::Done(false);
    }
    let mut full = Vec::with_capacity(p.len() + c.len() + 1);
    full.extend_from_slice(p);
    full.extend_from_slice(c);
    full.push(0);
    let cabhf = h.open(&mut full, O_RDONLY_BINARY, S_IREAD_IWRITE);
    if cabhf == -1 {
        h.set_error(FDIERROR_CABINET_NOT_FOUND, 0);
        h.set_last_error(ERROR_FILE_NOT_FOUND);
        return CopyResult::Done(false);
    }
    let Some(mut e) = read_entries(h, cabhf, true) else {
        h.close(cabhf);
        return CopyResult::Done(false);
    };
    if e.flags & (FLAG_PREV | FLAG_NEXT) != 0 {
        h.close(cabhf);
        bump(&STATS.fallbacks, 1);
        return CopyResult::Fallback;
    }
    let ok = copy_files(h, cabhf, &mut e, path_ptr, pv, cfg);
    h.close(cabhf);
    CopyResult::Done(ok)
}

fn str_or_empty(s: &mut Option<Vec<u8>>, empty: &mut u8) -> *mut u8 {
    match s {
        Some(v) => v.as_mut_ptr(),
        None => empty,
    }
}

fn copy_files(
    h: &mut dyn Host,
    cabhf: isize,
    e: &mut Entries,
    path_ptr: *mut u8,
    pv: *mut c_void,
    cfg: Config,
) -> bool {
    let (mut empty1, mut empty2) = (0u8, 0u8);
    let mut n = Notification::zeroed(pv);
    n.set_id = e.info.set_id;
    n.i_cabinet = e.info.i_cabinet;
    n.psz1 = str_or_empty(&mut e.nextname, &mut empty1);
    n.psz2 = str_or_empty(&mut e.nextinfo, &mut empty2);
    n.psz3 = path_ptr;
    if h.notify(FDINT_CABINET_INFO, &mut n) == -1 {
        h.set_error(FDIERROR_USER_ABORT, 0);
        return false;
    }
    let mut folders = Vec::new();
    for _ in 0..e.info.c_folders {
        let mut b = [0u8; CFFOLD_SIZE];
        if h.read(cabhf, &mut b) as usize != CFFOLD_SIZE {
            h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            return false;
        }
        if e.folder_resv > 0 {
            h.seek(cabhf, i32::from(e.folder_resv), SEEK_CUR);
        }
        folders.push((le32(&b, 0), le16(&b, 4), le16(&b, 6)));
    }
    let mut files = Vec::new();
    for _ in 0..e.info.c_files {
        let mut b = [0u8; CFFILE_SIZE];
        if h.read(cabhf, &mut b) as usize != CFFILE_SIZE {
            h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            return false;
        }
        let Some(name) = read_string(h, cabhf, e.info.cb_cabinet) else {
            h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            return false;
        };
        files.push(FileEntry {
            length: le32(&b, 0),
            offset: le32(&b, 4),
            index: le16(&b, 8),
            date: le16(&b, 10),
            time: le16(&b, 12),
            attribs: le16(&b, 14),
            name,
        });
    }

    // The visits: a file goes to the open job of its folder unless its offset is behind that
    // job's end, where Wine would reset the folder; then it opens a new job.
    let mut jobs: Vec<Job> = Vec::new();
    let mut readers = Vec::new();
    let mut file_job = Vec::with_capacity(files.len());
    let mut open: Vec<Option<(usize, u64)>> = vec![None; folders.len()];
    let mut needs: Vec<u64> = Vec::new();
    for f in &files {
        if f.index & CONTINUED_FROM_PREV == CONTINUED_FROM_PREV || folders.is_empty() {
            file_job.push(None);
            continue;
        }
        // Wine's folder: the last one for CONTINUED_TO_NEXT, else the index clamped to the last
        let fi = if f.index & CONTINUED_TO_NEXT == CONTINUED_TO_NEXT {
            folders.len() - 1
        } else {
            usize::from(f.index).min(folders.len() - 1)
        };
        let end = u64::from(f.offset) + u64::from(f.length);
        let ji = match open[fi] {
            Some((ji, cur)) if u64::from(f.offset) >= cur => ji,
            _ => {
                let (off, nb, comp) = folders[fi];
                jobs.push(Job {
                    folder: fi,
                    comp,
                    st: Mutex::new(JobState {
                        input: VecDeque::new(),
                        in_bytes: 0,
                        input_parked: false,
                        out: VecDeque::new(),
                        out_bytes: 0,
                        free: Vec::new(),
                        produced: 0,
                        fail: None,
                        init_fail: None,
                        runner: Runner::Free,
                        dec: None,
                        need: 0,
                    }),
                    cv: Condvar::new(),
                    admitted: AtomicBool::new(false),
                });
                needs.push(0);
                let limit = folders
                    .iter()
                    .map(|f| f.0)
                    .filter(|&o| o > off)
                    .min()
                    .unwrap_or(e.info.cb_cabinet as u32);
                readers.push(Reader {
                    next: off,
                    blocks: 0,
                    max_blocks: u32::from(nb),
                    buf: Vec::new(),
                    buf_at: off,
                    eof: false,
                    limit,
                });
                jobs.len() - 1
            }
        };
        needs[ji] = needs[ji].max(end);
        open[fi] = Some((ji, needs[ji]));
        file_job.push(Some(ji));
    }
    for (j, need) in jobs.iter().zip(&needs) {
        lock(j).need = *need;
    }
    bump(&STATS.jobs, jobs.len() as u64);

    let threads = if e.info.cb_cabinet as u32 >= cfg.inline_below {
        cfg.threads
    } else {
        0
    };
    let shared = Arc::new(Shared {
        jobs,
        front: AtomicUsize::new(0),
        idle_workers: AtomicUsize::new(0),
        spare: Mutex::new(Vec::new()),
        cancel: AtomicBool::new(false),
        idle: Mutex::new(()),
        wake: Condvar::new(),
    });
    let ctx = Ctx {
        h,
        cabhf,
        hpos: None,
        block_resv: e.block_resv,
        cfg: Config { threads, ..cfg },
    };
    let mut pl = Pipeline {
        shared: Arc::clone(&shared),
        readers,
        ctx,
    };

    std::thread::scope(|s| {
        for _ in 0..threads {
            let sh = Arc::clone(&shared);
            let cap = cfg.job_out_cap;
            if std::thread::Builder::new()
                .spawn_scoped(s, move || sh.worker(cap))
                .is_err()
            {
                break;
            }
        }
        let ok = files_loop(&mut pl, &files, &file_job, e, pv);
        shared.cancel.store(true, Ordering::Release);
        for j in &shared.jobs {
            let _g = lock(j);
            j.cv.notify_all();
        }
        let _g = shared.idle.lock().unwrap_or_else(|e| e.into_inner());
        shared.wake.notify_all();
        ok
    })
}

fn files_loop(
    pl: &mut Pipeline<'_>,
    files: &[FileEntry],
    file_job: &[Option<usize>],
    e: &mut Entries,
    pv: *mut c_void,
) -> bool {
    let mut cursors: Vec<Option<Cursor>> = (0..pl.shared.jobs.len()).map(|_| None).collect();
    // the job the caller reads now: Wine's CAB(current) and CAB(offset), per folder visit
    let mut current: Option<usize> = None;
    let mut last_planned = vec![usize::MAX; pl.shared.jobs.len()];
    for (k, ji) in file_job.iter().enumerate() {
        if let Some(ji) = ji {
            last_planned[*ji] = k;
        }
    }
    let mut retire_after: Vec<Vec<usize>> = vec![Vec::new(); files.len()];
    for (ji, &k) in last_planned.iter().enumerate() {
        if k != usize::MAX {
            retire_after[k].push(ji);
        }
    }
    let mut retired = vec![false; pl.shared.jobs.len()];
    for (k, f) in files.iter().enumerate() {
        // jobs whose last planned file is behind us end here, whether the app took that file or
        // skipped it (a skipped job would otherwise keep its worker and buffers to the end)
        for &ji in k.checked_sub(1).map_or(&[][..], |p| &retire_after[p][..]) {
            if !retired[ji] {
                pl.retire(ji);
                retired[ji] = true;
                cursors[ji] = None;
            }
        }
        let mut name = f.name.clone();
        if f.index & CONTINUED_FROM_PREV == CONTINUED_FROM_PREV {
            let mut n = Notification::zeroed(pv);
            let (mut e1, mut e2) = (0u8, 0u8);
            n.psz1 = name.as_mut_ptr();
            n.psz2 = str_or_empty(&mut e.prevname, &mut e1);
            n.psz3 = str_or_empty(&mut e.previnfo, &mut e2);
            if pl.ctx.h.notify(FDINT_PARTIAL_FILE, &mut n) == -1 {
                pl.ctx.h.set_error(FDIERROR_USER_ABORT, 0);
                return false;
            }
            continue;
        }
        let mut n = Notification::zeroed(pv);
        n.psz1 = name.as_mut_ptr();
        n.cb = f.length as i32;
        n.date = f.date;
        n.time = f.time;
        n.attribs = f.attribs;
        n.i_folder = f.index;
        let filehf = pl.ctx.h.notify(FDINT_COPY_FILE, &mut n);
        if filehf == -1 {
            pl.ctx.h.set_error(FDIERROR_USER_ABORT, 0);
            return false;
        }
        if filehf == 0 {
            continue;
        }
        let Some(planned) = file_job[k] else {
            // no folder: Wine dereferences a NULL folder here
            pl.ctx.h.set_error(FDIERROR_CORRUPT_CABINET, 0);
            pl.ctx.h.close(filehf);
            return false;
        };
        // Keep reading the current job when it is this folder and not past the offset (the app
        // skipped the files that made the plan open a new job); else the planned one.
        let fi = pl.shared.jobs[planned].folder;
        let ji = match current {
            Some(c)
                if !retired[c]
                    && pl.shared.jobs[c].folder == fi
                    && cursors[c]
                        .as_ref()
                        .is_some_and(|cur| cur.pos <= u64::from(f.offset)) =>
            {
                c
            }
            _ => planned,
        };
        current = Some(ji);
        pl.pump(ji);
        if cursors[ji].is_none() {
            if let Some(fail) = lock(&pl.shared.jobs[ji]).init_fail {
                fail_error(pl.ctx.h, fail);
                pl.ctx.h.close(filehf);
                return false;
            }
            cursors[ji] = Some(Cursor::default());
        }
        let mut c = cursors[ji].take().expect("the job's cursor");
        debug_assert!(
            c.pos <= u64::from(f.offset),
            "a visit never goes back in its stream"
        );
        if u64::from(f.offset) > c.pos {
            let skip = u64::from(f.offset) - c.pos;
            if let Took::Fail(fail) = pl.take(ji, &mut c, skip, &mut |_, _, _| true) {
                fail_error(pl.ctx.h, fail);
                pl.ctx.h.close(filehf);
                return false;
            }
        }
        let write_max = pl.ctx.cfg.write_max.max(1) as u64;
        let r = pl.take(
            ji,
            &mut c,
            u64::from(f.length),
            &mut |ctx, mut pos, mut piece| {
                while !piece.is_empty() {
                    let k = (write_max - pos % write_max).min(piece.len() as u64) as usize;
                    bump(&STATS.write_calls, 1);
                    bump(&STATS.written, k as u64);
                    // a short or failed write ends the file: Windows' FDIERROR_TARGET_FILE (Wine
                    // 11.18 ignores the count; fdi.c fdi_decomp)
                    if ctx.h.write(filehf, &piece[..k]) as usize != k {
                        return false;
                    }
                    piece = &piece[k..];
                    pos += k as u64;
                }
                true
            },
        );
        cursors[ji] = Some(c);
        let mut n = Notification::zeroed(pv);
        n.psz1 = name.as_mut_ptr();
        n.hf = filehf;
        n.cb = i32::from(f.attribs & A_EXEC != 0);
        n.date = f.date;
        n.time = f.time;
        n.attribs = f.attribs;
        n.i_folder = f.index;
        pl.ctx.h.notify(FDINT_CLOSE_FILE_INFO, &mut n);
        if let Took::Fail(fail) = r {
            fail_error(pl.ctx.h, fail);
            return false;
        }
    }
    true
}

fn fail_error(h: &mut dyn Host, f: Fail) {
    match f {
        Fail::NoMemory => h.set_error(FDIERROR_ALLOC_FAIL, ERROR_NOT_ENOUGH_MEMORY),
        Fail::Corrupt => h.set_error(FDIERROR_CORRUPT_CABINET, 0),
        Fail::Write => h.set_error(FDIERROR_TARGET_FILE, 0),
    }
}

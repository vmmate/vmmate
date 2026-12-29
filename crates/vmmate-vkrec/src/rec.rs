// SPDX-License-Identifier: LGPL-2.1-or-later
//! The PE side's state machine: what each winevulkan unix call does with the switch on
//! (docs/designs/vk-batch.md 3.3).
//!
//! Per command buffer a [`CbState`] hangs off a field the glue adds to Wine's PE struct
//! `VkCommandBuffer_T` (its offset is [`Host::state_off`]). Vulkan requires external synchronisation of
//! a command buffer, so a state is only ever touched by the thread recording it and takes no lock; the
//! process-wide counters are atomics bumped once per End or discard, not per command.

use crate::arena::{self, Alloc, Chunk, Pool};
use crate::cmds::{
    BEGIN_RESULT, CMDS, END_RESULT, EXTRA_CBS, FREE_BUFFERS, FREE_COUNT, KINDS, RESET_POOL,
    UNIX_COUNT,
};
use crate::desc::{Cmd, Kind, Reason};
use crate::record;
use crate::replay::{MAX_CHUNKS, NO_TAIL, OP_REPLAY, OP_STATS, ReplayParams, STATS};
use core::ffi::{c_char, c_void};
use core::fmt::Write;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Wine's `__wine_unix_call` for winevulkan (the glue's `WINE_UNIX_CALL`).
pub type UnixCall = unsafe extern "C" fn(u32, *mut c_void) -> u32;
/// One NUL-terminated line to the engine log.
pub type Log = unsafe extern "C" fn(*const c_char);
/// A monotonic millisecond clock.
pub type NowMs = unsafe extern "C" fn() -> u64;

/// What the glue lends the recorder.
#[derive(Clone, Copy)]
pub struct Host {
    pub alloc: Alloc,
    pub unix_call: UnixCall,
    pub log: Option<Log>,
    pub now_ms: Option<NowMs>,
    /// Offset of the recorder's pointer in Wine's PE `struct VkCommandBuffer_T`.
    pub state_off: usize,
    /// Offset of the `struct list command_buffers` head in Wine's PE `struct vk_command_pool`.
    pub pool_list_off: usize,
    /// Offset of the `struct list pool_link` in `struct VkCommandBuffer_T`.
    pub pool_link_off: usize,
    /// The glue's unix entry `unix_vmmate_vkrec_replay`.
    pub replay_id: u32,
}

/// `VMMATE_VK_BATCH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    /// `count`: count what would be recorded and what would fall back; batch nothing.
    Count = 1,
    /// `1`: record and replay.
    Batch = 2,
}

impl Mode {
    /// The switch's value (None: unset). `1` batches, `count` counts, anything else is off (`2` is
    /// VK1b's and stays off here).
    pub fn parse(v: Option<&[u8]>) -> Mode {
        match v {
            Some(b"1") => Mode::Batch,
            Some(b"count") => Mode::Count,
            _ => Mode::Off,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Count => "count",
            Mode::Batch => "batch",
        }
    }
}

/// One command buffer's recording.
#[repr(C)]
pub struct CbState {
    head: *mut Chunk,
    tail: *mut Chunk,
    /// Chunks in the list (capped at the replay's [`MAX_CHUNKS`]).
    chunks: usize,
    recording: bool,
    /// A replay of this buffer is running (a debug callback from inside it may record into the same
    /// buffer: such calls go direct, outside-voice review finding 6).
    replaying: bool,
    cmds: u64,
    rec: u64,
    fallback: u64,
    bytes: u64,
}

/// Process-wide counters (relaxed; per-second and per-frame summaries only).
#[repr(align(128))]
#[derive(Default)]
pub struct Counters {
    /// Every `vkCmd*` call.
    pub cmds: AtomicU64,
    /// Recorded (in `count` mode: recordable).
    pub rec: AtomicU64,
    /// Fallen back (in `count` mode: static fallbacks).
    pub fallback: AtomicU64,
    /// Replay unix calls.
    pub replays: AtomicU64,
    /// Record bytes.
    pub arena_bytes: AtomicU64,
    /// vkQueuePresentKHR calls.
    pub present: AtomicU64,
    /// Replays the unix side stopped early.
    pub bad: AtomicU64,
    pub reasons: [AtomicU64; Reason::COUNT],
}

impl Counters {
    fn values(&self) -> [u64; STATS] {
        [
            self.cmds.load(Relaxed),
            self.rec.load(Relaxed),
            self.fallback.load(Relaxed),
            self.replays.load(Relaxed),
            self.arena_bytes.load(Relaxed),
            self.present.load(Relaxed),
        ]
    }
}

pub struct Recorder {
    host: Host,
    mode: Mode,
    bstats: bool,
    pub pool: Pool,
    pub ctr: Counters,
    log_at: AtomicU64,
    logged: [AtomicU64; STATS],
    logged_reasons: [AtomicU64; Reason::COUNT],
    pushed: [AtomicU64; STATS],
    max_chunks: usize,
}

const VK_ERROR_UNKNOWN: i32 = -13;
const STATUS_SUCCESS: u32 = 0;
const VK_SUCCESS: i32 = 0;

impl Recorder {
    /// `bstats`: `VMMATE_BOUNDARY_STATS=1` (hand the counters to the unix side once per present).
    pub fn new(host: Host, mode: Mode, bstats: bool) -> Self {
        // SAFETY: the glue's clock.
        let now = host.now_ms.map_or(0, |f| unsafe { f() });
        Recorder {
            host,
            mode,
            bstats,
            pool: Pool::new(),
            ctr: Counters::default(),
            log_at: AtomicU64::new(now),
            logged: Default::default(),
            logged_reasons: Default::default(),
            pushed: Default::default(),
            max_chunks: MAX_CHUNKS,
        }
    }

    /// Lowers the per-buffer chunk cap (tests: the real one, 65,536 chunks, is 4 GiB).
    #[doc(hidden)]
    pub fn set_max_chunks(&mut self, n: usize) {
        self.max_chunks = n.min(MAX_CHUNKS);
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The glue's unix call entry: what `UNIX_CALL(code, params)` does with the switch on.
    ///
    /// # Safety
    /// `params` is the params struct winevulkan built for unix call `id`.
    pub unsafe fn call(&self, id: u32, params: *mut c_void) -> u32 {
        let kind = KINDS.get(id as usize).copied().unwrap_or(Kind::Direct);
        // SAFETY: (all arms) params is id's params struct (caller).
        unsafe {
            match (self.mode, kind) {
                (Mode::Off, _) | (_, Kind::Direct) => self.direct(id, params),
                (_, Kind::Present) => {
                    self.ctr.present.fetch_add(1, Relaxed);
                    self.tick();
                    self.direct(id, params)
                }
                (Mode::Count, Kind::Record(_)) => {
                    self.ctr.cmds.fetch_add(1, Relaxed);
                    self.ctr.rec.fetch_add(1, Relaxed);
                    self.direct(id, params)
                }
                (Mode::Count, Kind::Fallback(r)) => {
                    self.ctr.cmds.fetch_add(1, Relaxed);
                    self.ctr.fallback.fetch_add(1, Relaxed);
                    self.ctr.reasons[r as usize].fetch_add(1, Relaxed);
                    self.direct(id, params)
                }
                (Mode::Count, _) => self.direct(id, params),
                (Mode::Batch, Kind::Record(i)) => self.record(id, &CMDS[i as usize], params),
                (Mode::Batch, Kind::Fallback(r)) => self.fallback(id, r, params),
                (Mode::Batch, Kind::Begin) => self.begin(id, params),
                (Mode::Batch, Kind::End) => self.end(id, params),
                (Mode::Batch, Kind::Reset) => {
                    let st = self.state(params);
                    if !st.is_null() {
                        self.discard(st);
                        (*st).recording = false;
                    }
                    self.direct(id, params)
                }
                (Mode::Batch, Kind::Free) => self.free(id, params),
                (Mode::Batch, Kind::ResetPool) => self.reset_pool(id, params),
            }
        }
    }

    unsafe fn direct(&self, id: u32, params: *mut c_void) -> u32 {
        // SAFETY: Wine's own unix call with its own params.
        unsafe { (self.host.unix_call)(id, params) }
    }

    /// The slot of the recorder's pointer in the command buffer that is the first member of params.
    unsafe fn slot(&self, params: *mut c_void) -> *mut *mut CbState {
        // SAFETY: every command-buffer call's params start with its VkCommandBuffer (generated shape).
        unsafe { self.slot_of(params.cast::<*mut u8>().read()) }
    }

    /// The slot of the recorder's pointer in Wine's PE command buffer `cb` (null for null).
    unsafe fn slot_of(&self, cb: *mut u8) -> *mut *mut CbState {
        if cb.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: the glue's field inside Wine's PE struct.
        unsafe { cb.add(self.host.state_off).cast() }
    }

    unsafe fn state(&self, params: *mut c_void) -> *mut CbState {
        // SAFETY: as for slot.
        let s = unsafe { self.slot(params) };
        if s.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: the field is zero-allocated with the struct and written only here.
        unsafe { s.read() }
    }

    /// The open recording of the command buffer in params, if any.
    unsafe fn open(&self, params: *mut c_void) -> *mut CbState {
        // SAFETY: as for state.
        let st = unsafe { self.state(params) };
        // SAFETY: a live state.
        if st.is_null() || unsafe { !(*st).recording || (*st).replaying } {
            return ptr::null_mut();
        }
        st
    }

    unsafe fn record(&self, id: u32, cmd: &Cmd, params: *mut c_void) -> u32 {
        // SAFETY: as for call.
        let st = unsafe { self.open(params) };
        if st.is_null() {
            self.ctr.cmds.fetch_add(1, Relaxed);
            // SAFETY: as for call.
            return unsafe { self.direct(id, params) };
        }
        // SAFETY: the recording thread owns st.
        unsafe { (*st).cmds += 1 };
        // SAFETY: as above; params is the command's params struct.
        match unsafe { self.append(st, id, cmd, params.cast()) } {
            Ok(n) => {
                // SAFETY: as above.
                unsafe {
                    (*st).rec += 1;
                    (*st).bytes += n as u64;
                }
                // what Wine's void thunks return is never read
                STATUS_SUCCESS
            }
            Err(r) => {
                self.ctr.reasons[r as usize].fetch_add(1, Relaxed);
                // SAFETY: as above.
                unsafe {
                    (*st).fallback += 1;
                    self.flush(st, id, params)
                }
            }
        }
    }

    /// Copies the command into the buffer's last chunk (or a new one); returns the record's bytes.
    unsafe fn append(
        &self,
        st: *mut CbState,
        id: u32,
        cmd: &Cmd,
        params: *const u8,
    ) -> Result<usize, Reason> {
        // SAFETY: params is the command's params struct, valid as for the direct call.
        let len = unsafe { record::measure(params, cmd.size, cmd.ptrs)? };
        // SAFETY: st is ours.
        let mut c = unsafe { (*st).tail };
        // SAFETY: a live chunk of the list.
        if c.is_null() || unsafe { ((*c).cap - (*c).used) as usize } < len {
            // SAFETY: st is ours.
            if unsafe { (*st).chunks } >= self.max_chunks {
                return Err(Reason::TooBig);
            }
            c = self.pool.get(&self.host.alloc, len);
            if c.is_null() {
                return Err(Reason::NoMemory);
            }
            // SAFETY: st owns its list; c is new and unlinked.
            unsafe {
                if (*st).tail.is_null() {
                    (*st).head = c;
                } else {
                    (*(*st).tail).next = c;
                }
                (*st).tail = c;
                (*st).chunks += 1;
            }
        }
        // SAFETY: len bytes are free at used; the record is committed only when written whole.
        unsafe {
            let dst = arena::payload(c).add((*c).used as usize);
            record::write(dst, len, id, params, cmd.size, cmd.ptrs)?;
            (*c).used += len as u32;
        }
        Ok(len)
    }

    unsafe fn fallback(&self, id: u32, r: Reason, params: *mut c_void) -> u32 {
        self.ctr.cmds.fetch_add(1, Relaxed);
        self.ctr.fallback.fetch_add(1, Relaxed);
        self.ctr.reasons[r as usize].fetch_add(1, Relaxed);
        // SAFETY: as for call.
        unsafe {
            // another command buffer the call reads (externally synchronised, so this thread holds it):
            // its records reach the driver first
            if let Some(&(_, off)) = EXTRA_CBS.iter().find(|e| e.0 == id) {
                let other = self.slot_of(params.cast::<u8>().add(off).cast::<*mut u8>().read());
                let os = if other.is_null() {
                    ptr::null_mut()
                } else {
                    other.read()
                };
                if !os.is_null() && (*os).recording && !(*os).replaying {
                    self.flush(os, NO_TAIL, ptr::null_mut());
                }
            }
            let st = self.open(params);
            if st.is_null() {
                return self.direct(id, params);
            }
            self.flush(st, id, params)
        }
    }

    /// Replays the buffer's records and then makes call `tail` (or none: [`NO_TAIL`]), in one unix
    /// call (a plain call when nothing is recorded); the records are released either way. A replay that
    /// stopped on a bad record does not run vkEndCommandBuffer: End then fails with VK_ERROR_UNKNOWN.
    unsafe fn flush(&self, st: *mut CbState, tail: u32, tail_params: *mut c_void) -> u32 {
        // SAFETY: st is ours; tail_params is tail's params struct.
        unsafe {
            if (*st).head.is_null() {
                if tail == NO_TAIL {
                    return STATUS_SUCCESS;
                }
                return self.direct(tail, tail_params);
            }
            let mut rp = ReplayParams {
                head: (*st).head as u64,
                op: OP_REPLAY,
                tail_id: tail,
                tail_params: tail_params as u64,
                ..Default::default()
            };
            (*st).replaying = true;
            let status = self.direct(self.host.replay_id, (&raw mut rp).cast());
            (*st).replaying = false;
            self.ctr.replays.fetch_add(1, Relaxed);
            if rp.bad != 0 {
                self.ctr.bad.fetch_add(1, Relaxed);
                if KINDS.get(tail as usize) == Some(&Kind::End) {
                    tail_params
                        .cast::<u8>()
                        .add(END_RESULT)
                        .cast::<i32>()
                        .write(VK_ERROR_UNKNOWN);
                }
            }
            self.release(st);
            status
        }
    }

    /// Returns the buffer's chunks to the pool.
    unsafe fn release(&self, st: *mut CbState) {
        // SAFETY: st is ours and so is its list.
        unsafe {
            self.pool.put_list(&self.host.alloc, (*st).head);
            (*st).head = ptr::null_mut();
            (*st).tail = ptr::null_mut();
            (*st).chunks = 0;
        }
    }

    /// Drops the records (the call that follows drops them in Wine too) and folds the counters.
    unsafe fn discard(&self, st: *mut CbState) {
        // SAFETY: st is ours.
        unsafe {
            self.release(st);
            self.fold(st);
        }
    }

    unsafe fn fold(&self, st: *mut CbState) {
        // SAFETY: st is ours.
        let s = unsafe { &mut *st };
        self.ctr
            .cmds
            .fetch_add(core::mem::take(&mut s.cmds), Relaxed);
        self.ctr.rec.fetch_add(core::mem::take(&mut s.rec), Relaxed);
        self.ctr
            .fallback
            .fetch_add(core::mem::take(&mut s.fallback), Relaxed);
        self.ctr
            .arena_bytes
            .fetch_add(core::mem::take(&mut s.bytes), Relaxed);
    }

    unsafe fn begin(&self, id: u32, params: *mut c_void) -> u32 {
        // SAFETY: vkBeginCommandBuffer's params.
        unsafe {
            let slot = self.slot(params);
            if slot.is_null() {
                return self.direct(id, params);
            }
            let mut st = slot.read();
            if !st.is_null() {
                self.discard(st);
                (*st).recording = false;
            }
            let status = self.direct(id, params);
            let ok = params.cast::<u8>().add(BEGIN_RESULT).cast::<i32>().read() == VK_SUCCESS;
            if status != STATUS_SUCCESS || !ok {
                return status;
            }
            if st.is_null() {
                st = (self.host.alloc.alloc)(core::mem::size_of::<CbState>()).cast();
                if st.is_null() {
                    // no memory: this buffer records nothing (its commands go direct)
                    return status;
                }
                st.write(CbState {
                    head: ptr::null_mut(),
                    tail: ptr::null_mut(),
                    chunks: 0,
                    recording: false,
                    replaying: false,
                    cmds: 0,
                    rec: 0,
                    fallback: 0,
                    bytes: 0,
                });
                slot.write(st);
            }
            (*st).recording = true;
            status
        }
    }

    unsafe fn end(&self, id: u32, params: *mut c_void) -> u32 {
        // SAFETY: vkEndCommandBuffer's params.
        unsafe {
            let st = self.open(params);
            if st.is_null() {
                return self.direct(id, params);
            }
            let status = self.flush(st, id, params);
            (*st).recording = false;
            self.fold(st);
            status
        }
    }

    unsafe fn free(&self, id: u32, params: *mut c_void) -> u32 {
        // SAFETY: vkFreeCommandBuffers' params: count and an array of that many (possibly null)
        // command buffers.
        unsafe {
            let p = params.cast::<u8>();
            let n = p.add(FREE_COUNT).cast::<u32>().read() as usize;
            let bufs = p.add(FREE_BUFFERS).cast::<*const *mut u8>().read();
            if !bufs.is_null() {
                for k in 0..n {
                    let cb = bufs.add(k).read();
                    if cb.is_null() {
                        continue;
                    }
                    let slot = cb.add(self.host.state_off).cast::<*mut CbState>();
                    let st = slot.read();
                    if !st.is_null() {
                        self.discard(st);
                        (self.host.alloc.free)(st.cast());
                        slot.write(ptr::null_mut());
                    }
                }
            }
            self.direct(id, params)
        }
    }

    /// vkResetCommandPool: the pool's buffers return to the initial state, so their records go. The pool
    /// and its buffers are externally synchronised by the caller, so the walk of Wine's list is safe.
    unsafe fn reset_pool(&self, id: u32, params: *mut c_void) -> u32 {
        // SAFETY: vkResetCommandPool's params; a non-null pool is Wine's PE struct vk_command_pool, whose
        // list links the pool_link fields of its live command buffers.
        unsafe {
            let pool = params.cast::<u8>().add(RESET_POOL).cast::<*mut u8>().read();
            if !pool.is_null() {
                let head = pool.add(self.host.pool_list_off);
                let mut e = head.cast::<*mut u8>().read();
                while !e.is_null() && e != head {
                    let st = self.slot_of(e.sub(self.host.pool_link_off)).read();
                    if !st.is_null() {
                        self.discard(st);
                        (*st).recording = false;
                    }
                    e = e.cast::<*mut u8>().read();
                }
            }
            self.direct(id, params)
        }
    }

    /// At a present: the once-a-second log line and the bstats hand-off.
    unsafe fn tick(&self) {
        if self.bstats {
            let cur = self.ctr.values();
            let mut rp = ReplayParams {
                op: OP_STATS,
                tail_id: NO_TAIL,
                ..Default::default()
            };
            for (k, v) in cur.iter().enumerate() {
                rp.stats[k] = v.wrapping_sub(self.pushed[k].swap(*v, Relaxed));
            }
            // SAFETY: the glue's own entry with its own params.
            unsafe { self.direct(self.host.replay_id, (&raw mut rp).cast()) };
        }
        let (Some(log), Some(now)) = (self.host.log, self.host.now_ms) else {
            return;
        };
        // SAFETY: the glue's clock.
        let now = unsafe { now() };
        let last = self.log_at.load(Relaxed);
        if now.wrapping_sub(last) < 1000
            || self
                .log_at
                .compare_exchange(last, now, Relaxed, Relaxed)
                .is_err()
        {
            return;
        }
        let mut line = Line::default();
        self.summary(&mut line, now.wrapping_sub(last));
        // SAFETY: a NUL-terminated line.
        unsafe { log(line.c_str()) };
    }

    /// The `vkrec:` line over the deltas since the last one.
    fn summary(&self, out: &mut Line, ms: u64) {
        let cur = self.ctr.values();
        let mut d = [0u64; STATS];
        for k in 0..STATS {
            d[k] = cur[k].wrapping_sub(self.logged[k].swap(cur[k], Relaxed));
        }
        let frames = d[5].max(1);
        let per = |v: u64| {
            let x = v.saturating_mul(10) / frames;
            (x / 10, x % 10)
        };
        let _ = write!(
            out,
            "vkrec: mode={} ms={} frames={}",
            self.mode.name(),
            ms,
            d[5]
        );
        for (name, v) in [
            ("cmds", d[0]),
            ("rec", d[1]),
            ("fallback", d[2]),
            ("replays", d[3]),
        ] {
            let (a, b) = per(v);
            let _ = write!(out, " {name}/f={a}.{b}");
        }
        let (a, b) = per(d[4] / 1024);
        let _ = write!(
            out,
            " arena_kib/f={a}.{b} bad={}",
            self.ctr.bad.load(Relaxed)
        );
        let mut first = true;
        for r in Reason::ALL {
            let c = self.ctr.reasons[r as usize].load(Relaxed);
            let n = c.wrapping_sub(self.logged_reasons[r as usize].swap(c, Relaxed));
            if n != 0 {
                let _ = write!(
                    out,
                    "{}{}:{}",
                    if first { " fallbacks=" } else { "," },
                    r.name(),
                    n
                );
                first = false;
            }
        }
    }

    /// Frees every pooled chunk (tests).
    pub fn drain(&self) {
        self.pool.drain(&self.host.alloc);
    }
}

/// Whether the glue's unix table has the shape the generated tables were made for: Wine's ids, then
/// the replay entry.
pub fn table_ok(replay_id: u32, unix_count: u32) -> bool {
    replay_id as usize == UNIX_COUNT && unix_count as usize == UNIX_COUNT + 1
}

/// A fixed log line (truncated, always NUL-terminated).
pub struct Line {
    buf: [u8; 512],
    len: usize,
}

impl Default for Line {
    fn default() -> Self {
        Line {
            buf: [0; 512],
            len: 0,
        }
    }
}

impl Line {
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn c_str(&mut self) -> *const c_char {
        self.buf[self.len.min(self.buf.len() - 1)] = 0;
        self.buf.as_ptr().cast()
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len() - 1 - self.len;
        let n = s.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

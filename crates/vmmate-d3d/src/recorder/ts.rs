//! GPU timestamps for D3D timestamp queries (VMMATE_GPU_TIMESTAMPS, docs/designs/gpu-timestamps.md): the
//! recorder's side, shared by the D3D9, D3D11 and D3D12 fronts.
//!
//! A device decides its mode once ([Mode]), with its first timestamp query, heap or frequency call: GPU
//! times when the switch is on, the executor takes `Ext::Timestamp` (protocol minor
//! [vmmate_gpucmd::MINOR_TIMESTAMPS]) and producer memory (`BufferMemory`), and its clock answer
//! carries a rate; CPU times (today's) otherwise. A clock answer comes back through the upload heap
//! ([Recorder::ask_clock], [Ask::answer]); the caller polls it with the recorder unlocked. D3D9 and D3D11
//! queries own a [Slot] of the device's [Pool] (producer memory the GPU writes in place); D3D12 heaps
//! own a buffer of their own (com/d3d12).

use super::{Mapping, Recorder};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use vmmate_gpucmd::Ext;
use vmmate_gpucmd::cmd::timestamp::{self, Clock};

/// Whether D3D timestamp queries measure the GPU (`VMMATE_GPU_TIMESTAMPS`, on unless `=0` since
/// the platform-defaults block, FUNDAMENTALS-FIXES G31; `0`: CPU times, nothing new on the wire).
/// An executor that cannot sample answers frequency 0 and the queries keep CPU times.
pub fn switch_on() -> bool {
    #[cfg(test)]
    if let Some(on) = tests::forced() {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_switches::GPU_TIMESTAMPS.on())
}

/// A GPU clock calibration: GPU ticks `gpu` at QPC `qpc`, `freq` GPU ticks and `qpf` QPC ticks per
/// second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cal {
    pub gpu: u64,
    pub qpc: u64,
    pub freq: u64,
    pub qpf: u64,
}

impl Cal {
    /// The calibration from a clock answer taken between QPC reads `before` and `after`: the answer's
    /// host time (mach_continuous_time ns, Wine's QPC base on macOS) in QPC ticks when it lies between
    /// the two reads, else their midpoint (another QPC base). None without a usable rate.
    pub fn from_answer(c: Clock, before: u64, after: u64, qpf: u64) -> Option<Cal> {
        if c.frequency == 0 || c.frequency == timestamp::PENDING || qpf == 0 || c.gpu == 0 {
            return None;
        }
        let q = u64::try_from(u128::from(c.host_ns) * u128::from(qpf) / 1_000_000_000).ok();
        let (lo, hi) = (before.min(after), before.max(after));
        let qpc = q
            .filter(|q| (lo..=hi).contains(q))
            .unwrap_or(lo / 2 + hi / 2 + (lo & hi & 1));
        Some(Cal {
            gpu: c.gpu,
            qpc,
            freq: c.frequency,
            qpf,
        })
    }

    /// GPU ticks at QPC `qpc` (extrapolated from the pair; saturating).
    pub fn gpu_at(&self, qpc: u64) -> u64 {
        let ticks = |d: u64| {
            u64::try_from(u128::from(d) * u128::from(self.freq) / u128::from(self.qpf.max(1)))
                .unwrap_or(u64::MAX)
        };
        if qpc >= self.qpc {
            self.gpu.saturating_add(ticks(qpc - self.qpc))
        } else {
            self.gpu.saturating_sub(ticks(self.qpc - qpc)).max(1)
        }
    }
}

/// A device's timestamp mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Undecided,
    /// CPU times (the switch is off, the executor cannot, or it did not answer in time).
    Cpu,
    /// GPU times on this calibration.
    Gpu(Cal),
}

/// Slots of a device's pool (8 bytes each).
pub const POOL_SLOTS: u32 = 4096;

/// D3D9 and D3D11 timestamp slots: an executor buffer whose contents are producer memory the GPU writes.
pub struct Pool {
    id: u32,
    mem: Mapping,
    free: Mutex<Vec<u32>>,
}

// SAFETY: the mapping is only read and written through 8-byte atomics (Slot), and freed when the last
// slot and the recorder dropped their references.
unsafe impl Sync for Pool {}

impl Pool {
    fn word(&self, i: u32) -> &AtomicU64 {
        debug_assert!(i < POOL_SLOTS);
        // SAFETY: the mapping holds POOL_SLOTS 8-byte words, page-aligned; i < POOL_SLOTS (slots come
        // from 0..POOL_SLOTS only).
        unsafe { &*self.mem.as_ptr().cast::<AtomicU64>().add(i as usize) }
    }
}

/// One query's slot; given back when the query is released.
pub struct Slot {
    pool: Arc<Pool>,
    index: u32,
}

impl Slot {
    /// The GPU's value (0: not written since the last [Recorder::ts_end]). Read after the fence that
    /// covers the timestamp completed.
    pub fn read(&self) -> u64 {
        self.pool.word(self.index).load(Ordering::Acquire)
    }

    /// The GPU time, or None when the GPU wrote none (0) or could not sample it ([timestamp::DROPPED]).
    pub fn gpu_time(&self) -> Option<u64> {
        Some(self.read()).filter(|&t| t != 0 && t != timestamp::DROPPED)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Ok(mut f) = self.pool.free.lock() {
            f.push(self.index);
        }
    }
}

/// The D3D9/D3D11 slot timestamps ended inside one DISJOINT bracket, checked when its result is read:
/// a slot the GPU did not write (0) or could not sample ([timestamp::DROPPED]) makes the bracket disjoint.
pub struct Bracket {
    pool: Option<Arc<Pool>>,
    indices: Vec<u32>,
    /// Older ends than the log keeps were in the bracket: not checkable, so disjoint.
    truncated: bool,
}

impl Bracket {
    /// Every timestamp of the bracket holds a GPU time (read after the bracket's fence completed).
    pub fn complete(&self) -> bool {
        !self.truncated
            && self.pool.as_ref().is_none_or(|p| {
                self.indices.iter().all(|&i| {
                    let t = p.word(i).load(Ordering::Acquire);
                    t != 0 && t != timestamp::DROPPED
                })
            })
    }
}

/// Slot ends a device remembers for [Bracket]s.
const END_LOG: usize = 4096;

/// An outstanding clock request: its answer's place, the upload heap's permanent clock slot (never
/// allocated to uploads; a later request zeroes it and takes it over).
pub struct Ask {
    at: usize,
    tag: u32,
}

impl Ask {
    /// The answer, once the executor wrote it (its tag word last, with Release).
    pub fn answer(&self) -> Option<Clock> {
        // SAFETY: [at, at + 32) lies in the upload heap (8-aligned: HEAP_ALIGN), still allocated (see
        // Ask); the executor writes it once, the tag last.
        let w = |i: usize| unsafe { &*(self.at as *const AtomicU64).add(i) };
        let tag = w(3).load(Ordering::Acquire);
        let words = [
            w(0).load(Ordering::Relaxed),
            w(1).load(Ordering::Relaxed),
            w(2).load(Ordering::Relaxed),
            tag,
        ];
        timestamp::read_clock(words, self.tag)
    }
}

/// A clock request in flight: its answer's place, the QPC read before it was sent and the fence that
/// covers it (once that completed without an answer, the answer is lost).
struct InFlight {
    ask: Ask,
    before: u64,
    fence: u64,
}

/// Clock requests whose answer was lost (no executor answer by the fence after it) before a device stays
/// on CPU times.
const MAX_LOST: u32 = 4;

/// A recorder's timestamp state. Its pool's memory is freed after the executor detached (`Recorder.ts`
/// is declared after `tx`, whose kick hook detaches, draining the GPU, when dropped).
#[derive(Default)]
pub struct Timestamps {
    mode: Mode,
    pool: Option<Arc<Pool>>,
    tag: u32,
    /// Timestamps whose value is a CPU time or estimate (no slot, mode undecided at End, a slot the GPU
    /// did not write): a DISJOINT bracket that saw one reports Disjoint.
    pub mixed: u64,
    in_flight: Option<InFlight>,
    /// While the executor still measures its rate: no new request before this QPC.
    retry_at: u64,
    lost: u32,
    /// Slot ends so far, and the latest [END_LOG] of them (sequence number, slot).
    ends: u64,
    end_log: std::collections::VecDeque<(u64, u32)>,
}

impl Recorder {
    /// The device's timestamp mode.
    pub fn ts_mode(&self) -> Mode {
        self.ts.mode
    }

    /// Starts the clock handshake without waiting (`qpc`: now): a device that cannot give GPU times
    /// (switch off, older executor, no producer memory) is decided CPU at once; otherwise one request is
    /// sent unless one is in flight. Called when a timestamp query or heap is created, and on later uses.
    pub fn ts_start(&mut self, qpc: u64) {
        if self.ts.mode != Mode::Undecided || self.ts.in_flight.is_some() {
            return;
        }
        if !self.ts_capable() {
            self.ts.mode = Mode::Cpu;
            return;
        }
        if qpc >= self.ts.retry_at {
            self.ts_ask(qpc);
        }
    }

    /// Asks for a fresh calibration in GPU mode (no wait; [Recorder::ts_poll] takes the answer).
    pub fn ts_refresh(&mut self, qpc: u64) {
        if matches!(self.ts.mode, Mode::Gpu(_)) && self.ts.in_flight.is_none() {
            self.ts_ask(qpc);
        }
    }

    fn ts_ask(&mut self, qpc: u64) {
        if let Some(ask) = self.ask_clock() {
            let fence = self.work_fence();
            self.ts.in_flight = Some(InFlight {
                ask,
                before: qpc,
                fence,
            });
        } else if self.ts.mode == Mode::Undecided {
            self.ts.mode = Mode::Cpu;
        }
    }

    /// Takes a clock answer that has arrived (never waits; `qpc`, `qpf`: now) and returns the mode.
    /// Undecided becomes GPU (a usable rate) or CPU (rate 0, or [MAX_LOST] answers lost); "rate pending"
    /// asks again 20 ms later; GPU stays GPU (a fresh pair at the same rate replaces the calibration).
    pub fn ts_poll(&mut self, qpc: u64, qpf: u64) -> Mode {
        let Some(f) = &self.ts.in_flight else {
            if self.ts.mode == Mode::Undecided {
                self.ts_start(qpc);
            }
            return self.ts.mode;
        };
        let before = f.before;
        // the fence first: an answer the executor wrote before the fence completed is then seen below
        let passed = self.completed_fence() >= f.fence;
        match f.ask.answer() {
            None if passed => {
                self.ts.in_flight = None;
                self.ts.lost += 1;
                if self.ts.lost >= MAX_LOST {
                    self.ts_decide(Mode::Cpu);
                } else {
                    self.ts_start(qpc);
                }
            }
            None => {}
            Some(c) if c.frequency == timestamp::PENDING => {
                self.ts.in_flight = None;
                self.ts.retry_at = qpc.saturating_add(qpf / 50);
            }
            Some(c) => {
                self.ts.in_flight = None;
                match (self.ts.mode, Cal::from_answer(c, before, qpc, qpf)) {
                    (Mode::Gpu(old), Some(cal)) if old.freq != cal.freq => {}
                    (_, Some(cal)) => self.ts_decide(Mode::Gpu(cal)),
                    (_, None) => self.ts_decide(Mode::Cpu),
                }
            }
        }
        self.ts.mode
    }

    /// Fixes the mode: Undecided to anything, GPU to a fresh GPU calibration; never back from GPU.
    pub fn ts_decide(&mut self, m: Mode) {
        match (self.ts.mode, m) {
            (Mode::Undecided, _) | (Mode::Gpu(_), Mode::Gpu(_)) => self.ts.mode = m,
            _ => {}
        }
        if self.ts.mode == Mode::Cpu {
            self.ts.in_flight = None;
        }
    }

    /// Whether this executor can give GPU timestamps to all three APIs.
    pub fn ts_capable(&self) -> bool {
        switch_on()
            && self.tx.prod.consumer_minor() >= vmmate_gpucmd::MINOR_TIMESTAMPS
            && self.supports_buffer_memory()
    }

    /// Asks the executor for a clock answer (and kicks the ring); None when it cannot give one.
    pub fn ask_clock(&mut self) -> Option<Ask> {
        if !self.ts_capable() {
            return None;
        }
        // the permanent slot past the allocator's range (Recorder::new): one request at a time, so a
        // new request overwrites only its predecessor's answer, and a late poll still finds its own
        let off = self.heap.cap();
        if !off.is_multiple_of(8) || off + timestamp::CLOCK_BYTES > self.heap_mem.len() as u64 {
            return None;
        }
        // SAFETY: [off, off + 32) lies inside the mapping (checked) and outside every allocation.
        let at = unsafe {
            let p = self.heap_mem.as_ptr().add(off as usize);
            std::ptr::write_bytes(p, 0, timestamp::CLOCK_BYTES as usize);
            p as usize
        };
        self.ts.tag = self.ts.tag.wrapping_add(1).max(1);
        let tag = self.ts.tag;
        self.tx.push(&Ext::Timestamp {
            kind: timestamp::CLOCK,
            target: tag,
            offset: off,
        });
        self.tx.commit_kick();
        Some(Ask { at, tag })
    }

    /// A slot of the device's pool (made on first use in memory from `alloc`: zeroed, aligned to
    /// `BUFFER_MEMORY_ALIGN`); None in CPU mode, when the pool cannot be made or all its slots are taken.
    pub fn ts_slot(&mut self, alloc: fn(usize) -> Option<Mapping>) -> Option<Slot> {
        if !matches!(self.ts.mode, Mode::Gpu(_)) {
            return None;
        }
        if self.ts.pool.is_none() {
            let len = (POOL_SLOTS as usize * 8)
                .next_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize);
            let mem = alloc(len).filter(|m| {
                m.len() >= len
                    && (m.as_ptr() as u64).is_multiple_of(vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN)
            })?;
            let id = self.create_buffer(
                vmmate_gpucmd::cmd::BufferDesc {
                    size: len as u32,
                    bind_flags: 0x8, // D3D11_BIND_SHADER_RESOURCE (never bound: a plain buffer)
                    usage: 0,
                    cpu_access: 0,
                    misc_flags: 0,
                    structure_stride: 0,
                },
                None,
            );
            self.buffer_memory(id, &mem);
            self.ts.pool = Some(Arc::new(Pool {
                id,
                mem,
                free: Mutex::new((0..POOL_SLOTS).rev().collect()),
            }));
        }
        let pool = self.ts.pool.clone()?;
        let index = pool.free.lock().ok()?.pop()?;
        Some(Slot { pool, index })
    }

    /// A D3D9/D3D11 End: the slot reads 0 until the GPU wrote the time the work recorded so far completed.
    pub fn ts_end(&mut self, slot: &Slot) {
        if self.ts.end_log.len() == END_LOG {
            self.ts.end_log.pop_front();
        }
        self.ts.end_log.push_back((self.ts.ends, slot.index));
        self.ts.ends += 1;
        slot.pool.word(slot.index).store(0, Ordering::Release);
        self.gpu_timestamp(slot.pool.id, u64::from(slot.index) * 8);
    }

    /// The GPU writes the time the work recorded so far completed to buffer `target` at `offset`
    /// (multiple of 8, inside the buffer). Ends no pass.
    /// [Recorder::gpu_timestamp] whose unsampled case repeats the command buffer's previous value
    /// (D3D12 heaps: resolved by GPU copies, no CPU fallback possible).
    pub fn gpu_timestamp_repeat(&mut self, target: u32, offset: u64) {
        self.materialize(target);
        self.tx.push(&Ext::Timestamp {
            kind: timestamp::GPU_REPEAT,
            target,
            offset,
        });
    }

    pub fn gpu_timestamp(&mut self, target: u32, offset: u64) {
        self.materialize(target);
        self.tx.push(&Ext::Timestamp {
            kind: timestamp::GPU,
            target,
            offset,
        });
    }

    /// The slot-end count a DISJOINT Begin starts its [Bracket] at.
    pub fn ts_ends(&self) -> u64 {
        self.ts.ends
    }

    /// The slots ended since `from` (a DISJOINT End).
    pub fn ts_bracket(&self, from: u64) -> Bracket {
        let first = self.ts.end_log.front().map_or(self.ts.ends, |e| e.0);
        Bracket {
            pool: self.ts.pool.clone(),
            indices: self
                .ts
                .end_log
                .iter()
                .filter(|e| e.0 >= from)
                .map(|e| e.1)
                .collect(),
            truncated: from < first,
        }
    }

    /// Timestamps so far whose value is a CPU time or estimate (see [Timestamps::mixed]).
    pub fn ts_mixed(&mut self) -> u64 {
        self.ts.mixed
    }

    pub fn ts_note_mixed(&mut self) {
        self.ts.mixed += 1;
    }
}

#[cfg(test)]
#[path = "ts_tests.rs"]
pub(crate) mod tests;

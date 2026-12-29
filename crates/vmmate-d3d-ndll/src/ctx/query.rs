//! Queries and predicates on the immediate context (com.rs Context_Impl::begin/end/get_data,
//! set_predication, QueryCore and OcclQuery): the same recorder calls in the same order.

use std::sync::OnceLock;
use std::time::Instant;

use super::imm::Imm;
use super::world::World;
use crate::objects::{Obj, Query};
use crate::pipestats::PipeStats;
use crate::recorder::{Mapping, Recorder};
use crate::table::{Handle, Kind};

const EVENT: u32 = 0;
const OCCLUSION: u32 = 1;
const TIMESTAMP: u32 = 2;
const TIMESTAMP_DISJOINT: u32 = 3;
const PIPELINE_STATISTICS: u32 = 4;
const OCCLUSION_PREDICATE: u32 = 5;
const SO_STATISTICS: u32 = 6;
const SO_OVERFLOW_PREDICATE: u32 = 7;
const SO_OVERFLOW_PREDICATE_STREAM3: u32 = 15;

/// GetData's DONOTFLUSH.
pub const DONOTFLUSH: u32 = 1;
/// DONOTFLUSH polls of an unsubmitted issue from another thread flush after this (com/queries.rs).
const DONOTFLUSH_BUDGET_NS: u64 = 200_000;

pub const S_FALSE: u32 = 1;

/// GetData's answer for a fence that did not complete: S_FALSE, or the removal it may never
/// complete after.
fn not_yet(r: &Recorder) -> u32 {
    if r.gpu_removed() {
        crate::call::hr::DXGI_ERROR_DEVICE_REMOVED
    } else {
        S_FALSE
    }
}

pub const E_INVALIDARG: u32 = 0x8007_0057;
pub const DXGI_ERROR_INVALID_CALL: u32 = 0x887a_0001;

/// An occlusion query's sample count while samples are not counted (com.rs OCCLUSION_VISIBLE).
const OCCLUSION_VISIBLE: u64 = 3840 * 2160 * 2;

/// A query's Begin/End/GetData state (com.rs QueryCore and OcclQuery).
#[derive(Default)]
pub struct QueryState {
    /// 0: never issued; 1: building; 2: issued.
    state: u32,
    /// The fence after the work before End.
    fence: u64,
    /// TIMESTAMP: the time of End (ns on the process clock).
    stamp: u64,
    /// The tick rate of stamp (0: nanoseconds).
    freq: u64,
    so_begin: [u64; 2],
    so_end: [u64; 2],
    /// PIPELINE_STATISTICS with VMMATE_D3D11_QUERIES: the totals at Begin and End, and whether a
    /// Begin is open on the recorder.
    stats: Option<Box<(PipeStats, PipeStats, bool)>>,
    /// The first DONOTFLUSH poll of an unsubmitted issue (0: none since End).
    unflushed_since: u64,
    /// The thread (teb32) that called the last End.
    end_thread: u32,
    unslotted: u64,
    disjoint: bool,
    /// The occlusion cell (index, host address) taken at the first counted Begin.
    cell: Option<(u32, usize)>,
    counting: bool,
    counted: bool,
    budget: vmmate_gpucmd::occlusion::PollBudget,
}

/// Nanoseconds on a process-wide monotonic clock (com.rs query_clock_ns).
fn clock_ns() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

fn is_occlusion(q: u32) -> bool {
    matches!(q, OCCLUSION | OCCLUSION_PREDICATE)
}

fn is_so(q: u32) -> bool {
    (SO_STATISTICS..=SO_OVERFLOW_PREDICATE_STREAM3).contains(&q)
}

fn has_begin(q: u32) -> bool {
    !matches!(q, EVENT | TIMESTAMP)
}

/// The largest [data_size] (PIPELINE_STATISTICS).
pub const DATA_MAX: u32 = 88;

/// Bytes GetData returns (com.rs QueryCore::data_size).
pub fn data_size(q: u32) -> u32 {
    match q {
        EVENT => 4,
        TIMESTAMP_DISJOINT => 16,
        PIPELINE_STATISTICS => 88,
        OCCLUSION_PREDICATE | SO_OVERFLOW_PREDICATE => 4,
        q if (9..=15).contains(&q) && q % 2 == 1 => 4,
        q if (8..=14).contains(&q) => 16,
        SO_STATISTICS => 16,
        _ => 8,
    }
}

fn so_delta(s: &QueryState) -> (u64, u64) {
    (
        s.so_end[0].saturating_sub(s.so_begin[0]),
        s.so_end[1].saturating_sub(s.so_begin[1]),
    )
}

/// The query of h (a Query or Predicate of this device).
fn query<'w>(w: &'w mut World<'_>, h: Option<Handle>) -> Option<&'w mut Query> {
    let h = h?;
    let k = w
        .objs
        .kind(h)
        .filter(|k| matches!(k, Kind::Query | Kind::Predicate))?;
    match w.objs.get_mut(h, k)? {
        Obj::Query(q) => Some(q),
        _ => None,
    }
}

/// The query and the recorder, borrowed apart.
fn query_rec<'w>(
    w: &'w mut World<'_>,
    h: Option<Handle>,
) -> Option<(&'w mut Query, &'w mut Recorder)> {
    let h = h?;
    let k = w
        .objs
        .kind(h)
        .filter(|k| matches!(k, Kind::Query | Kind::Predicate))?;
    match w.objs.get_mut(h, k)? {
        Obj::Query(q) => Some((q, &mut *w.rec)),
        _ => None,
    }
}

impl QueryState {
    /// The predicate's result now (com.rs QueryCore::predicate_result).
    fn predicate_result(&self, q: u32, completed: u64) -> Option<bool> {
        match q {
            OCCLUSION_PREDICATE => Some(
                (self.fence <= completed && self.state == 2)
                    .then(|| self.occl_value())
                    .flatten()
                    .is_none_or(|n| n != 0),
            ),
            q if is_so(q) && (q == SO_OVERFLOW_PREDICATE || q % 2 == 1) => {
                let (w, n) = so_delta(self);
                Some(n > w)
            }
            _ => None,
        }
    }

    fn occl_value(&self) -> Option<u64> {
        if !self.counted {
            return None;
        }
        let addr = self.cell?.1;
        // SAFETY: the cell's address in the recorder's cell region, which lives as long as the
        // recorder; the GPU wrote it before the fence the caller saw complete.
        Some(unsafe { std::ptr::read_volatile(addr as *const u64) })
    }

    fn occl_begin(&mut self, r: &mut Recorder, binary: bool) {
        if self.cell.is_none() {
            self.cell =
                r.occlusion_alloc(1, cell_memory)
                    .and_then(|c| match r.occlusion_cell_addr(c) {
                        Some(a) => Some((c, a)),
                        None => {
                            r.occlusion_free(c, 1);
                            None
                        }
                    });
        }
        let Some((cell, _)) = self.cell else {
            self.counting = false;
            return;
        };
        r.occlusion_mark_visible(cell, binary);
        r.occlusion_begin(cell, binary);
        self.counting = true;
    }

    fn occl_end(&mut self, r: &mut Recorder) {
        let counting = std::mem::take(&mut self.counting);
        if let (true, Some((c, _))) = (counting, self.cell) {
            r.occlusion_end(c);
        }
        self.counted = counting;
        self.budget = Default::default();
    }

    fn occl_spent(&mut self) -> bool {
        self.budget.not_ready(clock_ns().max(1))
    }

    /// The query is destroyed: its occlusion cell and an open statistics Begin go back to the
    /// recorder (com.rs Drop for OcclQuery and QueryCore). W3b's destroy path calls it.
    pub fn release(&mut self, r: &mut Recorder) {
        if let Some((cell, _)) = self.cell.take() {
            if self.counting {
                r.occlusion_end(cell);
            }
            r.occlusion_free(cell, 1);
        }
        if self.stats.as_ref().is_some_and(|s| s.2) {
            r.stats_query_closed();
        }
    }

    /// Writes the result (com.rs QueryCore::write_result, CPU timestamps).
    fn write_result(&self, q: u32, out: &mut [u8]) {
        out.fill(0);
        match q {
            EVENT => out[0] = 1,
            TIMESTAMP => out.copy_from_slice(&self.stamp.to_le_bytes()),
            TIMESTAMP_DISJOINT => {
                let f = match self.freq {
                    0 => 1_000_000_000u64,
                    f => f,
                };
                out[..8].copy_from_slice(&f.to_le_bytes());
                out[8] = u8::from(self.disjoint);
            }
            SO_STATISTICS | 8 => {
                let (w, n) = so_delta(self);
                out[..8].copy_from_slice(&w.to_le_bytes());
                out[8..16].copy_from_slice(&n.to_le_bytes());
            }
            SO_OVERFLOW_PREDICATE | 9 => {
                let (w, n) = so_delta(self);
                out[0] = u8::from(n > w);
            }
            OCCLUSION => out[..8].copy_from_slice(&OCCLUSION_VISIBLE.to_le_bytes()),
            OCCLUSION_PREDICATE => out[0] = 1,
            PIPELINE_STATISTICS => {
                if let Some(s) = &self.stats {
                    s.1.since(&s.0).write_le(out);
                }
            }
            _ => {}
        }
    }

    fn write_occlusion(q: u32, out: &mut [u8], count: Option<u64>) {
        out.fill(0);
        let n = count.unwrap_or(OCCLUSION_VISIBLE);
        match q {
            OCCLUSION if out.len() >= 8 => out[..8].copy_from_slice(&n.to_le_bytes()),
            OCCLUSION_PREDICATE if !out.is_empty() => out[0] = u8::from(n != 0),
            _ => {}
        }
    }
}

/// GetData's answer: the HRESULT and, for S_OK with data, the bytes to write.
pub struct Got {
    pub hr: u32,
    pub data: Vec<u8>,
}

impl Imm {
    pub fn begin(&mut self, w: &mut World<'_>, a: Option<Handle>) {
        let Some((q, r)) = query_rec(w, a) else {
            return;
        };
        let kind = q.query;
        if !has_begin(kind) {
            return;
        }
        let s = &mut q.ctx;
        if kind == PIPELINE_STATISTICS && crate::pipestats::switch() {
            let open = s.stats.as_ref().is_some_and(|s| s.2);
            if !open {
                r.stats_query_opened();
            }
            let now = r.pipe_stats();
            s.stats = Some(Box::new((now, now, true)));
        }
        let (wr, n) = if is_so(kind) { r.so_totals() } else { (0, 0) };
        s.so_begin = [wr, n];
        s.so_end = [wr, n];
        s.state = 1;
        if is_occlusion(kind) {
            s.occl_begin(r, kind == OCCLUSION_PREDICATE);
        }
    }

    /// End issues the query: it completes with the work recorded before it.
    pub fn end(&mut self, w: &mut World<'_>, a: Option<Handle>, teb32: u32) {
        let fence_wait = w.dev.fence_wait;
        let Some((q, r)) = query_rec(w, a) else {
            return;
        };
        let kind = q.query;
        let s = &mut q.ctx;
        let (wr, n) = if is_so(kind) { r.so_totals() } else { (0, 0) };
        if is_occlusion(kind) {
            s.occl_end(r);
        }
        let stats_on = kind == PIPELINE_STATISTICS && crate::pipestats::switch();
        let stats_now = stats_on.then(|| r.pipe_stats());
        let (f, u) = (r.work_fence(), r.ts_mixed());
        s.disjoint = u != s.unslotted;
        s.fence = f;
        s.so_end = [wr, n];
        s.stamp = clock_ns();
        s.freq = 0;
        if let Some(now) = stats_now {
            let open = s.stats.as_ref().is_some_and(|s| s.2);
            let begin = match s.stats.as_deref() {
                Some(st) if open => st.0,
                _ => now,
            };
            s.stats = Some(Box::new((begin, now, false)));
            if open {
                r.stats_query_closed();
            }
        }
        s.unflushed_since = 0;
        if fence_wait && crate::pipestats::switch() {
            s.end_thread = teb32;
        }
        s.state = 2;
    }

    /// D3D11's GetData (com.rs Context_Impl::get_data and com/queries.rs's EventPoll).
    pub fn get_data(
        &mut self,
        w: &mut World<'_>,
        a: Option<Handle>,
        size: u32,
        has_data: bool,
        flags: u32,
        teb32: u32,
    ) -> Got {
        let fence_wait = w.dev.fence_wait;
        let Some((q, r)) = query_rec(w, a) else {
            return Got {
                hr: E_INVALIDARG,
                data: Vec::new(),
            };
        };
        let kind = q.query;
        let s = &mut q.ctx;
        if s.state != 2 {
            return Got {
                hr: DXGI_ERROR_INVALID_CALL,
                data: Vec::new(),
            };
        }
        if size != 0 && (!has_data || size != data_size(kind)) {
            return Got {
                hr: E_INVALIDARG,
                data: Vec::new(),
            };
        }
        crate::bstats::add(crate::bstats::col::GD_POLLS, 1);
        let counted = is_occlusion(kind) && s.counted;
        let mut out = vec![0u8; if has_data { size as usize } else { 0 }];
        if fence_wait && crate::pipestats::switch() {
            let target = s.fence;
            let mut done = r.completed_fence() >= target;
            if !done && r.submitted_fence() < target && flush_now(s, flags, teb32) {
                if r.submit_through_for(target, crate::bstats::col::SUBMIT_GD) {
                    crate::bstats::add(crate::bstats::col::GD_FLUSHES, 1);
                }
                done = r.completed_fence() >= target;
            }
            if !done && !(counted && s.occl_spent()) {
                return Got {
                    hr: not_yet(r),
                    data: Vec::new(),
                };
            }
            if !out.is_empty() {
                if counted {
                    QueryState::write_occlusion(
                        kind,
                        &mut out,
                        if done { s.occl_value() } else { None },
                    );
                } else {
                    s.write_result(kind, &mut out);
                }
            }
            return Got { hr: 0, data: out };
        }
        let target = s.fence;
        let mut count = None;
        if fence_wait || s.freq != 0 {
            if r.completed_fence() < target
                && r.submit_through_for(target, crate::bstats::col::SUBMIT_GD)
            {
                crate::bstats::add(crate::bstats::col::GD_FLUSHES, 1);
            }
            let done = r.completed_fence() >= target;
            if !done && !(counted && s.occl_spent()) {
                return Got {
                    hr: not_yet(r),
                    data: Vec::new(),
                };
            }
            if done && counted {
                count = s.occl_value();
            }
        }
        if !out.is_empty() {
            if counted {
                QueryState::write_occlusion(kind, &mut out, count);
            } else {
                s.write_result(kind, &mut out);
            }
        }
        Got { hr: 0, data: out }
    }

    /// SetPredication: rendering is skipped while the predicate's result, taken now, equals value.
    pub fn set_predication(&mut self, w: &mut World<'_>, p: Option<Handle>, value: bool) {
        let p = p.filter(|h| w.kind(*h) == Some(Kind::Predicate));
        let p = p.filter(|h| w.hold(*h));
        if let (Some(old), _) = std::mem::replace(&mut self.predication, (p, value)) {
            w.release(old);
        }
        let completed = w.rec.completed_fence();
        let skip = predicate_skips(w, p, value, completed);
        self.predicated = skip;
        if skip {
            static LOGGED: std::sync::Once = std::sync::Once::new();
            LOGGED.call_once(|| {
                vmmate_gpucmd::diag::line(
                    "vmmate-d3d-ndll: ",
                    format_args!("SetPredication: rendering skipped while the predicate's result equals its value"),
                )
            });
        }
    }
}

/// Whether (predicate, value) skips rendering with completed fences done.
pub fn predicate_skips(w: &mut World<'_>, p: Option<Handle>, value: bool, completed: u64) -> bool {
    query(w, p).and_then(|q| q.ctx.predicate_result(q.query, completed)) == Some(value)
}

/// An unsubmitted issue is flushed by this poll: always without DONOTFLUSH or from the thread that
/// called End, else once DONOTFLUSH polls of this issue have gone on for the budget.
fn flush_now(s: &mut QueryState, flags: u32, teb32: u32) -> bool {
    if flags & DONOTFLUSH == 0 || s.end_thread == teb32 {
        return true;
    }
    let now = clock_ns().max(1);
    if s.unflushed_since == 0 {
        s.unflushed_since = now;
        return false;
    }
    now.saturating_sub(s.unflushed_since) >= DONOTFLUSH_BUDGET_NS
}

/// The occlusion cell region: zeroed memory at the alignment the consumer requires
/// (BUFFER_MEMORY_ALIGN; com.rs takes VirtualAlloc's 64 KiB). Mapping::host is only page-aligned,
/// so the recorder refused it whenever the allocator's page was not 16 KiB-aligned.
fn cell_memory(len: usize) -> Option<Mapping> {
    const ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;
    unsafe fn free(p: *mut u8, len: usize) {
        // SAFETY: allocated below with exactly this size and alignment.
        unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN)) }
    }
    let layout = std::alloc::Layout::from_size_align(len.max(1), ALIGN).ok()?;
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        return None;
    }
    // SAFETY: len.max(1) zeroed bytes owned until free runs with the same layout.
    Some(unsafe { Mapping::from_raw(p, len.max(1), free) })
}

//! The GPU executor bridge (M2 step 6e): VMMate's Direct3D 11 (vmmate-d3d, PE side)
//! records D3D11 work into a vmmate-gpucmd ring; winemagic.drv's `magic_gpu_*` exports
//! forward here through unix calls, and this module runs the ring on Metal
//! (vmmate-gpu) and puts every presented frame into the window's winemagic frame:
//!
//! - zero-copy (8-bit swap chains): the GPU copies the image straight into the
//!   frame file's pages (the frame mapping wrapped in a no-copy Metal buffer, clipped to
//!   the root's surface at the client origin, with the frame's row pitch); the executor's
//!   presenter thread takes the frame's seqlock for exactly the copy and publishes it.
//!   The app thread neither waits for the GPU nor touches pixels, and readers never see a
//!   half-copied image. The mapping is reference-counted, so a window resized or
//!   destroyed meanwhile keeps its old pages until the copy is done;
//!   RGBA images get red and blue swapped in place by a compute pass inside that window;
//! - otherwise (multisampled or no frame mapping) the texture is read back, as before.
//!
//! `Present(sync_interval > 0)` is paced to the virtual display's refresh
//! ([`crate::pace::Pacer`]).
//!
//! - `vmm_gpu_attach(ring, ring_len, heap, heap_len, place)`: attaches a consumer to the
//!   ring the producer already initialized, plus a Metal executor. Returns a handle
//!   (0: bad arguments, ring header rejected, or no Metal device).
//! - `vmm_gpu_kick(handle)`: drains everything committed (synchronous; fences are
//!   signalled by the executor's completion thread when the GPU has finished their work,
//!   kick or no kick).
//! - `vmm_gpu_kick_async(handle, present_hwnd)`: the asynchronous executor (D3D11
//!   executor phase 2). Wakes the session's executor thread (native, started on
//!   first use, user-interactive QoS) and returns at once: the app thread records the
//!   next frame while the executor encodes this one. The producer bounds how far it runs
//!   ahead (frames in flight, by fence) and blocks in `vmm_gpu_wait`, never by kicking.
//!   Win32 calls need a Wine thread, so a Present's window placement (`place`) is looked
//!   up here, on the calling thread, for the executor thread (`present_hwnd`, 0: none).
//!   A synchronous kick still drains on the caller (a full ring), excluded from the
//!   executor thread by the session lock.
//! - `vmm_gpu_wait(handle, value, timeout_ms)`: blocks until fence `value` completed (or
//!   the timeout); returns the last completed fence (`EnqueueSetEvent` waits here).
//! - `vmm_gpu_detach(handle)`: drains what is left, then drops the executor and forgets
//!   the mappings (the producer frees them right after). The executor copies all ring
//!   and heap data before the GPU sees it, so no GPU work reads them after this returns.
//!
//! `place` is the C glue's window lookup (`hwnd -> root window + client origin in screen
//! coordinates`, the same NtUserGetAncestor/MapWindowPoints as `magic_present`), so all
//! Win32 calls stay in C. Errors never cross the boundary: executor errors are logged by
//! vmmate-gpu (first few to stderr), panics are caught here (dev builds; release builds
//! abort on panic, so nothing in this path may panic by design).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::pace::Pacer;
use std::time::{Duration, Instant};
use vmmate_gpu::{Completed, Executor, Frame, GpuTarget, PresentInfo, Publish, Sink, Target};
use vmmate_gpucmd::presentwait::{Admit, Cause, Counters, Mode, admit, publish_average};
use vmmate_gpucmd::{Consumer, WaitWords};

/// `place(hwnd, &root, &screen_x, &screen_y)`: the top-level ancestor of `hwnd` and the
/// screen position of `hwnd`'s client origin (C: `vmm_place_fn`).
pub type PlaceFn = unsafe extern "C" fn(hwnd: u64, root: *mut u64, x: *mut i32, y: *mut i32);

/// Executor errors by message: each distinct one is logged the first time it happens
/// (an app hitting an unimplemented path repeats it every frame), all are counted for the
/// summary at detach.
#[derive(Default)]
struct ErrorLog {
    counts: HashMap<String, u64>,
}

/// Distinct messages logged per executor; later new ones are only counted.
const DISTINCT_LOG_LIMIT: usize = 64;

impl ErrorLog {
    fn record(&mut self, handle: u64, msg: String) {
        if let Some(n) = self.counts.get_mut(&msg) {
            *n += 1;
            return;
        }
        if self.counts.len() < DISTINCT_LOG_LIMIT {
            eprintln!("winemagic gpu {handle}: {msg}");
        }
        self.counts.insert(msg, 1);
    }

    /// "count x message" lines, most frequent first.
    fn summary(&self) -> Vec<String> {
        let mut v: Vec<_> = self.counts.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(m, n)| format!("{n} x {m}")).collect()
    }
}

/// Window placements (`hwnd -> (root, client origin x, y)`) looked up on app threads, for
/// drains on the executor thread (which cannot call into win32u).
type Places = Mutex<HashMap<u64, (u64, i32, i32)>>;

struct Session {
    handle: u64,
    consumer: Consumer,
    executor: Executor,
    errors: Arc<Mutex<ErrorLog>>,
    heap: *mut u8,
    heap_len: usize,
    place: Option<PlaceFn>,
    pacer: Pacer,
    /// Frame metrics and the HUD text (`VMMATE_PERF_DIR`, `VMMATE_HUD`; frame-metrics.md).
    perf: Option<crate::perf::Perf>,
    /// The first zero-copy Present was logged (once per executor).
    zero_copy_logged: bool,
    /// The first dirty-region Present was logged.
    region_logged: bool,
    /// `VMMATE_D3D_PROFILE=<seconds>`: the executor's side of the profile, one line per
    /// interval to stderr (engine log).
    profile: Option<ExecProfile>,
    /// Frame-dump control file: last check and the modification time acted on.
    dump_checked: Option<Instant>,
    dump_mtime: Option<(i64, i64)>,
    /// The request the armed dump answers (its modification time): removed once written.
    dump_answered: Option<(i64, i64)>,
    /// The first Present was logged (profile on): what a harness waits for before it
    /// writes a dump request.
    first_present_logged: bool,
    /// Run after every drain (the GPU process wakes the producer's fence sleepers).
    pub(crate) on_drain: Option<Arc<dyn Fn() + Send + Sync>>,
    /// When the hello's live words (memory pressure, bytes allocated) were last refreshed.
    live_at: Option<Instant>,
    /// This executor's completeness stats line (None: `VMMATE_STATS_LINE=0`).
    stats: Option<Arc<crate::statline::Entry>>,
}

/// The executor's stats-line keys (docs/designs/frame-metrics.md "Completeness stats line").
const EXEC_KEYS: &[&str] = &[
    "cmds",
    "draws",
    "presents",
    "errors",
    "xlate_fail",
    "xlate_fail_dxbc",
    "xlate_fail_dxil",
    "xlate_fail_append",
    "gpu_hangs",
    "indirect_dropped",
    "indirect_splits",
];

/// What the executor's stats line reads: the executor's published counters (relaxed loads).
struct ExecCounts(Arc<vmmate_gpu::LiveCounts>);

impl crate::statline::Counts for ExecCounts {
    fn keys(&self) -> &'static [&'static str] {
        EXEC_KEYS
    }

    fn read(&self, totals: &mut Vec<u64>, kinds: &mut Vec<(&'static str, u64)>) {
        let ld = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
        let l = &*self.0;
        let (dxbc, dxil) = (ld(&l.xlate_fail_dxbc), ld(&l.xlate_fail_dxil));
        totals.extend([
            ld(&l.commands),
            ld(&l.draws),
            ld(&l.presents),
            ld(&l.errors),
            dxbc + dxil,
            dxbc,
            dxil,
            ld(&l.xlate_fail_append),
            ld(&l.gpu_hangs),
            ld(&l.indirect_dropped),
            ld(&l.indirect_splits),
        ]);
        kinds.extend(
            vmmate_gpu::ExecError::KINDS
                .iter()
                .zip(&l.kinds)
                .map(|(k, n)| (*k, ld(n))),
        );
    }
}

/// The host's memory pressure for the hello's live word: 0 normal, 1 warn, 2 critical
/// (`kern.memorystatus_vm_pressure_level`: 1, 2, 4; unreadable: normal).
fn memory_pressure() -> u32 {
    let mut level: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name, an int-sized out buffer and its length.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    match (r, level) {
        (0, 2) => 1,
        (0, 4) => 2,
        _ => 0,
    }
}

/// Executor counters per interval (deltas of [`vmmate_gpu::Stats`]) plus the time the
/// kicks spent draining (app thread, synchronous).
struct ExecProfile {
    period: Duration,
    since: Instant,
    last: vmmate_gpu::Stats,
    drains: u64,
    drain_ns: u64,
    /// The interval's drains split (FC1, docs/designs/exec-frame-cost.md).
    kick: Kick,
    /// The process's page-ins and involuntary context switches at the last line.
    rusage: (u64, u64),
}

/// What drains spent, read on the draining thread (FC1): its CPU time, render pipelines' first
/// uses (`Executor::first_use_us`, waits for worker builds included) and the Metal timing split
/// (`vmmate_metal::timing`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Kick {
    cpu_ns: u64,
    first_use_us: u64,
    metal: vmmate_metal::timing::Totals,
}

impl Kick {
    fn now(exec: &vmmate_gpu::Executor) -> Kick {
        Kick {
            cpu_ns: thread_cpu_ns(),
            first_use_us: exec.first_use_us(),
            metal: vmmate_metal::timing::totals(),
        }
    }

    fn since(self, e: Kick) -> Kick {
        Kick {
            cpu_ns: self.cpu_ns.saturating_sub(e.cpu_ns),
            first_use_us: self.first_use_us.saturating_sub(e.first_use_us),
            metal: self.metal.since(e.metal),
        }
    }

    fn plus(self, o: Kick) -> Kick {
        Kick {
            cpu_ns: self.cpu_ns.saturating_add(o.cpu_ns),
            first_use_us: self.first_use_us.saturating_add(o.first_use_us),
            metal: self.metal.plus(o.metal),
        }
    }
}

/// CPU time this thread has run, in nanoseconds (`CLOCK_THREAD_CPUTIME_ID`; 0 if unavailable).
fn thread_cpu_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec through a valid pointer.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// The process's page-ins and involuntary context switches so far (`getrusage`).
fn rusage() -> (u64, u64) {
    // SAFETY: rusage is plain integers (all-zero is valid); getrusage fills it through a valid
    // pointer.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return (0, 0);
    }
    (ru.ru_majflt as u64, ru.ru_nivcsw as u64)
}

/// The profile's kick-split line (FC1, docs/designs/exec-frame-cost.md): per second of the
/// interval, the drains' wall time and the draining thread's CPU time; of the wall time, Metal
/// compiles, waits for a build another thread runs, blocking GPU waits, Metal object creation and
/// the rest (encoding and everything else); render pipelines' first uses (overlaps compile and
/// build_wait); the prewarm queue; the process's page-ins and involuntary context switches; the
/// vertex repacks (FC1 Part 2: copies, KB written, arena hits, arenas made, arenas evicted), then
/// the arenas made since the executor started, those kept now and their KB, those dropped with
/// their source gone, evicted by the byte cap, and remade on a producer-memory conflict
/// (`arenas`, totals: an executor makes most arenas before the frames a window measures, so their
/// rate alone reads 0); last, the per-draw copies by why no arena served them (switch off,
/// stride 0, no vertex range, a window past 64 MiB; `restrides[5..]`).
#[allow(
    clippy::too_many_arguments,
    reason = "one interval's counters, each printed once; a struct would only be filled for this call"
)]
fn kick_line(
    handle: u64,
    s: f64,
    presents: u64,
    drain_ns: u64,
    k: &Kick,
    queue: (u64, u64),
    ru: (u64, u64),
    restrides: [u64; 9],
    arenas: [u64; 6],
) -> String {
    let ms = |ns: u64| ns as f64 / 1e6 / s;
    let per = |n: u64| n as f64 / s;
    let m = &k.metal;
    let rest = drain_ns
        .saturating_sub(m.compile_ns)
        .saturating_sub(m.build_wait_ns)
        .saturating_sub(m.wait_ns)
        .saturating_sub(m.create_ns);
    format!(
        "winemagic gpu {handle} kick {s:.1}s: presents {:.1}/s; drain {:.1}ms/s cpu {:.1}ms/s; compile {:.1}ms/s ({:.1}/s) build_wait {:.1}ms/s ({:.1}/s) gpu_wait {:.1}ms/s ({:.1}/s) create {:.1}ms/s ({:.1}/s) rest {:.1}ms/s; first_use {:.1}ms/s; prewarm_queue {} max {}; majflt {:.1}/s nivcsw {:.1}/s; restrides {:.1}/s ({:.0}KB/s) hits {:.1}/s arenas {:.1}/s evictions {:.1}/s; arenas_made {} arenas_live {} arena_kb {} arena_dropped {} arena_cap_evictions {} arena_conflicts {}; per_draw_off {:.1}/s per_draw_stride0 {:.1}/s per_draw_no_range {:.1}/s per_draw_window {:.1}/s",
        per(presents),
        ms(drain_ns),
        ms(k.cpu_ns),
        ms(m.compile_ns),
        per(m.compiles),
        ms(m.build_wait_ns),
        per(m.build_waits),
        ms(m.wait_ns),
        per(m.waits),
        ms(m.create_ns),
        per(m.creates),
        ms(rest),
        k.first_use_us as f64 / 1e3 / s,
        queue.0,
        queue.1,
        per(ru.0),
        per(ru.1),
        per(restrides[0]),
        restrides[1] as f64 / 1e3 / s,
        per(restrides[2]),
        per(restrides[3]),
        per(restrides[4]),
        arenas[0],
        arenas[1],
        arenas[2] / 1024,
        arenas[3],
        arenas[4],
        arenas[5],
        per(restrides[5]),
        per(restrides[6]),
        per(restrides[7]),
        per(restrides[8]),
    )
}

impl ExecProfile {
    fn from_env() -> Option<ExecProfile> {
        let secs: u64 = vmmate_brand::var("VMMATE_D3D_PROFILE").ok()?.parse().ok()?;
        if secs == 0 {
            return None;
        }
        vmmate_metal::timing::enable();
        Some(ExecProfile {
            period: Duration::from_secs(secs),
            since: Instant::now(),
            last: vmmate_gpu::Stats::default(),
            drains: 0,
            drain_ns: 0,
            kick: Kick::default(),
            rusage: rusage(),
        })
    }

    fn record(
        &mut self,
        handle: u64,
        drain: Duration,
        kick: Kick,
        exec: &mut vmmate_gpu::Executor,
    ) {
        self.drains += 1;
        self.drain_ns += drain.as_nanos() as u64;
        self.kick = self.kick.plus(kick);
        let dt = self.since.elapsed();
        if dt < self.period {
            return;
        }
        let now = &exec.stats();
        let s = dt.as_secs_f64();
        let (a, b) = (&self.last, now);
        let per = |x: u64, y: u64| (y.saturating_sub(x)) as f64 / s;
        eprintln!(
            "winemagic gpu {handle} profile {s:.1}s: drains {:.1}/s {:.1}ms/s; cmds {:.0}/s; draws {:.0}/s; passes {:.1}/s; dispatches {:.1}/s; cmdbufs {:.1}/s; errors {:.1}/s; renamed {:.1}/s; mem_switches {:.1}/s; blit_uploads {:.1}/s; blit_buf {:.1}/s; sync_uploads {:.1}/s; gpu_write_syncs {:.1}/s; readbacks {:.1}/s (ahead {:.1}/s); reuses {:.1}/s; shaders {:.1}/s translate {:.1}ms/s compile {:.1}ms/s; pipelines {:.1}/s {:.1}ms/s; realigns {:.1}/s ({:.0}KB/s); mtlbufs {:.1}/s; upload_ring {:.0}KB/s chunks {:.1}/s waits {:.1}/s (timed out {:.1}/s); encoders {:.1}/s (resumed: commit {:.1}/s blit {:.1}/s compute {:.1}/s other {:.1}/s; clears {:.1}/s +{:.1}/s grouped); folded {:.1}/s; merged {:.1}/s of same-target {:.1}/s; hoisted {:.1}/s; jobs {:.1}/s; gs_draws {:.1}/s (dropped {:.1}/s); tess_prepasses {:.1}/s (tess_hoisted {:.1}/s tess_splits {:.1}/s); gpu {:.1}ms/s; keepalive {:.1}/s {:.1}ms/s locked {:.1}/s; prewarm hints {} (dropped {}) built {} ({:.0}ms) ready {} waited {} (taken over {}); compile_waits {} skipped_draws {}; empty_pass {:.0}kpx/s; uav_clears {:.1}/s {:.0}KB/s; inpass_resolves {:.1}/s (hinted {:.1}/s) resolve_skips {:.1}/s store_skips {:.1}/s; indirect_dropped {:.1}/s indirect_splits {:.1}/s indirect_skipped_uncompiled={:.1}/s indirect_miss_syncs={:.1}/s indirect_miss_unqueued={:.1}/s",
            self.drains as f64 / s,
            self.drain_ns as f64 / 1e6 / s,
            per(a.commands, b.commands),
            per(a.draws, b.draws),
            per(a.passes, b.passes),
            per(a.dispatches, b.dispatches),
            per(a.command_buffers, b.command_buffers),
            per(a.errors, b.errors),
            per(a.renamed_buffers, b.renamed_buffers),
            per(a.memory_switches, b.memory_switches),
            per(a.blit_uploads, b.blit_uploads),
            per(a.blit_buffer_updates, b.blit_buffer_updates),
            per(a.sync_uploads, b.sync_uploads),
            per(a.gpu_write_syncs, b.gpu_write_syncs),
            per(a.readbacks, b.readbacks),
            per(a.async_readbacks, b.async_readbacks),
            per(a.buffer_reuses, b.buffer_reuses),
            per(a.shaders_compiled, b.shaders_compiled),
            per(a.shader_translate_us, b.shader_translate_us) / 1e3,
            per(a.shader_compile_us, b.shader_compile_us) / 1e3,
            per(a.pipelines_built, b.pipelines_built),
            per(a.pipeline_build_us, b.pipeline_build_us) / 1e3,
            per(a.index_realigns, b.index_realigns),
            per(a.index_realign_bytes, b.index_realign_bytes) / 1e3,
            per(a.buffers_created, b.buffers_created),
            per(a.upload_ring_bytes, b.upload_ring_bytes) / 1e3,
            per(a.upload_ring_chunks, b.upload_ring_chunks),
            per(a.upload_ring_waits, b.upload_ring_waits),
            per(a.upload_ring_wait_timeouts, b.upload_ring_wait_timeouts),
            per(a.render_encoders, b.render_encoders),
            per(a.reopen_commit, b.reopen_commit),
            per(a.reopen_blit, b.reopen_blit),
            per(a.reopen_compute, b.reopen_compute),
            per(a.reopen_other, b.reopen_other),
            per(a.clears, b.clears),
            per(a.grouped_clears, b.grouped_clears),
            per(a.folded_clears, b.folded_clears),
            per(a.merged_passes, b.merged_passes),
            per(a.same_target_passes, b.same_target_passes),
            per(a.hoisted_uploads, b.hoisted_uploads),
            per(a.jobs, b.jobs),
            per(a.gs_draws, b.gs_draws),
            per(a.gs_dropped, b.gs_dropped),
            per(a.tess_prepasses, b.tess_prepasses),
            per(a.tess_hoisted, b.tess_hoisted),
            per(a.tess_splits, b.tess_splits),
            per(a.gpu_us, b.gpu_us) / 1e3,
            per(a.keepalive_spins, b.keepalive_spins),
            per(a.keepalive_gpu_us, b.keepalive_gpu_us) / 1e3,
            per(a.keepalive_locked_pauses, b.keepalive_locked_pauses),
            b.prewarm_hints,
            b.prewarm_hints_dropped,
            b.prewarm_built,
            b.prewarm_build_us as f64 / 1e3,
            b.prewarm_ready,
            b.prewarm_waited,
            b.prewarm_taken_over,
            b.compile_waits,
            b.skipped_draws,
            per(a.empty_pass_kpixels, b.empty_pass_kpixels),
            per(a.uav_clears, b.uav_clears),
            per(a.uav_clear_bytes, b.uav_clear_bytes) / 1024.0,
            per(a.inpass_resolves, b.inpass_resolves),
            per(a.hinted_resolves, b.hinted_resolves),
            per(a.resolve_skips, b.resolve_skips),
            per(a.store_skips, b.store_skips),
            per(a.indirect_dropped, b.indirect_dropped),
            per(a.indirect_splits, b.indirect_splits),
            per(a.indirect_skipped_uncompiled, b.indirect_skipped_uncompiled),
            per(a.indirect_miss_syncs, b.indirect_miss_syncs),
            per(a.indirect_miss_unqueued, b.indirect_miss_unqueued),
        );
        // the host-wide GS/stream-output token (VMMATE_GPU_SO_SERIAL=1, gpu-so-serial.md), when
        // marked commits asked for it in this interval
        if b.so_serial_commits != a.so_serial_commits {
            eprintln!(
                "winemagic gpu {handle} so_serial {s:.1}s: commits {:.1}/s waits {:.1}/s wait {:.2}ms/s takeovers {} timeout {} bypass {}",
                per(a.so_serial_commits, b.so_serial_commits),
                per(a.so_serial_waits, b.so_serial_waits),
                per(a.so_serial_wait_us, b.so_serial_wait_us) / 1e3,
                b.so_serial_takeovers,
                b.so_serial_timeout,
                b.so_serial_bypass,
            );
        }
        // D3D12 ExecuteIndirect's GPU route with root arguments (boundary counters,
        // docs/designs/d3d12-gpu-indirect.md phase 2), when it ran or its kernel failed
        if b.indirect_calls != a.indirect_calls || b.indirect_root_fill_failed != 0 {
            let fills = b.indirect_root_fills.saturating_sub(a.indirect_root_fills);
            let resident = b
                .indirect_root_fill_buffers
                .saturating_sub(a.indirect_root_fill_buffers);
            eprintln!(
                "winemagic gpu {handle} indirect {s:.1}s: calls {:.1}/s root_fills {:.1}/s validations {:.1}/s splits {:.1}/s refused {:.1}/s incomplete {:.1}/s; root_buffers {} resident/fill {:.1} tables {:.1}/s; pin_refusals {:.1}/s; fill_failed {}",
                per(a.indirect_calls, b.indirect_calls),
                per(a.indirect_root_fills, b.indirect_root_fills),
                per(a.indirect_call_validations, b.indirect_call_validations),
                per(a.indirect_splits, b.indirect_splits),
                per(a.indirect_roots_refused, b.indirect_roots_refused),
                per(
                    a.indirect_root_fills_incomplete,
                    b.indirect_root_fills_incomplete
                ),
                b.indirect_root_buffers,
                if fills == 0 {
                    0.0
                } else {
                    resident as f64 / fills as f64
                },
                per(a.indirect_root_tables, b.indirect_root_tables),
                per(a.buffer_pin_refusals, b.buffer_pin_refusals),
                b.indirect_root_fill_failed,
            );
        }
        let ru = rusage();
        eprintln!(
            "{}",
            kick_line(
                handle,
                s,
                b.presents.saturating_sub(a.presents),
                self.drain_ns,
                &self.kick,
                exec.prewarm_queue(),
                (
                    ru.0.saturating_sub(self.rusage.0),
                    ru.1.saturating_sub(self.rusage.1)
                ),
                [
                    b.restrides.copies.saturating_sub(a.restrides.copies),
                    b.restrides.bytes.saturating_sub(a.restrides.bytes),
                    b.restrides.hits.saturating_sub(a.restrides.hits),
                    b.restrides.arenas.saturating_sub(a.restrides.arenas),
                    b.restrides.evictions.saturating_sub(a.restrides.evictions),
                    b.restrides
                        .per_draw_off
                        .saturating_sub(a.restrides.per_draw_off),
                    b.restrides
                        .per_draw_stride0
                        .saturating_sub(a.restrides.per_draw_stride0),
                    b.restrides
                        .per_draw_no_range
                        .saturating_sub(a.restrides.per_draw_no_range),
                    b.restrides
                        .per_draw_window
                        .saturating_sub(a.restrides.per_draw_window),
                ],
                [
                    b.restrides.arenas,
                    b.restrides.live,
                    b.restrides.live_bytes,
                    b.restrides.dropped,
                    b.restrides.cap_evictions,
                    b.restrides.conflicts,
                ],
            )
        );
        let (records, dropped) = exec.take_pipe_records();
        for r in &records {
            eprintln!("{}", r.line());
        }
        if dropped > 0 {
            eprintln!("vmmate-gpu: pipe: v1 dropped={dropped}");
        }
        self.rusage = ru;
        self.kick = Kick::default();
        // async compute lanes (VMMATE_D3D12_ASYNC_COMPUTE=1, docs/designs/d3d12-async-compute.md)
        // (also when only the lane bookkeeping grew, which stays 0 without a lane record)
        if b.lane_segments > a.lane_segments
            || b.lane_errors > a.lane_errors
            || b.lane_tracked > a.lane_tracked
        {
            let frames = b.presents.saturating_sub(a.presents).max(1) as f64;
            let pf = |x: u64, y: u64| y.saturating_sub(x) as f64 / frames;
            eprintln!(
                "winemagic gpu {handle} async-compute {s:.1}s: frames {frames:.0}; segments/frame {:.2}; lane cmdbufs/frame {:.2}; signals/frame {:.2}; cross-queue waits/frame {:.2}; compute {:.3}ms/frame; overlapped with other work {:.3}ms/frame; demotions {}; hazards {}; errors {}; lane bookkeeping/frame {:.2}",
                pf(a.lane_segments, b.lane_segments),
                pf(a.lane_cbs, b.lane_cbs),
                pf(a.lane_signals, b.lane_signals),
                pf(a.lane_waits, b.lane_waits),
                pf(a.lane_gpu_us, b.lane_gpu_us) / 1e3,
                pf(a.lane_overlap_us, b.lane_overlap_us) / 1e3,
                b.lane_demotions - a.lane_demotions.min(b.lane_demotions),
                b.lane_hazards - a.lane_hazards.min(b.lane_hazards),
                b.lane_errors - a.lane_errors.min(b.lane_errors),
                pf(a.lane_tracked, b.lane_tracked),
            );
        }
        self.last = *now;
        self.since = Instant::now();
        self.drains = 0;
        self.drain_ns = 0;
    }
}

// SAFETY: the heap pointer is plain shared memory that stays valid until detach (the
// attach contract); the session is only used under its mutex.
unsafe impl Send for Session {}

impl Session {
    /// Debugging aid (with `VMMATE_D3D_PROFILE` on): a request line in
    /// `<prefix>/drive_c/vmmate/gpu-dump` ("<frames ahead> <first pass> <passes>
    /// [d=<first>:<count>] [what=...] [cap=...] [budget=...]", vmmate-gpu `DumpRequest`)
    /// dumps that frame's pass and dispatch outputs to
    /// `drive_c/vmmate/dump/g<session>-f<frame>-p<pid>/` (checked once a second; the file is
    /// read without following links, docs/designs/d3d12-ue3-pass-readback.md).
    fn poll_dump_request(&mut self) {
        let now = Instant::now();
        if self
            .dump_checked
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
        {
            return;
        }
        self.dump_checked = Some(now);
        let Some(prefix) = std::env::var_os("WINEPREFIX") else {
            return;
        };
        let prefix = std::path::PathBuf::from(prefix);
        // the request a written (or dropped) dump answered goes, so a later launch of this
        // prefix is not armed by it (unless it was rewritten since)
        if !self.executor.dump_armed()
            && let Some(seen) = self.dump_answered.take()
        {
            vmmate_gpu::remove_dump_request(&prefix, seen);
        }
        // (stat'ed once a second; read only when its modification time changed)
        let Some((modified, spec)) = vmmate_gpu::read_dump_request(&prefix, self.dump_mtime) else {
            return;
        };
        self.dump_mtime = Some(modified);
        let handle = self.handle;
        match vmmate_gpu::DumpRequest::parse(spec.trim()) {
            Ok(req) => {
                let presents = self.executor.stats().presents;
                let frame = presents + req.ahead;
                // (a new folder each time: the time makes a reused session, frame and pid
                // distinct, and the writer refuses a folder that exists)
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis());
                let folder = format!("g{handle}-f{frame}-p{}-t{nonce}", std::process::id());
                eprintln!(
                    "winemagic gpu {handle}: dumping frame {frame} (presents now {presents}) to drive_c/vmmate/dump/{folder}: {req}"
                );
                let parts = ["drive_c", "vmmate", "dump", &folder]
                    .map(String::from)
                    .to_vec();
                self.executor.set_dump(prefix, parts, frame, req);
                self.dump_answered = Some(modified);
            }
            Err(e) => eprintln!("winemagic gpu {handle}: gpu-dump request refused: {e}"),
        }
    }

    /// Drains the ring; each Present goes to the window's frame. `app_thread`: the caller
    /// is a Wine thread (placements are looked up, else taken from `places`).
    fn drain(&mut self, app_thread: bool, places: &Places) {
        let locate = match (app_thread, self.place) {
            (true, Some(f)) => Locate::Glue(f),
            _ => Locate::Known,
        };
        // the executor thread drains with app_thread false
        self.drain_located(locate, places, !app_thread && kick_async_switch());
    }

    /// Shows the Presents the headless frame cap deferred whose time came (no newer Present of
    /// their window since): a whole copy of each one's image. Returns when the next is due.
    fn present_deferred(&mut self, places: &Places) -> Option<Instant> {
        let mut sink = FrameSink {
            locate: Locate::Known,
            places,
            pacer: &mut self.pacer,
            perf: self.perf.as_mut(),
            timer: true,
        };
        self.executor.present_deferred(Instant::now(), &mut sink);
        self.executor.deferred_due()
    }

    /// [`Session::drain`] with an explicit placement lookup (the GPU process asks the app).
    /// `timer`: the session's executor thread shows what this drain defers.
    pub(crate) fn drain_located(&mut self, locate: Locate<'_>, places: &Places, timer: bool) {
        let heap: &mut [u8] = if self.heap.is_null() || self.heap_len == 0 {
            &mut []
        } else {
            // SAFETY: attach contract: `heap_len` bytes valid until detach. The producer is
            // blocked in kick/detach while we run, and writes no range a `Readback` targets
            // until that readback's fence completes (synchronous unix call).
            unsafe { std::slice::from_raw_parts_mut(self.heap, self.heap_len) }
        };
        let mut sink = FrameSink {
            locate,
            places,
            pacer: &mut self.pacer,
            perf: self.perf.as_mut(),
            timer,
        };
        // A ring error is reported (logged) by the executor when it stops; later kicks
        // return the same error without doing work.
        let t0 = self
            .profile
            .as_ref()
            .map(|_| (Instant::now(), Kick::now(&self.executor)));
        let presents = vmmate_gpu::vsync::publishes().then(|| self.executor.stats().presents);
        let _ = self
            .executor
            .drain_with(&mut self.consumer, heap, &mut sink);
        self.executor.publish_live();
        // VS1 (VMMATE_VSYNC=real or observe): after a drain that carried a Present, the
        // display's latest vblank for the app side. This session is the ring's only consumer
        // and its drains are serialized by the session lock.
        if presents.is_some_and(|p| self.executor.stats().presents != p)
            && let Some(v) = vmmate_gpu::vsync::snapshot()
        {
            self.consumer.publish_vblank(&v);
        }
        if let (Some(p), Some((t0, k0))) = (self.profile.as_mut(), t0) {
            let kick = Kick::now(&self.executor).since(k0);
            p.record(self.handle, t0.elapsed(), kick, &mut self.executor);
            if !self.first_present_logged && self.executor.stats().presents > 0 {
                self.first_present_logged = true;
                eprintln!(
                    "winemagic gpu {}: first present (profile on: gpu-dump requests are read)",
                    self.handle
                );
            }
            self.poll_dump_request();
        }
        if !self.region_logged && self.executor.stats().region_presents > 0 {
            self.region_logged = true;
            eprintln!("winemagic gpu: presents copy only their dirty region (Present1)");
        }
        if !self.zero_copy_logged && self.executor.stats().zero_copy_presents > 0 {
            self.zero_copy_logged = true;
            eprintln!("winemagic gpu: presents go zero-copy (GPU copy into the frame)");
        }
        if self
            .live_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.live_at = Some(Instant::now());
            self.consumer
                .set_gpu_live(memory_pressure(), self.executor.device_allocated_size());
        }
        if present_cap().counts()
            && let Some(s) = PRESENT_WAITS.take(mono_ns().max(1))
            && present_cap().lines()
        {
            eprintln!("winemagic gpu: {}", s.line("display"));
        }
        if let Some(f) = &self.on_drain {
            f();
        }
    }
}

#[path = "inproc.rs"]
mod inproc;

/// Window `root`'s frame is gone: its in-process layer (PR1) is released.
pub(crate) fn inproc_forget(root: u64) {
    if inproc::enabled() {
        inproc::forget(root);
    }
}

/// How a drain finds a Present's window placement.
pub(crate) enum Locate<'a> {
    /// Ask the C glue (the caller is a Wine thread), remembering the answer in `places`.
    Glue(PlaceFn),
    /// Only placements an app thread looked up before (`places`; the executor thread).
    Known,
    /// Ask the process that owns the windows (the GPU process: a round trip to the app),
    /// remembering the answer in `places`. None: unknown window.
    Remote(&'a mut dyn FnMut(u64) -> Option<(u64, i32, i32)>),
}

/// Where a window's presents land: its top-level ancestor and the screen position of its
/// client origin. Looked up with `place` (a Wine thread) and remembered in `places`, else
/// (the executor thread) the placement an app thread last looked up.
fn locate(place: Option<PlaceFn>, places: &Places, hwnd: u64) -> (u64, i32, i32) {
    match place {
        Some(f) => locate_with(&mut Locate::Glue(f), places, hwnd),
        None => locate_with(&mut Locate::Known, places, hwnd),
    }
}

fn locate_with(how: &mut Locate<'_>, places: &Places, hwnd: u64) -> (u64, i32, i32) {
    let (mut root, mut x, mut y) = (hwnd, 0i32, 0i32);
    // VMMATE_PLACE_CACHE: a Wine thread's lookup answered from the cache (placecache.rs)
    let cache = &crate::placecache::CACHE;
    let cached = (matches!(how, Locate::Glue(_)) && crate::placecache::on())
        .then(|| (cache.generation(), Instant::now()));
    if cached.is_some()
        && let Some((lookups, hits)) = cache.report_due()
    {
        eprintln!("winemagic gpu: place cache: {hits} of {lookups} present placements cached");
    }
    if let Some((_, now)) = cached
        && let Some(p) = cache.hit(hwnd, now)
    {
        remember(places, hwnd, p);
        return p;
    }
    let trip = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
    let counted = || {
        if let Some(t0) = trip {
            use vmmate_bstats::{col, unix};
            unix::add(col::PLACE_CALLS, 1);
            unix::add(col::PLACE_NS, unix::mono_ns().saturating_sub(t0));
        }
    };
    match how {
        Locate::Known => {
            return places
                .lock()
                .ok()
                .and_then(|p| p.get(&hwnd).copied())
                .unwrap_or((hwnd, 0, 0));
        }
        // SAFETY: C callback contract (writes the three outputs, may leave them unchanged).
        Locate::Glue(place) => unsafe { place(hwnd, &mut root, &mut x, &mut y) },
        Locate::Remote(ask) => match ask(hwnd) {
            Some(p) => (root, x, y) = p,
            None => {
                counted();
                return (hwnd, 0, 0);
            }
        },
    }
    counted();
    if root == 0 {
        root = hwnd;
    }
    // only windows of this process: another process's moves reach no hook here
    if let Some((generation, now)) = cached
        && crate::owns_frame(root)
    {
        cache.store(hwnd, generation, (root, x, y), now);
    }
    remember(places, hwnd, (root, x, y));
    (root, x, y)
}

/// Remembers a window's placement for later drains on the executor thread.
pub(crate) fn remember(places: &Places, hwnd: u64, (root, x, y): (u64, i32, i32)) {
    if let Ok(mut p) = places.lock() {
        // A handful of windows per device; bounded anyway (stale handles drop out).
        if p.len() >= 64 && !p.contains_key(&hwnd) {
            p.clear();
        }
        p.insert(hwnd, (root, x, y));
    }
}

/// Presents go to the root window's frame at the client origin: copied there by the GPU
/// (zero-copy, asynchronous) when the texture allows it, else read back and blitted.
struct FrameSink<'a, 'l> {
    locate: Locate<'l>,
    places: &'a Places,
    pacer: &'a mut Pacer,
    perf: Option<&'a mut crate::perf::Perf>,
    /// An executor thread's timer shows what this drain defers (`headless_cap::applies`).
    timer: bool,
}

/// The HUD box for `text` as a BGRA image at [`HUD_INSET`].
fn hud_overlay(text: &str) -> vmmate_gpu::Overlay {
    let (w, h) = crate::hud::size(text);
    let mut bgra = vec![0u8; w * h * 4];
    crate::hud::draw(&mut bgra, w * 4, w, h, 0, 0, text);
    vmmate_gpu::Overlay {
        bgra,
        width: w as u32,
        height: h as u32,
        x: HUD_INSET as u32,
        y: HUD_INSET as u32,
    }
}

/// Monotonic nanoseconds for the frame metrics (one origin per process).
fn mono_ns() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// PC1 present-cap (`VMMATE_PRESENT_CAP=0|1|log`, read once; docs/designs/present-cap.md):
/// `log` counts this process's present waits by cause into one `present-wait: display` line a
/// second, `1` also drops sync-0 frame presents that would wait for the publication backlog.
fn present_cap() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| {
        let m = Mode::parse(std::env::var("VMMATE_PRESENT_CAP").ok().as_deref());
        if m.counts() {
            eprintln!("winemagic gpu: VMMATE_PRESENT_CAP={m:?}: present waits by cause (present-wait: lines)");
        }
        m
    })
}

/// This process's display-side present waits (executor, presenter and feed threads).
static PRESENT_WAITS: Counters = Counters::new();

/// Present waits are timed (the line or the boundary counters are on).
fn waits_timed() -> bool {
    present_cap().counts() || vmmate_bstats::enabled()
}

/// A display-side wait of `ns` for `cause`.
fn present_waited(cause: Cause, ns: u64) {
    use vmmate_bstats::col;
    if present_cap().counts() {
        PRESENT_WAITS.wait(cause, ns);
    }
    let c = match cause {
        Cause::Pace => col::PW_PACE_NS,
        Cause::Queue => col::PW_QUEUE_NS,
        Cause::Seq => col::PW_SEQ_NS,
        Cause::Waitable => col::PW_WAITABLE_NS,
        Cause::Feed => col::PW_FEED_NS,
        Cause::Other => col::PW_OTHER_NS,
    };
    vmmate_bstats::unix::add(c, ns);
}

/// Waits for a feed to take the previous image (FIFO presents), timed as [`Cause::Feed`].
fn feed_wait(wait: vmmate_gpu::FeedWait) {
    if !waits_timed() {
        wait.wait();
        return;
    }
    let t = Instant::now();
    wait.wait();
    present_waited(Cause::Feed, t.elapsed().as_nanos() as u64);
}

/// Pixel (4, 4) of the presented image: where the HUD box goes.
const HUD_INSET: i32 = 4;

impl Sink for FrameSink<'_, '_> {
    fn present(&mut self, f: &Frame<'_>) {
        let (root, x, y) = locate_with(&mut self.locate, self.places, f.hwnd);
        let hud = self.perf.as_ref().and_then(|p| p.hud(f.hwnd));
        if let Some(text) = hud {
            // The HUD goes into a copy of the read-back image (one publication, its dirty
            // rect unchanged); opt-in, so the copy costs nothing by default.
            let mut px = f.pixels.to_vec();
            let (w, h) = (f.width as usize, f.height as usize);
            let i = HUD_INSET as usize;
            crate::hud::draw(&mut px, w * 4, w, h, i, i, text);
            crate::registry_blit_of(f.hwnd, root, x, y, f.width, f.height, &px, false);
            return;
        }
        // Metal readbacks are top-down.
        crate::registry_blit_of(f.hwnd, root, x, y, f.width, f.height, f.pixels, false);
    }

    fn overlay(&mut self, hwnd: u64) -> Option<vmmate_gpu::Overlay> {
        // The HUD over a CAMetalLayer Present (desktop display): drawn on the CPU into a
        // small BGRA image the executor blits over the copy it presents.
        let text = self.perf.as_ref()?.hud(hwnd)?;
        Some(hud_overlay(text))
    }

    fn visible(&mut self, hwnd: u64) -> bool {
        // The top-level window's frame says whether it is shown (WS_VISIBLE); a window
        // without a frame (a desktop window's layer) counts as shown.
        let (root, _, _) = locate_with(&mut self.locate, self.places, hwnd);
        let mut shown = true;
        crate::with_window_frame(root, |fr| shown = fr.read_u32(100) != crate::HIDDEN);
        shown
    }

    fn target(&mut self, p: &PresentInfo) -> Target {
        let cap = present_cap();
        if cap.counts() && !p.deferred {
            PRESENT_WAITS.present(p.sync_interval);
        }
        if p.sync_interval > 0 && !p.deferred {
            // VS1: a paced Present keeps the display link running (layer windows too, which
            // Core Animation paces: the app side's clock still follows the display).
            vmmate_gpu::vsync::demand();
        }
        if let Some(perf) = self.perf.as_mut().filter(|_| !p.deferred) {
            perf.present_frame(p.hwnd, p.sync_interval, mono_ns(), {
                let (upscaled, generated, gen_skipped) = vmmate_gpu::perfmode_counters();
                crate::perf::ExecCounters {
                    compile_waits: p.compile_waits,
                    skipped_draws: p.skipped_draws,
                    upscaled,
                    generated,
                    gen_skipped,
                }
            });
        }
        // A winemac desktop window with a Metal layer: drawn there (Core Animation paces
        // it to the display when the sync interval asks for it).
        // PR1 (VMMATE_PRESENT_INPROC=1): an in-process layer the presenter hosts; Core Animation
        // paces it like a winemac layer. Every Present steps the link (one that cannot go to a
        // layer withdraws its offer, so a host never covers a window that stopped feeding it).
        let inproc = if inproc::enabled() && !p.deferred {
            let other_layer = window_layer(p.hwnd).is_some();
            let (root, x, y) = locate_with(&mut self.locate, self.places, p.hwnd);
            inproc::route(p, root, x, y, &self.locate, other_layer)
        } else {
            inproc::Route::Frame
        };
        if p.zero_copy
            && let Some(l) = window_layer(p.hwnd)
        {
            return Target::Layer(l);
        }
        let inproc = match inproc {
            inproc::Route::Layer(l) => return Target::Layer(l),
            inproc::Route::Both(l, hosted) => Some((l, hosted)),
            inproc::Route::Frame => None,
        };
        // a hosted layer's feed paces the keepalive's Present; the frame copy waits for nothing
        if !p.deferred && !inproc.as_ref().is_some_and(|(_, hosted)| *hosted) {
            let paced = (p.sync_interval > 0 && waits_timed()).then(Instant::now);
            self.pacer
                .pace(p.sync_interval, Instant::now(), crate::pace::precise_sleep);
            if let Some(t) = paced {
                present_waited(Cause::Pace, t.elapsed().as_nanos() as u64);
            }
        }
        if !p.zero_copy {
            return Target::Cpu;
        }
        let (root, x, y) = locate_with(&mut self.locate, self.places, p.hwnd);
        // performance mode interp: a frame window's Presents go through a frame
        // feed of its own, whose present stage generates and paces (zero copy has no feed); PC1,
        // the scaling and the HUD apply as on the zero-copy route
        let feed = if inproc.is_none() && vmmate_upscale::profile::Perf::current().mode.generates()
        {
            d3d_frame_feed(p.hwnd, root, x, y)
        } else {
            None
        };
        let mut feed_scaling = None;
        // No frame for the window (not exported, or gone): nothing would show it.
        let mut t = Target::Skip;
        let hud = self
            .perf
            .as_ref()
            .and_then(|pf| pf.hud(p.hwnd))
            .map(str::to_string);
        crate::with_window_frame(root, |fr| {
            // VMMATE_HEADLESS_FRAME_CAP=1: while no presenter reads the frame, one copy per
            // refresh for each window; the others are deferred one refresh, so the newest image
            // still lands when the app stops presenting (headless_cap.rs)
            if crate::headless_cap::applies(
                crate::headless_cap::on(),
                p.sync_interval,
                p.shared,
                self.timer,
            ) && fr.len.is_multiple_of(crate::FILE_ALIGN)
            {
                use crate::headless_cap::Decision;
                let (now, period) = (Instant::now(), crate::headless_cap::period());
                let reader = crate::doorbell::has_reader();
                match fr.gpu_present.cap.admit(p.hwnd, now, reader, period) {
                    Decision::Skip => {
                        fr.gpu_present.last = None;
                        t = Target::Defer(now + period);
                        return;
                    }
                    Decision::Copy { whole: true } => {
                        fr.gpu_present.sync.stale.store(true, Ordering::Release);
                    }
                    Decision::Copy { whole: false } => {}
                }
            }
            // PC1 (`VMMATE_PRESENT_CAP=1`): a sync-0 present that would make the executor wait
            // for this frame's publication backlog is dropped, unless the backstop saw drops
            // cost shown frames; the frame keeps the newest published image and the next
            // present copies whole
            let sync = &fr.gpu_present.sync;
            let inflight = sync.inflight.load(Ordering::Acquire);
            let typical = sync.publish_avg_ns.load(Ordering::Relaxed);
            let gap = sync.gap_avg_ns.load(Ordering::Relaxed);
            if !p.deferred
                && admit(
                    cap,
                    p.sync_interval,
                    inflight,
                    vmmate_gpu::MAX_QUEUED,
                    typical,
                    gap,
                ) == Admit::Drop
                && sync.backstop.allows(mono_ns())
            {
                sync.backstop.dropped();
                sync.stale.store(true, Ordering::Release);
                fr.gpu_present.last = None;
                PRESENT_WAITS.dropped();
                vmmate_bstats::unix::add(vmmate_bstats::col::PRESENT_DROP, 1);
                return;
            }
            // stretching needs the presented window's client: known for the root only
            let scaling = if root == p.hwnd {
                p.scaling
            } else {
                crate::SCALE_NONE
            };
            if feed.is_some() {
                feed_scaling = Some((scaling, hud));
                return;
            }
            t = fr.gpu_target(p.hwnd, x, y, p.width, p.height, p.dirty, scaling, hud);
            if matches!(t, Target::Gpu(_)) && inflight >= vmmate_gpu::MAX_QUEUED && waits_timed() {
                // the executor waits for the oldest publication (FramePublish's drop)
                let _ = fr.gpu_present.sync.backlog_since.compare_exchange(
                    0,
                    mono_ns().max(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
        });
        if let (Some(f), Some((scaling, hud))) = (feed, feed_scaling) {
            if let Ok(mut s) = f.show.lock() {
                (s.scaling, s.hud) = (scaling, hud);
            }
            return Target::Feed(f.feed);
        }
        match (inproc, t) {
            (Some((l, _)), Target::Gpu(g)) => Target::Both(l, g),
            // hosted: the layer alone; still offered: the frame is what the presenter shows
            (Some((l, true)), _) => Target::Layer(l),
            (_, t) => t,
        }
    }
}

/// Windows whose Presents go into a `CAMetalLayer` (winemac desktop windows: the layer of
/// the window's client surface, created by winemac on the app thread).
fn layers() -> &'static Mutex<HashMap<u64, Arc<vmmate_metal::MetalLayer>>> {
    static L: OnceLock<Mutex<HashMap<u64, Arc<vmmate_metal::MetalLayer>>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn window_layer(hwnd: u64) -> Option<Arc<vmmate_metal::MetalLayer>> {
    layers().lock().ok()?.get(&hwnd).cloned()
}

/// Presents of window `hwnd` (any session of this process) go into `layer` (a
/// `CAMetalLayer`, retained here) from now on; null: back to the window's frame. Returns 1
/// when the layer is registered (0: none or no Metal device).
///
/// # Safety
/// `layer` is null or a live `CAMetalLayer`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gpu_window_layer(hwnd: u64, layer: *mut c_void) -> i32 {
    guard("window_layer", 0, || {
        let Ok(mut l) = layers().lock() else {
            return 0;
        };
        // SAFETY: per the contract.
        let Some(layer) = (unsafe { vmmate_metal::MetalLayer::retain(layer) }) else {
            // The window's last user let go (the glue counts them): its feed stops.
            if let Some(old) = l.remove(&hwnd)
                && !l.values().any(|v| v.raw() == old.raw())
            {
                vmmate_gpu::release_layer_feed(&old);
            }
            return 0;
        };
        // The executor's device (Metal's system default) renders into its drawables.
        let Some(device) = vmmate_metal::Device::system_default() else {
            return 0;
        };
        layer.set_device(&device);
        let layer = Arc::new(layer);
        // Its feed starts here, under this map's lock: presents only find feeds (never start
        // one), so one racing the release below cannot leave a feed nobody releases.
        if let Err(e) = vmmate_gpu::open_layer_feed(&layer, &device) {
            eprintln!("winemagic: window layer feed: {e}");
            return 0;
        }
        if let Some(old) = l.insert(hwnd, layer)
            && !l.values().any(|v| v.raw() == old.raw())
        {
            vmmate_gpu::release_layer_feed(&old);
        }
        1
    })
}

/// `VkResult` errors a Vulkan present into a layer or frame returns (gfx-v3), as the
/// negative `int64_t` in place of the copy number `vmm_vk_layer_present` /
/// `vmm_vk_frame_present` return; win32u's `vkQueuePresentKHR` hands it to the app for that
/// swapchain (engine patch "win32u-vulkan-feed-present-errors"):
/// - `VK_ERROR_SURFACE_LOST_KHR`: the image is of a format the window cannot show (no present
///   of this surface ever will be: the surface, not the swapchain, is the problem; the app
///   recreates it or stops presenting instead of showing black).
/// - `VK_ERROR_OUT_OF_DATE_KHR`: an earlier image's copy into the window did not complete in
///   time (a GPU fault or stall): transient, the app recreates the swapchain and goes on, as
///   after a resize. This image is not presented. At most once per second per window
///   ([`vmmate_gpu::LayerFeed::take_fault`]).
///
/// Failures that would repeat on every present (no presenter, a copy the frame refuses, a
/// pipeline that does not compile) are not reported: each `VK_ERROR_OUT_OF_DATE_KHR` makes
/// the app recreate its swapchain, so reporting them would recreate it every frame. They
/// are logged once ([`vk_present_unshown`]) and the present returns 0 (not presented), as
/// before gfx-v3.
const VK_ERROR_SURFACE_LOST_KHR: i32 = -1_000_000_000;
const VK_ERROR_OUT_OF_DATE_KHR: i32 = -1_000_001_004;

/// `VkColorSpaceKHR` `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT`: a float swapchain image holds
/// linear light (scRGB), sRGB-encoded on the way into the window. Every other colour space
/// (`VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`, 0, the default) is shown as stored.
pub const VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT: u32 = 1_000_104_002;

/// Whether a swapchain image of colour space `color_space` holds linear light.
fn vk_linear(color_space: u32) -> bool {
    color_space == VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT
}

/// A present that failed in a way the next one will too (`what`: "layer" or "frame"):
/// logged once per API, returns 0 (not presented; the app goes on).
fn vk_present_unshown(what: &str, detail: &dyn std::fmt::Display) -> u64 {
    use std::sync::atomic::{AtomicU8, Ordering};
    static LOGGED: AtomicU8 = AtomicU8::new(0);
    let bit = if what == "frame" { 2 } else { 1 };
    if LOGGED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        eprintln!("winemagic: Vulkan {what} present: {detail}: not presented");
    }
    0
}

/// A `VkResult` error as the present functions return it (negative as `int64_t`).
fn vk_error(r: i32) -> u64 {
    i64::from(r) as u64
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum VkFailure {
    /// The image's format cannot be shown.
    Format,
    /// An earlier image's copy did not complete in time.
    Copy,
}

/// The `VkResult` error for a failed present (`what`: "layer" or "frame"), logged once per
/// kind and API.
fn vk_present_failure(what: &str, kind: VkFailure, detail: &dyn std::fmt::Display) -> u64 {
    use std::sync::atomic::{AtomicU8, Ordering};
    static LOGGED: AtomicU8 = AtomicU8::new(0);
    let (bit, r, text) = match kind {
        VkFailure::Format => (1u8, VK_ERROR_SURFACE_LOST_KHR, "VK_ERROR_SURFACE_LOST_KHR"),
        VkFailure::Copy => (2u8, VK_ERROR_OUT_OF_DATE_KHR, "VK_ERROR_OUT_OF_DATE_KHR"),
    };
    let bit = if what == "frame" { bit << 2 } else { bit };
    if LOGGED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        eprintln!("winemagic: Vulkan {what} present: {detail}: returning {text}");
    }
    vk_error(r)
}

/// Swapchain image `texture` retained, when the window can show its format.
///
/// # Safety
/// `texture` is null or a live `MTLTexture`.
unsafe fn vk_image(texture: *mut c_void) -> Result<vmmate_metal::Texture, String> {
    // SAFETY: per the contract.
    let src = unsafe { vmmate_metal::Texture::retain_2d(texture) }
        .ok_or("not a single-level 2D image of a presentable format")?;
    vmmate_gpu::frame_conversion(src.format(), true)
        .map_err(|e| format!("{e} ({:?})", src.format()))?;
    Ok(src)
}

/// The process's presenter of Vulkan swapchain images into window layers (None without a
/// Metal device).
fn vk_presenter() -> Option<&'static Mutex<vmmate_gpu::ExternalLayerPresenter>> {
    static P: OnceLock<Option<Mutex<vmmate_gpu::ExternalLayerPresenter>>> = OnceLock::new();
    P.get_or_init(|| {
        vmmate_metal::Device::system_default()
            .map(|d| Mutex::new(vmmate_gpu::ExternalLayerPresenter::new(d)))
    })
    .as_ref()
}

/// Vulkan on display "desktop" (win32u's vmmate patch): presents
/// swapchain image `texture` (an `MTLTexture` MoltenVK rendered on `queue`, an
/// `MTLCommandQueue`) into the Metal layer registered for window `hwnd`
/// ([`vmm_gpu_window_layer`]); `sync_interval` > 0: in step with the display (FIFO);
/// `color_space`: the swapchain's `VkColorSpaceKHR` ([`VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT`]:
/// a float image holds linear light). Returns the copy's number for [`vmm_vk_layer_wait`] (0:
/// not presented: no layer, or a failure the next present would repeat, logged once), or a
/// `VkResult` error as a negative `int64_t` ([`VK_ERROR_SURFACE_LOST_KHR`]: an image the
/// window cannot show; [`VK_ERROR_OUT_OF_DATE_KHR`]: an earlier copy timed out).
///
/// # Safety
/// `queue` is null or a live `MTLCommandQueue` of the system's default device, `texture`
/// null or a live `MTLTexture` of it; the texture is not written again before its copy
/// completed ([`vmm_vk_layer_wait`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vk_layer_present(
    hwnd: u64,
    queue: *mut c_void,
    texture: *mut c_void,
    sync_interval: u32,
    color_space: u32,
) -> u64 {
    crate::renderqos::frame_thread();
    guard("vk_layer_present", 0, || {
        if queue.is_null() {
            return 0;
        }
        let Some(layer) = window_layer(hwnd) else {
            return 0;
        };
        // SAFETY: per the contract.
        let src = match unsafe { vk_image(texture) } {
            Ok(src) => src,
            Err(e) => return vk_present_failure("layer", VkFailure::Format, &e),
        };
        let Some(presenter) = vk_presenter() else {
            return 0;
        };
        let Ok(feed) = vmmate_gpu::layer_feed(&layer) else {
            return 0; // the window let go of its layer meanwhile
        };
        if feed.take_fault() {
            return vk_present_failure("layer", VkFailure::Copy, &"an image's copy timed out");
        }
        // SAFETY: per the contract. The feed's slot is taken without the presenter's lock.
        let r = unsafe {
            vmmate_gpu::ExternalLayerPresenter::present_shared(
                presenter,
                queue,
                &src,
                &feed,
                sync_interval,
                vk_linear(color_space),
            )
        };
        match r {
            Ok((n, wait)) => {
                // FIFO: waits for the feed to take the previous image without the
                // presenter's lock (a hidden window must not stall other windows' presents)
                feed_wait(wait);
                n
            }
            Err(e) => vk_present_unshown("layer", &e),
        }
    })
}

/// A copy number a Vulkan present returned, as win32u hands it back to wait for: None for
/// a `VkResult` error (a negative `int64_t`, 2^63 and up), which a win32u from before
/// gfx-v3 stores as a copy number; waiting for it would wait for every copy queued by any
/// window (gfx-v3 review).
fn vk_copy_number(n: u64) -> Option<u64> {
    (n < 1 << 63).then_some(n)
}

/// Waits (at most `timeout_ms` per copy) until Vulkan layer present `n` and those before it
/// completed on the GPU (its image may then be written again); 1 when they did (and for an
/// `n` that is an error value, not a copy: nothing to wait for).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vk_layer_wait(n: u64, timeout_ms: u32) -> i32 {
    guard("vk_layer_wait", 0, || {
        let Some(n) = vk_copy_number(n) else {
            return 1;
        };
        // waited for outside the presenter's lock, which other windows' presents need
        let waits = match vk_presenter().map(Mutex::lock) {
            Some(Ok(p)) => p.pending_upto(n),
            _ => return 1,
        };
        let t = Duration::from_millis(timeout_ms.into());
        i32::from(waits.iter().all(|c| c.wait_for(t).is_some()))
    })
}

/// A window whose Vulkan presents go into its winemagic frame (display "desktop" through
/// the presenter, and headless: no winemac layer; gfx-v2): its frame feed and where the
/// window's client area is (from the last present, placed on the app thread).
struct VkFrame {
    feed: Arc<vmmate_gpu::LayerFeed>,
    place: Arc<Mutex<(u64, i32, i32)>>,
    /// Vulkan surfaces of the window ([`vmm_vk_frame`] enables minus disables).
    refs: u32,
    show: Arc<Mutex<FrameShow>>,
}

/// What a frame feed's output shows besides the image: how an image of another size than the
/// window's client is scaled (`SCALE_*`) and the HUD text. A Vulkan surface's stays
/// unscaled without a HUD; a D3D window's is set by each Present.
#[derive(Default)]
struct FrameShow {
    scaling: u32,
    hud: Option<String>,
}

fn vk_frames() -> &'static Mutex<HashMap<u64, VkFrame>> {
    static F: OnceLock<Mutex<HashMap<u64, VkFrame>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Performance mode interp's frame feeds of D3D windows, by window: the same
/// output as a Vulkan surface's ([`VkFrameOut`]), placed, scaled and given the HUD at each
/// Present.
fn d3d_frames() -> &'static Mutex<HashMap<u64, VkFrame>> {
    static F: OnceLock<Mutex<HashMap<u64, VkFrame>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A D3D frame feed and what its output shows besides the image.
struct D3dFeed {
    feed: Arc<vmmate_gpu::LayerFeed>,
    show: Arc<Mutex<FrameShow>>,
}

fn framed(root: u64) -> bool {
    let mut f = false;
    crate::with_window_frame(root, |_| f = true);
    f
}

/// Window `hwnd` is being destroyed: its D3D frame feed, and those of windows placed in its
/// frame, go (their threads stop once the Presents still holding them are done).
pub(crate) fn d3d_frames_destroyed(hwnd: u64) {
    if let Ok(mut m) = d3d_frames().lock() {
        m.retain(|&h, f| h != hwnd && f.place.lock().map_or(true, |p| p.0 != hwnd));
    }
}

/// The frame feed of D3D window `hwnd` (client origin at (`x`, `y`) in top-level window
/// `root`'s frame), started with its first Present; None when the window has no frame (the
/// feed of a window whose frame is gone is dropped) or no feed can be made. The map's lock is
/// never held while a frame is looked up or a device or feed thread is made.
fn d3d_frame_feed(hwnd: u64, root: u64, x: i32, y: i32) -> Option<D3dFeed> {
    let found = |m: &HashMap<u64, VkFrame>| {
        m.get(&hwnd).map(|f| {
            if let Ok(mut p) = f.place.lock() {
                *p = (root, x, y);
            }
            D3dFeed {
                feed: f.feed.clone(),
                show: f.show.clone(),
            }
        })
    };
    if !framed(root) {
        d3d_frames().lock().ok()?.remove(&hwnd); // presents holding the feed finish first
        return None;
    }
    // feeds of windows whose frame is gone: dropped when a new one starts and every 256 Presents
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let known = d3d_frames().lock().ok()?.contains_key(&hwnd);
    if !known || CALLS.fetch_add(1, Ordering::Relaxed).is_multiple_of(256) {
        let roots: Vec<(u64, u64)> = d3d_frames()
            .lock()
            .ok()?
            .iter()
            .map(|(&h, f)| (h, f.place.lock().map_or(0, |p| p.0)))
            .collect();
        let gone: Vec<u64> = roots
            .into_iter()
            .filter(|&(_, r)| !framed(r))
            .map(|(h, _)| h)
            .collect();
        if !gone.is_empty()
            && let Ok(mut m) = d3d_frames().lock()
        {
            for h in gone {
                m.remove(&h);
            }
        }
    }
    let existing = {
        let m = d3d_frames().lock().ok()?;
        found(&m)
    };
    if existing.is_some() {
        return existing;
    }
    let device = vmmate_metal::Device::system_default()?;
    let place = Arc::new(Mutex::new((root, x, y)));
    let show = Arc::new(Mutex::new(FrameShow::default()));
    let out = VkFrameOut {
        hwnd,
        place: place.clone(),
        presenter: vmmate_gpu::SurfacePresenter::new(device.clone()).ok(),
        pacer: Pacer::default(),
        shown: false,
        show: show.clone(),
    };
    let feed = match vmmate_gpu::LayerFeed::frame(Box::new(out), &device) {
        Ok(feed) => Arc::new(feed),
        Err(e) => {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("winemagic: perfmode interp frame feed: {e}"));
            return None;
        }
    };
    // a racing Present of the same window may have started one meanwhile: the first stays
    let mut m = d3d_frames().lock().ok()?;
    m.entry(hwnd).or_insert(VkFrame {
        feed,
        place,
        refs: 1,
        show,
    });
    found(&m)
}

/// A frame feed's output: the newest image into window `hwnd`'s frame (its root's, at the
/// client origin), through a [`vmmate_gpu::SurfacePresenter`] of its own (the gated GPU
/// copy D3D and GL frame presents use), at most once per refresh of the virtual display.
struct VkFrameOut {
    hwnd: u64,
    place: Arc<Mutex<(u64, i32, i32)>>,
    presenter: Option<vmmate_gpu::SurfacePresenter>,
    pacer: Pacer,
    /// The last `show` put its image into the frame (performance mode counts only those).
    shown: bool,
    show: Arc<Mutex<FrameShow>>,
}

impl vmmate_gpu::FrameOut for VkFrameOut {
    fn wait_due(&mut self) {
        self.pacer
            .pace(1, Instant::now(), crate::pace::precise_sleep);
    }

    fn refresh_ns(&self) -> u64 {
        self.pacer.refresh().as_nanos().min(u128::from(u64::MAX)) as u64
    }

    fn shown(&self) -> bool {
        self.shown
    }

    fn show(&mut self, tex: &Arc<vmmate_metal::Texture>, linear: bool) -> Result<(), String> {
        self.shown = false;
        let n = match self.copy(tex, linear) {
            Ok(Some(n)) => n,
            Ok(None) => return Ok(()), // no frame (yet), or nothing of the image on it
            Err(e) => {
                // would fail the same way for every image: logged once, not reported to the
                // app (each report recreates its swapchain)
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| eprintln!("winemagic: Vulkan frame copy: {e}: not shown"));
                return Ok(());
            }
        };
        // the slot is written again once this copy is done (bounded: a GPU fault or stall,
        // the one failure reported to the app)
        match &self.presenter {
            Some(p) if !p.wait_completed(n, Duration::from_secs(2)) => {
                Err("the copy into the frame did not complete in 2 s".into())
            }
            _ => {
                self.shown = true;
                Ok(())
            }
        }
    }
}

impl VkFrameOut {
    /// Starts the copy of `tex` into the window's frame: its present number, None when
    /// there is nothing to copy into, Err when it cannot be copied (no presenter, a format
    /// or destination the copy refuses, a conversion pipeline that does not compile).
    fn copy(
        &mut self,
        tex: &Arc<vmmate_metal::Texture>,
        linear: bool,
    ) -> Result<Option<u64>, String> {
        use vmmate_metal::PixelFormat as P;
        // RGBA8 is swapped on the way; 10-bit and float images are converted to BGRA by the
        // presenter (`frame_conversion`), so only the formats it refuses fail here
        let swap_rb = matches!(tex.format(), P::Rgba8Unorm | P::Rgba8UnormSrgb);
        vmmate_gpu::frame_conversion(tex.format(), linear)?;
        let Some(p) = self.presenter.as_mut() else {
            return Err("no presenter".into());
        };
        let (root, x, y) = self.place.lock().map_or((self.hwnd, 0, 0), |g| *g);
        let (scaling, hud) = self
            .show
            .lock()
            .map_or((crate::SCALE_NONE, None), |s| (s.scaling, s.hud.clone()));
        let mut target = Target::Cpu;
        crate::with_window_frame(root, |fr| {
            target = fr.gpu_target(
                self.hwnd,
                x,
                y,
                tex.width(),
                tex.height(),
                None,
                scaling,
                hud,
            );
        });
        let Target::Gpu(t) = target else {
            return Ok(None);
        };
        p.present_converted(tex, t, swap_rb, linear).map(Some)
    }
}

/// Vulkan surfaces of window `hwnd` present into its winemagic frame (enable: one more
/// surface, its frame feed started with the first; 0: one fewer, the feed stops with the
/// last). Returns 1 when the window's presents go to its frame from now on.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_vk_frame(hwnd: u64, enable: i32) -> i32 {
    guard("vk_frame", 0, || {
        let Ok(mut m) = vk_frames().lock() else {
            return 0;
        };
        if enable == 0 {
            if let Some(f) = m.get_mut(&hwnd) {
                f.refs = f.refs.saturating_sub(1);
                if f.refs == 0 {
                    m.remove(&hwnd); // presents still holding the feed finish first
                }
            }
            return 0;
        }
        if let Some(f) = m.get_mut(&hwnd) {
            f.refs += 1;
            return 1;
        }
        let Some(device) = vmmate_metal::Device::system_default() else {
            return 0;
        };
        let place = Arc::new(Mutex::new((hwnd, 0, 0)));
        let out = VkFrameOut {
            hwnd,
            place: place.clone(),
            presenter: vmmate_gpu::SurfacePresenter::new(device.clone()).ok(),
            pacer: Pacer::default(),
            shown: false,
            show: Arc::new(Mutex::new(FrameShow::default())),
        };
        let show = out.show.clone();
        match vmmate_gpu::LayerFeed::frame(Box::new(out), &device) {
            Ok(feed) => {
                m.insert(
                    hwnd,
                    VkFrame {
                        feed: Arc::new(feed),
                        place,
                        refs: 1,
                        show,
                    },
                );
                1
            }
            Err(e) => {
                eprintln!("winemagic: Vulkan frame feed: {e}");
                0
            }
        }
    })
}

/// Vulkan into a winemagic frame (gfx-v2; [`vmm_vk_layer_present`] for a winemac layer):
/// swapchain image `texture` (an `MTLTexture` MoltenVK rendered on `queue`, its
/// `MTLCommandQueue`) of window `hwnd`, whose client origin is at screen (`x`, `y`) in the
/// frame of top-level window `root` (placed by the glue on the app thread). The image is
/// copied on `queue` (after the frame) into a slot of the window's frame feed
/// ([`vmm_vk_frame`]), whose thread copies the newest one into the frame once per refresh:
/// the app never waits for the frame. `sync_interval` > 0 (FIFO) waits until the feed took
/// the previous image; `color_space` as for [`vmm_vk_layer_present`]. Returns the copy's
/// number for [`vmm_vk_layer_wait`] (0: not presented: the window has no frame feed, or a
/// failure logged once), or a `VkResult` error as a negative `int64_t`, as
/// [`vmm_vk_layer_present`].
///
/// # Safety
/// As [`vmm_vk_layer_present`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_vk_frame_present(
    hwnd: u64,
    root: u64,
    x: i32,
    y: i32,
    queue: *mut c_void,
    texture: *mut c_void,
    sync_interval: u32,
    color_space: u32,
) -> u64 {
    crate::renderqos::frame_thread();
    guard("vk_frame_present", 0, || {
        if queue.is_null() {
            return 0;
        }
        let feed = match vk_frames().lock() {
            Ok(m) => match m.get(&hwnd) {
                Some(f) => {
                    if let Ok(mut p) = f.place.lock() {
                        *p = (root, x, y);
                    }
                    f.feed.clone()
                }
                None => return 0,
            },
            Err(_) => return 0,
        };
        // SAFETY: per the contract.
        let src = match unsafe { vk_image(texture) } {
            Ok(src) => src,
            Err(e) => return vk_present_failure("frame", VkFailure::Format, &e),
        };
        let Some(presenter) = vk_presenter() else {
            return 0;
        };
        if feed.take_fault() {
            return vk_present_failure("frame", VkFailure::Copy, &"an image was not shown in time");
        }
        // SAFETY: per the contract. The feed's slot is taken without the presenter's lock
        // (a busy slot's wait must not stall other windows' presents).
        let r = unsafe {
            vmmate_gpu::ExternalLayerPresenter::present_shared(
                presenter,
                queue,
                &src,
                &feed,
                sync_interval,
                vk_linear(color_space),
            )
        };
        match r {
            Ok((n, wait)) => {
                feed_wait(wait);
                n
            }
            Err(e) => vk_present_unshown("frame", &e),
        }
    })
}

/// Whether IOSurface `surface` (an `IOSurfaceID` in this process) can back a `width` x
/// `height` NV12 (103) / P010 (104) texture, checked now (`Ext::ImportSurface` checks the
/// same in the executor, after the fact): 0 yes; 1 no such surface; 2 not one the format
/// takes (planes, element sizes, size); 3 a plane's texture would extend past the
/// surface's memory. `vmm_d3d_texture_from_surface` calls it first, so a bad request fails
/// at once instead of making a black texture.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_surface_check(surface: u32, format: u32, width: u32, height: u32) -> u32 {
    guard("surface_check", 2, || {
        let Some(s) = vmmate_metal::IoSurface::lookup(surface) else {
            return 1;
        };
        match vmmate_gpu::surface_import_check(&s, format, width, height) {
            Ok(()) => 0,
            Err(vmmate_gpu::ImportRefusal::PastMemory) => 3,
            Err(_) => 2,
        }
    })
}

/// The sample pattern of [`vmm_gpu_test_surface`]: luma at (x, y), and the chroma pair at
/// (x, y) of the half-size plane (u, v). 8-bit values; P010 stores them in the high byte.
pub fn test_pattern_luma(x: u32, y: u32) -> u8 {
    (x.wrapping_mul(3).wrapping_add(y.wrapping_mul(5)) & 0xff) as u8
}

pub fn test_pattern_chroma(x: u32, y: u32) -> (u8, u8) {
    (
        (x.wrapping_mul(7).wrapping_add(y) & 0xff) as u8,
        (x.wrapping_add(y.wrapping_mul(11)) & 0xff) as u8,
    )
}

/// Test hook (`VMMATE_TEST_SURFACES=1` only, else 0): a biplanar IOSurface of DXGI `format`
/// (103 NV12 '420v', 104 P010 'x420') and `width` x `height`, filled with
/// [`test_pattern_luma`] / [`test_pattern_chroma`], kept alive for the process's life; returns
/// its IOSurfaceID, which `vmm_d3d_texture_from_surface` imports (the media layer's
/// VideoToolbox surfaces stand in for it in production). Like the media layer, it takes
/// one use of the surface for the import it hands it out for (the import adopts it). 0 on
/// failure.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_test_surface(format: u32, width: u32, height: u32) -> u32 {
    guard("test_surface", 0, || {
        if std::env::var("VMMATE_TEST_SURFACES").as_deref() != Ok("1") {
            return 0;
        }
        let (fourcc, bpe) = match format {
            103 => (u32::from_be_bytes(*b"420v"), 1usize),
            104 => (u32::from_be_bytes(*b"x420"), 2),
            _ => return 0,
        };
        let Ok(s) = vmmate_metal::IoSurface::new_biplanar(width, height, fourcc, bpe as u32) else {
            return 0;
        };
        let put = |px: &mut [u8], at: usize, v: u8| {
            // P010: the 8-bit value in the high byte of a little-endian 16-bit sample
            if bpe == 2 {
                px[at] = 0;
                px[at + 1] = v;
            } else {
                px[at] = v;
            }
        };
        let ok = s.write_plane(0, |px, row| {
            for y in 0..height {
                for x in 0..width {
                    put(
                        px,
                        y as usize * row + x as usize * bpe,
                        test_pattern_luma(x, y),
                    );
                }
            }
        }) && s.write_plane(1, |px, row| {
            for y in 0..height / 2 {
                for x in 0..width / 2 {
                    let (u, v) = test_pattern_chroma(x, y);
                    let at = y as usize * row + x as usize * 2 * bpe;
                    put(px, at, u);
                    put(px, at + bpe, v);
                }
            }
        });
        if !ok {
            return 0;
        }
        let id = s.id();
        // the use the import adopts (a decoder's unix side does the same when it hands a
        // frame out)
        s.take_use();
        static KEEP: OnceLock<Mutex<Vec<vmmate_metal::IoSurface>>> = OnceLock::new();
        if let Ok(mut k) = KEEP.get_or_init(|| Mutex::new(Vec::new())).lock() {
            k.push(s);
        }
        id
    })
}

/// Consecutive failed GPU copies into a frame after which its presents take the CPU path.
const GPU_COPY_FAILURES: u32 = 3;

/// A zero-copy Present's publication: the frame's seqlock is taken right before the GPU
/// copies and released (with the copied rectangle as the dirty rect) once it has.
struct FramePublish {
    mapping: Arc<crate::Mapping>,
    dirty: [i32; 4],
    odd: Option<u64>,
    sync: Arc<crate::PresentSync>,
    /// Copies only the dirty region (the rest of the image must already be there).
    partial: bool,
    /// Through a staging buffer (failures of direct copies are counted only for those).
    staged: bool,
    /// The HUD (`VMMATE_HUD=1`): text, surface position, and the surface's width, height
    /// and stride; drawn after the copy, inside the same publication.
    hud: Option<HudBox>,
    /// When the present was encoded (`mono_ns`; 0: present waits are not timed), for PC1's
    /// publication latency.
    encoded: u64,
    /// PC1 tracks this frame's publishing phases (`VMMATE_PRESENT_CAP=1`, or waits timed),
    /// and when this publication's phase began (`mono_ns`, 0: not yet).
    track: bool,
    begun: u64,
}

impl Drop for FramePublish {
    /// Released (or never run): one publication fewer in flight. With present waits timed,
    /// the publication's latency, and the executor's backlog wait it ends (PC1).
    fn drop(&mut self) {
        self.sync.inflight.fetch_sub(1, Ordering::AcqRel);
        if !self.track {
            return;
        }
        let now = mono_ns().max(1);
        if self.begun != 0 {
            let avg = self.sync.publish_avg_ns.load(Ordering::Relaxed);
            self.sync.publish_avg_ns.store(
                publish_average(avg, now.saturating_sub(self.begun)),
                Ordering::Relaxed,
            );
            self.sync.released_at.store(now, Ordering::Relaxed);
            if present_cap().uncapped() {
                self.sync.backstop.published(now);
            }
        }
        if self.encoded == 0 {
            return;
        }
        if present_cap().counts() {
            PRESENT_WAITS.published(now.saturating_sub(self.encoded));
        }
        let since = self.sync.backlog_since.swap(0, Ordering::AcqRel);
        if since != 0 {
            present_waited(Cause::Queue, now.saturating_sub(since));
        }
    }
}

/// The HUD of a zero-copy Present: text, surface position, and the drawable part of the
/// surface (width, height clipped to the image; stride).
struct HudBox {
    text: String,
    x: i32,
    y: i32,
    dims: (u32, u32, u32),
}

impl Publish for FramePublish {
    fn begin(&mut self) {
        let t = (self.encoded != 0).then(Instant::now);
        let odd = self.mapping.begin_write();
        if let Some(t) = t {
            present_waited(Cause::Seq, t.elapsed().as_nanos() as u64);
        }
        if self.track {
            // the publishing phase starts once the seqlock is ours: a foreign writer's hold
            // (up to the take-over) is `pw_seq`, never a publish-side stall
            self.begun = mono_ns().max(1);
            let last = self.sync.released_at.load(Ordering::Relaxed);
            if last != 0 {
                let gap = self.begun.saturating_sub(last).saturating_add(1);
                let avg = self.sync.gap_avg_ns.load(Ordering::Relaxed);
                self.sync
                    .gap_avg_ns
                    .store(publish_average(avg, gap), Ordering::Relaxed);
            }
        }
        // A partial copy relies on the word being the one our previous publication left:
        // any other writer in between (GDI, another process, a lock take-over) may have
        // changed pixels this copy does not repair, so the next present copies all. (A
        // full copy overwrites whatever they did inside the image.)
        let expect = self.sync.expect.load(Ordering::Acquire);
        if self.partial && expect != 0 && odd - 1 != expect {
            self.sync.stale.store(true, Ordering::Release);
        }
        self.odd = Some(odd);
    }

    fn end(self: Box<Self>, ok: bool) {
        // A failed copy may have written part of the image: still publish (readers see a
        // consistent, if stale or partial, frame; the next Present repairs it).
        if let Some(odd) = self.odd {
            let mut dirty = self.dirty;
            // not over a failed copy (the GPU may still be writing after a wait timeout)
            if let Some(h) = self.hud.as_ref().filter(|_| ok)
                && let Some(r) = self.mapping.draw_hud_locked(h.dims, h.x, h.y, &h.text)
            {
                dirty = [
                    dirty[0].min(r[0]),
                    dirty[1].min(r[1]),
                    dirty[2].max(r[2]),
                    dirty[3].max(r[3]),
                ];
            }
            self.mapping.end_write(odd, dirty);
            self.sync.expect.store(odd + 1, Ordering::Release);
            if !ok {
                self.sync.stale.store(true, Ordering::Release);
            }
        }
        if !self.staged {
            if ok {
                self.sync.failures.store(0, Ordering::Release);
            } else {
                self.sync.failures.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
}

impl crate::Frame {
    /// A GPU copy target for a `w` x `h` image whose pixel (0, 0) lands at screen position
    /// (`sx`, `sy`), clipped to the surface (the frame's visible rect maps screen to
    /// surface coordinates). Skip when nothing of it is on the surface.
    ///
    /// `dirty` (image x, y, w, h): only that part changed since the previous present.
    /// It is all that is copied (and published as the dirty rect) when the frame still
    /// holds this process's previous present from the same window (`hwnd`), of the same
    /// size at the same place, and nobody else wrote the frame since; otherwise the
    /// whole image is copied.
    ///
    /// `scaling` (`crate::SCALE_*`): how an image of another size than the window's client is
    /// shown (stretched, fitted with bars, or 1:1), see [`crate::fit_present`].
    #[allow(
        clippy::too_many_arguments,
        reason = "the present's window, position, size, dirty rect, scaling and HUD are separate inputs"
    )]
    pub(crate) fn gpu_target(
        &mut self,
        hwnd: u64,
        sx: i32,
        sy: i32,
        w: u32,
        h: u32,
        dirty: Option<(u32, u32, u32, u32)>,
        scaling: u32,
        hud: Option<String>,
    ) -> Target {
        if !self.len.is_multiple_of(crate::FILE_ALIGN) {
            // Not padded (made by another build of winemagic): not a valid no-copy range.
            return Target::Cpu;
        }
        // The GPU cannot use this frame's memory (a 32-bit process without NX_COMPAT maps
        // it executable): it copies into a staging buffer from now on and the
        // presenter thread copies the rows into the frame.
        let staged = self.gpu_present.sync.failures.load(Ordering::Acquire) >= GPU_COPY_FAILURES;
        // An emulated display mode smaller than the screen or a swap chain
        // of another size than its window's client (docs/designs/display-modes.md): the
        // app's image covers other screen pixels; it is drawn scaled to them, inside a canvas
        // whose other pixels (the bars) are black (no partial copy).
        let rect = |o: usize| [0, 1, 2, 3].map(|i| self.read_u32(o + i * 4) as i32);
        let scaled = crate::fit_present(
            scaling,
            self.virtual_client(),
            self.client(),
            rect(48),
            rect(80),
            (sx, sy),
            (w, h),
        );
        let (sx, sy, w, h, dirty) = match scaled {
            Some(f) => (
                f.canvas[0],
                f.canvas[1],
                (f.canvas[2] - f.canvas[0]) as u32,
                (f.canvas[3] - f.canvas[1]) as u32,
                None,
            ),
            None => (sx, sy, w, h, dirty),
        };
        let (vx, vy) = (self.read_u32(80) as i32, self.read_u32(84) as i32);
        let (ox, oy) = (sx.saturating_sub(vx), sy.saturating_sub(vy));
        let (fw, fh) = (self.width as i32, self.height as i32);
        let iw = w.min(i32::MAX as u32) as i32;
        let ih = h.min(i32::MAX as u32) as i32;
        let mut l = ox.clamp(0, fw);
        let mut t = oy.clamp(0, fh);
        let mut r = ox.saturating_add(iw).clamp(l, fw);
        let mut b = oy.saturating_add(ih).clamp(t, fh);
        // Other windows cover part of this one (Chromium's web-view child windows over the
        // browser's own swap-chain window): only its visible parts are copied, else the
        // next full present of the covered window overwrote theirs. Not in an emulated
        // display mode (scaled presents; the old behaviour). A changed region makes the
        // present a whole one (the key): parts uncovered since then are drawn again.
        let clip = scaled.is_none().then(|| crate::clip_region(hwnd)).flatten();
        let key = (
            hwnd,
            [sx, sy, iw, ih, vx, vy],
            clip.as_ref().map_or(0, |c| c.generation),
        );
        // Someone else wrote the frame since our last publication (checked here when no
        // present of ours holds the lock, and by the next publication's `begin`).
        let seq = self.seq().load(Ordering::Acquire);
        let gp = &mut self.gpu_present;
        let expect = gp.sync.expect.load(Ordering::Acquire);
        let foreign = expect != 0 && seq & 1 == 0 && seq != expect;
        let stale = gp.sync.stale.swap(false, Ordering::AcqRel) || foreign;
        let partial = dirty.filter(|_| !stale && gp.last == Some(key));
        if l == r || t == b {
            gp.last = None;
            return Target::Skip;
        }
        gp.last = Some(key);
        if let Some((dx, dy, dw, dh)) = partial {
            let dl = ox.saturating_add(dx.min(i32::MAX as u32) as i32);
            let dt = oy.saturating_add(dy.min(i32::MAX as u32) as i32);
            let dr = dl.saturating_add(dw.min(i32::MAX as u32) as i32);
            let db = dt.saturating_add(dh.min(i32::MAX as u32) as i32);
            (l, t) = (l.max(dl), t.max(dt));
            (r, b) = (r.min(dr).max(l), b.min(db).max(t));
            if l == r || t == b {
                // The change is off the surface: the frame already shows the rest.
                return Target::Skip;
            }
        }
        let pieces = match clip {
            Some(clip) => {
                let pieces = visible_pieces(&clip.rects, [l, t, r, b], (vx, vy));
                if pieces.is_empty() {
                    // entirely covered: nothing of it shows
                    self.gpu_present.last = None;
                    return Target::Skip;
                }
                if pieces.len() > 1 && staged {
                    // the staged copy takes one rectangle: read back, blitted clipped
                    self.gpu_present.last = None;
                    return Target::Cpu;
                }
                (l, t, r, b) = (pieces[0][0], pieces[0][1], pieces[0][2], pieces[0][3]);
                pieces
            }
            None => Vec::new(),
        };
        let at =
            |px: i32, py: i32| crate::HEADER + py as usize * self.stride as usize + px as usize * 4;
        let image = |p: [i32; 4]| {
            (
                (p[0] - ox) as u32,
                (p[1] - oy) as u32,
                (p[2] - p[0]) as u32,
                (p[3] - p[1]) as u32,
            )
        };
        // Image pixel (l - ox, t - oy) goes to surface pixel (l, t).
        let src = image([l, t, r, b]);
        let offset = at(l, t);
        let extra: Vec<_> = pieces
            .iter()
            .skip(1)
            .map(|&p| (image(p), at(p[0], p[1])))
            .collect();
        let dirty = pieces.iter().skip(1).fold([l, t, r, b], |d, p| {
            [
                d[0].min(p[0]),
                d[1].min(p[1]),
                d[2].max(p[2]),
                d[3].max(p[3]),
            ]
        });
        self.mapping.or_u32(96, crate::FLAG_GPU);
        self.gpu_present
            .sync
            .inflight
            .fetch_add(1, Ordering::AcqRel);
        let timed = waits_timed();
        let publish = Box::new(FramePublish {
            encoded: if timed { mono_ns().max(1) } else { 0 },
            track: timed || present_cap().uncapped(),
            begun: 0,
            mapping: self.mapping.clone(),
            dirty,
            odd: None,
            sync: self.gpu_present.sync.clone(),
            partial: partial.is_some(),
            staged,
            hud: hud.map(|text| HudBox {
                text,
                x: ox.max(0).saturating_add(HUD_INSET),
                y: oy.max(0).saturating_add(HUD_INSET),
                // clipped to the image (the HUD never covers other windows' pixels)
                dims: (
                    (ox.saturating_add(iw).clamp(0, fw)) as u32,
                    (oy.saturating_add(ih).clamp(0, fh)) as u32,
                    self.stride,
                ),
            }),
        });
        let keep: vmmate_gpu::KeepAlive = self.mapping.clone();
        // SAFETY: the whole frame mapping: page-aligned (mmap) and a multiple of 16 KiB
        // (checked above; frame files are padded to `FILE_ALIGN` and `open` maps the whole
        // file), a multiple of both the 16 KiB and Rosetta's 4 KiB page; `keep` holds it
        // mapped (the mapping unmaps when its last Arc goes).
        let target = unsafe {
            GpuTarget::new(
                self.map,
                self.len,
                keep,
                offset,
                self.stride as usize,
                src,
                publish,
            )
        };
        let target = match scaled {
            // `fit_present` checked the image lies inside the canvas (both <= 16384 a side)
            Some(f) => target.fitted(
                (w, h),
                (
                    (f.image[0] - f.canvas[0]) as u32,
                    (f.image[1] - f.canvas[1]) as u32,
                    (f.image[2] - f.image[0]) as u32,
                    (f.image[3] - f.image[1]) as u32,
                ),
            ),
            None if !extra.is_empty() => target.with_pieces(extra),
            None => target,
        };
        Target::Gpu(if staged { target.staged() } else { target })
    }
}

/// The parts of surface rectangle `rect` (left, top, right, bottom) inside the screen
/// rectangles `clip` (a window's visible region; `(vx, vy)`: the surface's screen origin),
/// in surface coordinates, empty ones dropped; at most `1 + MAX_PIECES` (the glue sends
/// at most [`crate::MAX_CLIP_RECTS`] = 32 rectangles).
fn visible_pieces(clip: &[[i32; 4]], rect: [i32; 4], (vx, vy): (i32, i32)) -> Vec<[i32; 4]> {
    clip.iter()
        .filter_map(|c| {
            let l = rect[0].max(c[0].saturating_sub(vx));
            let t = rect[1].max(c[1].saturating_sub(vy));
            let r = rect[2].min(c[2].saturating_sub(vx));
            let b = rect[3].min(c[3].saturating_sub(vy));
            (l < r && t < b).then_some([l, t, r, b])
        })
        .take(1 + vmmate_gpu::MAX_PIECES)
        .collect()
}

/// A session and its fence completion, which waiters reach without the session lock
/// (a kick may hold that for a whole drain), plus the asynchronous executor thread.
struct Entry {
    session: Arc<Mutex<Session>>,
    completed: Arc<Completed>,
    places: Arc<Places>,
    worker: Arc<Mutex<Option<Worker>>>,
    /// The C glue's window lookup (also in the session; here for asynchronous kicks,
    /// which must not wait for the session lock).
    place: Option<PlaceFn>,
    /// The ring's base in this process (G21: [`wait_read`] sleeps on its read cursor).
    ring: usize,
}

/// `VMMATE_GPU_KICK_LEAN` (default on, `0` off): an asynchronous kick wakes the
/// executor thread only when it is parked (an atomic kick counter and a parked flag, Dekker
/// ordered, see [`Wake::kick`]), and an app thread that kicked a session before finds its
/// executor thread without the session table's lock ([`kick_cached`]). `0` is the old path:
/// every kick takes the session table's lock, the executor slot's lock and the kick lock and
/// signals the condition variable, even while the executor thread drains.
pub(crate) fn kick_lean_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_GPU_KICK_LEAN").as_deref() != Ok("0"))
}

/// A value alone on a 128-byte line (Apple silicon's cache line: no false sharing).
#[repr(align(128))]
#[derive(Default)]
struct Line<T>(T);

/// Kicks the executor thread has been asked for, and whether it must stop.
#[derive(Default)]
struct Wake {
    /// [`kick_lean_switch`] when the thread started: kicks, stop and the park go through
    /// `seq`, `stop` and `parked`; `state` then only guards the condition variable.
    lean: bool,
    state: Mutex<(u64, bool)>,
    cv: std::sync::Condvar,
    /// The last kick whose drain finished (everything committed before it ran), and
    /// whether the thread is gone: what a synchronous kick waits for.
    done: Mutex<(u64, bool)>,
    done_cv: std::sync::Condvar,
    /// When the oldest kick the executor has not picked up yet came (monotonic ns, 0: none),
    /// for the boundary counters' `wake` and `wake_ns` (set only when counting).
    kicked_ns: AtomicU64,
    /// Lean: kicks asked for (the app threads' line).
    seq: Line<AtomicU64>,
    /// Lean: the thread must stop.
    stop: Line<AtomicBool>,
    /// Lean: the executor thread is (about to be) waiting on `cv`; it sets this, and the kick
    /// that signals it clears it.
    parked: Line<AtomicBool>,
    closing: Arc<AtomicBool>,
    /// Condition variable signals kicks sent (tests).
    #[cfg(test)]
    notified: AtomicU64,
}

/// What the executor thread does next ([`Wake::next`]).
#[derive(Debug, PartialEq)]
enum Next {
    Stop,
    /// A deferred Present is due and nothing was kicked.
    Tail,
    /// Drain for every kick up to `seq`; `kicked`: when the oldest of them came (0: unknown).
    Kick {
        seq: u64,
        kicked: u64,
    },
}

impl Wake {
    fn new(lean: bool) -> Wake {
        Wake {
            lean,
            ..Wake::default()
        }
    }

    /// Asks for a drain; returns the kick's number (0: the state lock is poisoned).
    ///
    /// Lean: no lock unless the executor thread is parked. Store-buffering (Dekker) with
    /// [`Wake::next_lean`]: this side bumps `seq` (a SeqCst read-modify-write), then reads
    /// `parked`; the executor stores `parked`, then reads `seq`, all SeqCst. SeqCst operations
    /// sit in one total order that respects each thread's program order, so both reads cannot
    /// come before both writes: either the executor sees the new `seq` and does not wait, or
    /// this side sees `parked` and signals. No fence is needed (on AArch64 the add is LDADDAL
    /// and the SeqCst loads are LDAR, which never pass an earlier release store). A signal is
    /// never lost: the executor sets `parked` and re-reads `seq` holding `state` and keeps
    /// it until `cv.wait` releases it, and this side takes `state` before signalling, so
    /// its signal comes either after the executor waits or before the executor's re-read
    /// (which then sees the new `seq`, published before our lock take). The kick that
    /// signals clears `parked` (swap), so the kicks that follow while the executor wakes up
    /// send none: the executor sets `parked` again (after reacquiring `state`, so after that
    /// swap) before every re-read of `seq`, which renews the pair for them.
    fn kick(&self) -> u64 {
        if self.lean {
            // stamped before the kick is visible, so the drain that picks it up sees the stamp
            // (a stamp after it could outlive that drain and time the next wake from here)
            if vmmate_bstats::enabled() && self.kicked_ns.load(Ordering::Relaxed) == 0 {
                self.kicked_ns
                    .store(vmmate_bstats::unix::mono_ns().max(1), Ordering::Relaxed);
            }
            let n = self.seq.0.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
            if self.parked.0.load(Ordering::SeqCst) && self.parked.0.swap(false, Ordering::SeqCst) {
                drop(self.state.lock());
                self.signal();
            }
            return n;
        }
        let n = match self.state.lock() {
            Ok(mut s) => {
                s.0 += 1;
                if vmmate_bstats::enabled() && self.kicked_ns.load(Ordering::Relaxed) == 0 {
                    self.kicked_ns
                        .store(vmmate_bstats::unix::mono_ns().max(1), Ordering::Relaxed);
                }
                s.0
            }
            Err(_) => 0,
        };
        self.signal();
        n
    }

    fn signal(&self) {
        #[cfg(test)]
        self.notified.fetch_add(1, Ordering::Relaxed);
        self.cv.notify_one();
    }

    /// Asks the thread to stop after the drain in progress (if any).
    fn stop(&self) {
        self.closing.store(true, Ordering::Release);
        if self.lean {
            self.stop.0.store(true, Ordering::SeqCst);
            drop(self.state.lock());
        } else if let Ok(mut s) = self.state.lock() {
            s.1 = true;
        }
        self.signal();
    }

    /// The thread was asked to stop (lean only; false otherwise).
    fn stopping(&self) -> bool {
        self.lean && self.stop.0.load(Ordering::Acquire)
    }

    /// A synchronous kick on the executor thread: asks for a drain and waits until one
    /// that started after the request finished (so everything committed before this call
    /// was executed). The app thread never takes the session lock: before this it waited
    /// for the thread's drain on that lock and then drained again itself.
    /// False: the thread is gone (the caller drains).
    fn kick_and_wait(&self) -> bool {
        let n = self.kick();
        if n == 0 {
            return false;
        }
        let Ok(mut d) = self.done.lock() else {
            return false;
        };
        while d.0 < n && !d.1 {
            d = match self.done_cv.wait(d) {
                Ok(g) => g,
                Err(_) => return false,
            };
        }
        !d.1 || d.0 >= n
    }

    /// The executor thread, after draining kick `seen`: wakes the synchronous kicks it covers.
    fn drained(&self, seen: u64) {
        if let Ok(mut d) = self.done.lock() {
            d.0 = d.0.max(seen);
        }
        self.done_cv.notify_all();
    }

    /// The executor thread: waits until a kick after `seen`, a stop, or `due` (a deferred
    /// Present's time; `Tail` when it passed with nothing kicked).
    fn next(&self, seen: u64, due: Option<Instant>) -> Next {
        if self.lean {
            return self.next_lean(seen, due);
        }
        let Ok(mut s) = self.state.lock() else {
            return Next::Stop;
        };
        let mut tail = false;
        while s.0 == seen && !s.1 {
            let Some(d) = due else {
                s = match self.cv.wait(s) {
                    Ok(g) => g,
                    Err(_) => return Next::Stop,
                };
                continue;
            };
            let left = d.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tail = true;
                break;
            }
            s = match self.cv.wait_timeout(s, left) {
                Ok((g, _)) => g,
                Err(_) => return Next::Stop,
            };
        }
        if s.1 {
            return Next::Stop;
        }
        if tail {
            return Next::Tail;
        }
        Next::Kick {
            seq: s.0,
            kicked: self.kicked_ns.swap(0, Ordering::Relaxed),
        }
    }

    /// [`Wake::next`] without a lock while kicks are pending; parks as [`Wake::kick`] says.
    fn next_lean(&self, seen: u64, due: Option<Instant>) -> Next {
        let ready =
            || self.seq.0.load(Ordering::SeqCst) != seen || self.stop.0.load(Ordering::SeqCst);
        let mut tail = false;
        if !ready() {
            let Ok(mut g) = self.state.lock() else {
                return Next::Stop;
            };
            loop {
                self.parked.0.store(true, Ordering::SeqCst);
                if ready() {
                    break;
                }
                let Some(d) = due else {
                    g = match self.cv.wait(g) {
                        Ok(g) => g,
                        Err(_) => return Next::Stop,
                    };
                    continue;
                };
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    tail = true;
                    break;
                }
                g = match self.cv.wait_timeout(g, left) {
                    Ok((g, _)) => g,
                    Err(_) => return Next::Stop,
                };
            }
            self.parked.0.store(false, Ordering::Relaxed);
            drop(g);
        }
        if self.stop.0.load(Ordering::SeqCst) {
            return Next::Stop;
        }
        if tail {
            return Next::Tail;
        }
        Next::Kick {
            seq: self.seq.0.load(Ordering::Acquire),
            kicked: self.kicked_ns.swap(0, Ordering::Relaxed),
        }
    }
}

/// The executor thread of one session (asynchronous kicks).
struct Worker {
    wake: Arc<Wake>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    fn start(handle: u64, session: Arc<Mutex<Session>>, places: Arc<Places>) -> Option<Worker> {
        let wake = Arc::new(Wake::new(kick_lean_switch()));
        let w = wake.clone();
        let thread = std::thread::Builder::new()
            .name(format!("vmmate-gpu-exec-{handle}"))
            .spawn(move || executor_thread(&session, &places, &w))
            .ok()?;
        eprintln!("winemagic gpu {handle}: asynchronous executor thread started");
        Some(Worker {
            wake,
            thread: Some(thread),
        })
    }

    fn kick(&self) {
        self.wake.kick();
    }

    /// Stops the thread after the drain in progress (if any) and joins it.
    fn stop(mut self) {
        self.wake.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The executor thread: drains whenever kicked (and something is pending), at
/// user-interactive QoS (the frame's critical path, engine design rule 3).
fn executor_thread(session: &Mutex<Session>, places: &Places, wake: &Wake) {
    vmmate_metal::hold::set_closing(Some(wake.closing.clone()));
    // however it ends, synchronous kicks waiting for it stop waiting
    struct Gone<'a>(&'a Wake);
    impl Drop for Gone<'_> {
        fn drop(&mut self) {
            if let Ok(mut d) = self.0.done.lock() {
                d.1 = true;
            }
            self.0.done_cv.notify_all();
        }
    }
    let _gone = Gone(wake);
    #[cfg(target_os = "macos")]
    // SAFETY: plain call on the current thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    let mut seen = 0u64;
    // when a Present the headless frame cap deferred is due (Session::present_deferred)
    let mut due: Option<Instant> = None;
    loop {
        match wake.next(seen, due) {
            Next::Stop => return,
            Next::Tail => {
                let r = catch_unwind(AssertUnwindSafe(|| {
                    due = session
                        .lock()
                        .ok()
                        .and_then(|mut s| s.present_deferred(places));
                }));
                if r.is_err() {
                    eprintln!("winemagic gpu: panic in the executor thread");
                    return;
                }
                continue;
            }
            Next::Kick { seq, kicked } => {
                seen = seq;
                if kicked != 0 {
                    use vmmate_bstats::{col, unix};
                    unix::add(col::WAKE, 1);
                    unix::add(col::WAKE_NS, unix::mono_ns().saturating_sub(kicked));
                }
            }
        }
        vmmate_gpu::ftrace::ev(vmmate_gpu::ftrace::Ev::ExecWake, seen);
        let r = catch_unwind(AssertUnwindSafe(|| {
            if let Ok(mut s) = session.lock() {
                if s.consumer.has_pending() {
                    s.drain(false, places);
                }
                due = s.executor.deferred_due();
            }
        }));
        vmmate_gpu::ftrace::ev(vmmate_gpu::ftrace::Ev::DrainEnd, seen);
        wake.drained(seen);
        if r.is_err() {
            eprintln!("winemagic gpu: panic in the executor thread");
            return;
        }
    }
}

type Sessions = Mutex<HashMap<u64, Entry>>;

fn sessions() -> &'static Sessions {
    static S: OnceLock<Sessions> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// (session, placements, executor thread slot) of `handle`.
type Parts = (
    Arc<Mutex<Session>>,
    Arc<Places>,
    Arc<Mutex<Option<Worker>>>,
    Option<PlaceFn>,
);

fn parts(handle: u64) -> Option<Parts> {
    let t = sessions().lock().ok()?;
    let e = t.get(&handle)?;
    Some((
        e.session.clone(),
        e.places.clone(),
        e.worker.clone(),
        e.place,
    ))
}

fn completed(handle: u64) -> Option<Arc<Completed>> {
    Some(sessions().lock().ok()?.get(&handle)?.completed.clone())
}

/// Runs `f`, turning a panic into `fallback` (never unwinds into C).
fn guard<R>(what: &str, fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        eprintln!("winemagic gpu: panic in {what}");
        fallback
    })
}

/// `VMMATE_GPU_KICK_ASYNC=1` (KA1, default off; docs/designs/gpu-kick-async.md): the app side
/// waits on a full ring only for space (vmmate-d3d `Recorder::set_kick_async`), so the executor
/// frees space in steps of [`KICK_ASYNC_RELEASE`] instead of a quarter ring.
pub(crate) fn kick_async_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_GPU_KICK_ASYNC").as_deref() != Ok("0"))
}

/// `VMMATE_RING_SPACE_WAIT=1` (default off; docs/designs/gpu-kick-async.md): the app side waits
/// on a full ring for space on any ring size (vmmate-d3d `Recorder::set_ring_space_wait`), so the
/// executor publishes its read cursor every [`KICK_ASYNC_RELEASE`] as with KA1 (also in the GPU
/// process, whose sessions attach here).
pub(crate) fn ring_space_wait_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_RING_SPACE_WAIT").as_deref() != Ok("0"))
}

/// `VMMATE_D3D_WAIT_WORD` (G21, default on, `0` off; vmmate-gpucmd `waitword`): the consumer
/// wakes the read cursor's sleepers and advertises it, so `vmm_gpu_wait` gets read-cursor waits
/// ([`wait_read`]) instead of the producer's yield-and-sleep polling; the GPU process wakes the
/// fence word's sleepers only while one is registered. `0`: today's paths.
pub(crate) fn wait_word_switch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_D3D_WAIT_WORD").as_deref() != Ok("0"))
}

/// G21: wakes every thread sleeping on the read cursor of the ring mapped at `base` (`shared`:
/// they map it from another process).
pub(crate) fn wake_read(base: usize, shared: bool) {
    // SAFETY: called by the ring's consumer, which lives inside the ring's attach lifetime.
    let w = unsafe { WaitWords::new(base as *mut u8) };
    vmmate_gpucmd::waitword::os::wake_all(w.read(), shared);
}

/// G21: sleeps once on the read cursor of `handle`'s ring (in this process) until it reaches
/// `target`, the consumer wakes it (a publish, an error, a hang change) or `timeout_ms` passed;
/// returns the read cursor, `u64::MAX` for an unknown or detached executor. One sleep: the
/// recorder rechecks the consumer's status and hang words after every return.
fn wait_read(handle: u64, target: u64, timeout_ms: u32) -> u64 {
    let Some(base) = sessions()
        .lock()
        .ok()
        .and_then(|t| t.get(&handle).map(|e| e.ring))
    else {
        return u64::MAX;
    };
    // SAFETY: the producer waits only while its recorder, which owns the ring's memory and
    // detaches when dropped, is alive.
    let w = unsafe { WaitWords::new(base as *mut u8) };
    let timeout = Duration::from_millis(u64::from(timeout_ms));
    vmmate_gpucmd::waitword::wait_once(w.read(), w.read_waiters(), target, |seen| {
        vmmate_gpucmd::waitword::os::sleep(w.read(), seen, timeout, false)
    })
}

/// Bytes the executor consumes between read-cursor publishes with `VMMATE_GPU_KICK_ASYNC=1` or
/// `VMMATE_RING_SPACE_WAIT=1` (one Release store each; a producer blocked on a full ring resumes
/// after this much).
const KICK_ASYNC_RELEASE: u64 = 256 << 10;

fn attach(
    ring: *mut c_void,
    ring_len: u64,
    heap: *mut c_void,
    heap_len: u64,
    place: Option<PlaceFn>,
    foreign: bool,
) -> Result<u64, String> {
    if ring.is_null() || ring_len == 0 || (heap.is_null() && heap_len != 0) {
        return Err("bad ring/heap arguments".into());
    }
    let ring_len = usize::try_from(ring_len).map_err(|_| "ring too large")?;
    let heap_len = usize::try_from(heap_len).map_err(|_| "heap too large")?;
    // SAFETY: attach contract: the ring stays valid until detach, one consumer per ring.
    let mut consumer = unsafe { Consumer::attach(ring.cast(), ring_len) }
        .map_err(|e| format!("ring rejected: {e:?}"))?;
    if kick_async_switch() || ring_space_wait_switch() {
        consumer.set_release_every(KICK_ASYNC_RELEASE);
    }
    // G13: records decoded in place only from a producer in this process; another process's
    // (`foreign`, the GPU process) is copied out before decoding (no double fetch)
    consumer.set_trusted(!foreign && vmmate_gpu::trust_inproc());
    if wait_word_switch() {
        let base = ring as usize;
        consumer.set_read_wake(Some(Arc::new(move || wake_read(base, false))));
    }
    let mut executor = Executor::system_default()?;
    if foreign {
        executor.forbid_producer_memory();
    }
    // protocol 1.22: what this GPU can do, for the producer's capability answers
    consumer.publish_hello(&executor.gpu_hello());
    consumer.set_gpu_live(memory_pressure(), executor.device_allocated_size());
    // Fences complete when the GPU is done (the producer polls the ring or blocks in
    // `vmm_gpu_wait`). SAFETY: the ring stays valid until detach, which shuts the
    // completion thread down before returning.
    let completed = unsafe { executor.enable_async_fences(&consumer) };
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let handle = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stats =
        crate::statline::register("exec", handle, Arc::new(ExecCounts(executor.live_counts())));
    let errors = Arc::new(Mutex::new(ErrorLog::default()));
    let log = errors.clone();
    executor.set_error_hook(Box::new(move |e| {
        if let Ok(mut l) = log.lock() {
            l.record(handle, e.to_string());
        }
    }));
    let s = Session {
        handle,
        consumer,
        executor,
        errors,
        heap: heap.cast(),
        heap_len,
        place,
        pacer: Pacer::default(),
        perf: crate::perf::Perf::from_env(),
        zero_copy_logged: false,
        region_logged: false,
        profile: ExecProfile::from_env(),
        dump_checked: None,
        dump_mtime: None,
        dump_answered: None,
        first_present_logged: false,
        on_drain: None,
        live_at: None,
        stats,
    };
    sessions()
        .lock()
        .map_err(|_| "session table poisoned")?
        .insert(
            handle,
            Entry {
                session: Arc::new(Mutex::new(s)),
                completed,
                places: Arc::new(Mutex::new(HashMap::new())),
                worker: Arc::new(Mutex::new(None)),
                place,
                ring: ring as usize,
            },
        );
    eprintln!(
        "winemagic gpu: executor {handle} attached (ring {ring_len} bytes, heap {heap_len} bytes)"
    );
    Ok(handle)
}

/// Attaches a Metal executor to a vmmate-gpucmd ring. Returns its handle, 0 on failure
/// (the caller then runs without an executor).
///
/// # Safety
/// `ring` must point to `ring_len` bytes holding a ring initialized by the producer, and
/// `heap` to `heap_len` bytes (or be null with 0); both must stay valid until
/// `vmm_gpu_detach` returns. At most one attach per ring. `place` (may be null) must be
/// callable from any thread that kicks.
///
/// Nothing may read or write the ring or the heap while this call runs: attach before the
/// producer publishes the ring to any other thread. With `VMMATE_GPU_PROCESS=1` the call
/// copies both ranges into shared memory objects and maps those over them in place
/// (`gpuproc::share_in_place`), so a concurrent write could be lost or race the copy. Both
/// must be page-aligned committed read/write memory (VirtualAlloc'd): only a null, empty or
/// misaligned range falls back to the in-process executor, other ranges are copied and
/// replaced as they are. Audit 2026-10-26: the only caller, vmmate-d3d's `new_gpu` (for
/// Direct3D 11 and Direct3D 9 devices alike, through winemagic's `magic_gpu_attach` unix
/// call), attaches the VirtualAlloc'd ring and heap of a recorder it has just created and
/// still owns as a local: no other thread can reach them until `new_gpu` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_gpu_attach(
    ring: *mut c_void,
    ring_len: u64,
    heap: *mut c_void,
    heap_len: u64,
    place: Option<PlaceFn>,
) -> u64 {
    vmmate_bstats::unix::open_from_env(vmmate_bstats::module::DISPLAY);
    vmmate_bstats::unix::add(vmmate_bstats::col::UNIX, 1);
    guard("attach", 0, || {
        // VMMATE_GPU_PROCESS=1: the executor runs in the native GPU process; any failure
        // there falls back to the in-process executor.
        if crate::gpuproc::wanted() {
            if let Some(h) =
                // SAFETY: this function's contract: ring and heap valid for their lengths until
                // detach, and nothing touches them during this call (what gpuproc::attach
                // needs on top).
                unsafe { crate::gpuproc::attach(ring, ring_len, heap, heap_len, place) }
            {
                return h;
            }
            eprintln!("winemagic gpu: GPU process unavailable, executor runs in process");
        }
        match attach(ring, ring_len, heap, heap_len, place, false) {
            Ok(h) => h,
            Err(e) => {
                eprintln!("winemagic gpu: attach failed: {e}");
                0
            }
        }
    })
}

/// Executes everything committed to the ring (returns when done). Unknown handles are
/// ignored.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_kick(handle: u64) {
    kick_from(handle, true)
}

/// [`vmm_gpu_kick`] for a caller that must not look a window's placement up (the WoW64
/// native D3D front, which runs on the PE side, outside any unix call): a drain on this thread
/// takes each Present's last known placement instead of asking the glue (no win32u call).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_kick_known(handle: u64) {
    kick_from(handle, false)
}

/// [`vmm_gpu_kick_async`] with no Present window, for the same callers as
/// [`vmm_gpu_kick_known`]: without an executor thread the drain here uses known placements.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_kick_async_known(handle: u64) {
    vmmate_gpu::ftrace::ev(vmmate_gpu::ftrace::Ev::Kick, 0);
    {
        use vmmate_bstats::{col, unix};
        unix::add(col::UNIX, 1);
        unix::add(col::KICK, 1);
    }
    if crate::gpuproc::is_remote(handle) {
        return guard("kick_async", (), || crate::gpuproc::kick_async(handle, 0));
    }
    kick_worker_from(handle, false);
}

/// `app_thread`: the caller is a Wine thread that may look placements up through the glue.
fn kick_from(handle: u64, app_thread: bool) {
    {
        use vmmate_bstats::{col, unix};
        unix::add(col::UNIX, 1);
        unix::add(col::KICK_SYNC, 1);
    }
    if crate::gpuproc::is_remote(handle) {
        return guard("kick", (), || crate::gpuproc::kick(handle, app_thread));
    }
    guard("kick", (), || match parts(handle) {
        Some((s, places, worker, _)) => {
            // With the executor thread running, the drain is its job: wait for it
            // without the session lock (the producer needs ring space or a fence).
            let wake = worker
                .lock()
                .ok()
                .and_then(|w| w.as_ref().map(|w| w.wake.clone()));
            let waited = wake.is_some_and(|w| w.kick_and_wait());
            if !waited && let Ok(mut s) = s.lock() {
                s.drain(app_thread, &places);
            }
        }
        None => {
            // Once per process: a producer kicking a detached/unknown executor records
            // into a ring nobody runs (nothing reaches the screen).
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("winemagic gpu: kick on unknown executor {handle}");
            }
        }
    })
}

/// Hands everything committed to the session's executor thread (started on first use)
/// and returns at once. `present_hwnd` (0: none) is the window of a Present in it: its
/// placement is looked up now, on this (Wine) thread. Unknown handles are ignored.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_kick_async(handle: u64, present_hwnd: u64) {
    if present_hwnd != 0 {
        crate::renderqos::frame_thread();
    }
    vmmate_gpu::ftrace::ev(vmmate_gpu::ftrace::Ev::Kick, u64::from(present_hwnd != 0));
    {
        use vmmate_bstats::{col, unix};
        unix::add(col::UNIX, 1);
        unix::add(col::KICK, 1);
    }
    if crate::gpuproc::is_remote(handle) {
        return guard("kick_async", (), || {
            crate::gpuproc::kick_async(handle, present_hwnd)
        });
    }
    guard("kick_async", (), || {
        if present_hwnd == 0 && kick_cached(handle) {
            return;
        }
        let Some((_, places, _, place)) = parts(handle) else {
            vmm_gpu_kick(handle); // warns once
            return;
        };
        if present_hwnd != 0 && place.is_some() {
            locate(place, &places, present_hwnd);
        }
        kick_worker(handle);
    })
}

/// Wakes the session's executor thread (started on first use; without one, drains here).
pub(crate) fn kick_worker(handle: u64) {
    kick_worker_from(handle, true)
}

/// Up to four sessions this thread kicked asynchronously and their executor threads' wakes,
/// replaced round-robin (`VMMATE_GPU_KICK_LEAN`): handles are never reused, so a hit is that
/// session's thread unless it stopped (detached).
#[derive(Default)]
struct Kicked {
    slots: [Option<(u64, Arc<Wake>)>; 4],
    next: usize,
}

impl Kicked {
    /// Kicks `handle`'s cached executor thread; false: not cached, or it stopped.
    fn kick(&self, handle: u64) -> bool {
        match self.slots.iter().flatten().find(|(h, _)| *h == handle) {
            Some((_, w)) if !w.stopping() => {
                w.kick();
                true
            }
            _ => false,
        }
    }

    /// Caches `handle`'s wake in its own slot, else in the next one round-robin.
    fn keep(&mut self, handle: u64, wake: &Arc<Wake>) {
        let i = match self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|(h, _)| *h == handle))
        {
            Some(i) => i,
            None => {
                let i = self.next;
                self.next = (i + 1) % self.slots.len();
                i
            }
        };
        self.slots[i] = Some((handle, wake.clone()));
    }
}

thread_local! {
    static KICKED: RefCell<Kicked> = const {
        RefCell::new(Kicked {
            slots: [const { None }; 4],
            next: 0,
        })
    };
}

/// Kicks `handle`'s executor thread through this thread's [`KICKED`] without a lock; false
/// (nothing done): not cached, the thread stopped, or `VMMATE_GPU_KICK_LEAN=0`.
fn kick_cached(handle: u64) -> bool {
    kick_lean_switch()
        && KICKED
            .try_with(|c| c.borrow().kick(handle))
            .unwrap_or(false)
}

/// [`kick_worker`]; `app_thread` as [`kick_from`]'s.
fn kick_worker_from(handle: u64, app_thread: bool) {
    guard("kick_worker", (), || {
        if kick_cached(handle) {
            return;
        }
        let Some((s, places, worker, _)) = parts(handle) else {
            return;
        };
        let Ok(mut w) = worker.lock() else { return };
        if w.is_none() {
            *w = Worker::start(handle, s.clone(), places.clone());
        }
        match w.as_ref() {
            Some(w) => {
                if w.wake.lean {
                    let _ = KICKED.try_with(|c| c.borrow_mut().keep(handle, &w.wake));
                }
                w.kick()
            }
            None => {
                // No thread: synchronous, as before.
                drop(w);
                if let Ok(mut s) = s.lock() {
                    s.drain(app_thread, &places);
                }
            }
        }
    })
}

/// Blocks until the fence `value` of the ring has completed on the GPU, or `timeout_ms`
/// passed; returns the last completed fence, [`vmmate_gpucmd::ring::WAIT_REMOVED`] once the
/// device was removed and `value` has not completed, or `u64::MAX` for an unknown or detached
/// executor (nothing is pending there). Does not take the session lock, so it never waits for
/// a drain.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_wait(handle: u64, value: u64, timeout_ms: u32) -> u64 {
    vmmate_bstats::unix::add(vmmate_bstats::col::UNIX, 1);
    if value & vmmate_gpucmd::ring::WAIT_READ != 0 {
        let target = value & !vmmate_gpucmd::ring::WAIT_READ;
        if crate::gpuproc::is_remote(handle) {
            return guard("wait", u64::MAX, || {
                crate::gpuproc::wait_read(handle, target, timeout_ms)
            });
        }
        return guard("wait", u64::MAX, || wait_read(handle, target, timeout_ms));
    }
    if crate::gpuproc::is_remote(handle) {
        return guard("wait", u64::MAX, || {
            crate::gpuproc::wait(handle, value, timeout_ms)
        });
    }
    let r = guard("wait", u64::MAX, || match completed(handle) {
        Some(c) => c.wait(value, Duration::from_millis(u64::from(timeout_ms))),
        None => u64::MAX,
    });
    vmmate_gpu::ftrace::ev(vmmate_gpu::ftrace::Ev::WaitRet, r);
    r
}

/// The executor's summary at detach, newline included, formatted whole so it goes out in one
/// write (a line of another side of the process, e.g. the Direct3D face's stats line, cannot
/// land inside it). The harnesses parse this text: its bytes never change.
fn detached_line(handle: u64, st: &vmmate_gpu::Stats) -> String {
    format!(
        "winemagic gpu {handle}: detached after {} commands, {} draws, {} presents ({} zero-copy), {} indirect dropped, {} indirect splits, indirect_skipped_uncompiled={} indirect_miss_syncs={} indirect_miss_unqueued={}, {} errors{}\n",
        st.commands,
        st.draws,
        st.presents,
        st.zero_copy_presents,
        st.indirect_dropped,
        st.indirect_splits,
        st.indirect_skipped_uncompiled,
        st.indirect_miss_syncs,
        st.indirect_miss_unqueued,
        st.errors,
        if st.errors > 0 { ":" } else { "" }
    )
}

/// Drains what is left, then drops the executor and forgets the mappings. Unknown handles
/// are ignored.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_detach(handle: u64) {
    detach_from(handle, true)
}

/// [`vmm_gpu_detach`] for the callers of [`vmm_gpu_kick_known`]: the final drain takes known
/// placements.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_gpu_detach_known(handle: u64) {
    detach_from(handle, false)
}

fn detach_from(handle: u64, app_thread: bool) {
    if crate::gpuproc::is_remote(handle) {
        return guard("detach", (), || crate::gpuproc::detach(handle, app_thread));
    }
    struct RestoreClosing(Option<Arc<AtomicBool>>);
    impl Drop for RestoreClosing {
        fn drop(&mut self) {
            vmmate_metal::hold::set_closing(self.0.take());
        }
    }
    guard("detach", (), || {
        // dropped last: the executor's own drop keeps the short limits too
        let flag = Arc::new(AtomicBool::new(true));
        let _closing = RestoreClosing(vmmate_metal::hold::set_closing(Some(flag)));
        let s = sessions().lock().ok().and_then(|mut m| m.remove(&handle));
        // The executor thread first (outside the session lock: it may be draining).
        if let Some(w) = s.as_ref().and_then(|e| e.worker.lock().ok()?.take()) {
            w.stop();
        }
        if crate::placecache::on() {
            let (lookups, hits) = crate::placecache::CACHE.counts();
            eprintln!(
                "winemagic gpu {handle}: place cache: {hits} of {lookups} present placements cached"
            );
        }
        if let Some(e) = s
            && let Ok(mut s) = e.session.lock()
        {
            s.drain(app_thread, &e.places);
            // Nothing may write the ring once we return (the producer frees it).
            s.executor.shutdown_fences();
            let st = s.executor.stats();
            {
                use std::io::Write;
                let _ = std::io::stderr()
                    .lock()
                    .write_all(detached_line(handle, &st).as_bytes());
            }
            if st.errors > 0
                && let Ok(l) = s.errors.lock()
            {
                for line in l.summary() {
                    eprintln!("  {line}");
                }
            }
            if let Some(e) = s.stats.take() {
                crate::statline::detach(&e);
            }
        }
    })
}

/// GPU-process side ([`crate::gpuproc`]): attaches an executor to a ring whose producer
/// is another process. It advertises protocol 1.3 and refuses producer-memory commands
/// (addresses there mean nothing here), and `wake` runs after every drain and every
/// fence the GPU completes (it wakes the producer's sleepers on the fence word).
/// Advertising 1.3 also hides the 1.22 GPU hello it published (the producer reads one only
/// from a consumer at 1.22 or later): under `VMMATE_GPU_PROCESS=1` the D3D12 caps stay at
/// today's answers even with `VMMATE_D3D12_CAPS=next` (vmmate-d3d12 `caps::answers`).
pub(crate) fn attach_foreign(
    ring: *mut c_void,
    ring_len: u64,
    heap: *mut c_void,
    heap_len: u64,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> Result<u64, String> {
    let h = attach(ring, ring_len, heap, heap_len, None, true)?;
    let (s, ..) = parts(h).ok_or("session gone")?;
    if let Ok(mut s) = s.lock() {
        s.consumer.advertise_minor(3);
        s.on_drain = Some(wake.clone());
        if wait_word_switch() {
            // the producer's sleepers map the ring from the app process: the shared variant
            let base = ring as usize;
            s.consumer
                .set_read_wake(Some(Arc::new(move || wake_read(base, true))));
        }
    }
    if let Some(c) = completed(h) {
        c.set_notify(Box::new(move || wake()));
    }
    Ok(h)
}

/// GPU-process side of a synchronous kick: drains here, asking the app for each window's
/// placement (`ask`).
pub(crate) fn kick_foreign(handle: u64, ask: &mut dyn FnMut(u64) -> Option<(u64, i32, i32)>) {
    guard("kick_foreign", (), || {
        let Some((s, places, worker, _)) = parts(handle) else {
            return;
        };
        let threaded = worker.lock().is_ok_and(|w| w.is_some());
        let mut earlier = false;
        if let Ok(mut s) = s.lock()
            && (!threaded || s.consumer.has_pending())
        {
            let before = s.executor.deferred_due();
            s.drain_located(
                Locate::Remote(ask),
                &places,
                threaded && kick_async_switch(),
            );
            earlier = s
                .executor
                .deferred_due()
                .is_some_and(|d| before.is_none_or(|b| d < b));
        }
        // a Present deferred here is shown by the executor thread's timer: it learns the time
        // when the first one is now due sooner than it knew (a later one it finds on waking)
        if earlier
            && let Ok(w) = worker.lock()
            && let Some(w) = w.as_ref()
        {
            w.kick();
        }
    })
}

/// GPU-process side of an asynchronous kick: remembers the Present's placement the app
/// looked up and wakes the executor thread.
pub(crate) fn kick_async_foreign(handle: u64, placed: Option<(u64, (u64, i32, i32))>) {
    if let (Some((hwnd, p)), Some((_, places, ..))) = (placed, parts(handle)) {
        remember(&places, hwnd, p);
    }
    kick_worker(handle);
}

/// The executor thread's wake protocol (`VMMATE_GPU_KICK_LEAN` and the old path), host only:
/// no session, no GPU.
#[cfg(test)]
mod wake_tests {
    use super::{Kicked, Next, Wake};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    /// Spins until `f` holds; false after 10 s.
    fn until(f: impl Fn() -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while !f() {
            if Instant::now() > end {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }

    /// An executor thread without a session, as `executor_thread`: `drain` runs for each
    /// kick it picks up; returns the last kick it drained.
    fn executor(wake: &Arc<Wake>, drain: impl Fn(u64) + Send + 'static) -> JoinHandle<u64> {
        let wake = wake.clone();
        std::thread::spawn(move || {
            let mut seen = 0;
            while let Next::Kick { seq, .. } = wake.next(seen, None) {
                seen = seq;
                drain(seq);
                wake.drained(seq);
            }
            if let Ok(mut d) = wake.done.lock() {
                d.1 = true;
            }
            wake.done_cv.notify_all();
            seen
        })
    }

    fn parked(w: &Wake) -> bool {
        w.parked.0.load(Ordering::SeqCst)
    }

    fn signals(w: &Wake) -> u64 {
        w.notified.load(Ordering::Relaxed)
    }

    #[test]
    fn a_kick_wakes_a_parked_executor() {
        for lean in [true, false] {
            let wake = Arc::new(Wake::new(lean));
            let last = Arc::new(AtomicU64::new(0));
            let l = last.clone();
            let t = executor(&wake, move |s| l.store(s, Ordering::SeqCst));
            for i in 1..=200u64 {
                if lean {
                    assert!(until(|| parked(&wake)), "lean: parked before kick {i}");
                } else {
                    std::thread::sleep(Duration::from_micros(50));
                }
                assert_eq!(wake.kick(), i);
                assert!(
                    until(|| last.load(Ordering::SeqCst) == i),
                    "lean {lean}: kick {i}"
                );
            }
            if lean {
                assert_eq!(
                    signals(&wake),
                    200,
                    "one signal per kick to a parked thread"
                );
            }
            wake.stop();
            assert_eq!(t.join().unwrap(), 200);
        }
    }

    /// Lean: 10 000 kicks while the executor drains send no signal (the old path sends one per
    /// kick); the drain after them covers all of them.
    #[test]
    fn kicks_while_draining_send_no_signal() {
        const KICKS: u64 = 10_000;
        for lean in [true, false] {
            let wake = Arc::new(Wake::new(lean));
            let busy = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let (b, r) = (busy.clone(), release.clone());
            let t = executor(&wake, move |s| {
                if s == 1 {
                    b.store(true, Ordering::SeqCst);
                    while !r.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                }
            });
            if lean {
                assert!(until(|| parked(&wake)));
            }
            wake.kick();
            assert!(until(|| busy.load(Ordering::SeqCst)));
            let before = signals(&wake);
            for _ in 0..KICKS {
                wake.kick();
            }
            let during = signals(&wake) - before;
            release.store(true, Ordering::SeqCst);
            assert!(until(|| wake.done.lock().unwrap().0 == KICKS + 1));
            if lean {
                assert_eq!(during, 0, "lean: no signal while draining");
                assert!(until(|| parked(&wake)));
                assert_eq!(
                    signals(&wake),
                    before,
                    "lean: no signal after the drain either"
                );
            } else {
                assert_eq!(during, KICKS, "old path: a signal per kick");
            }
            eprintln!("lean {lean}: {during} signals for {KICKS} kicks while draining");
            wake.stop();
            assert_eq!(t.join().unwrap(), KICKS + 1);
        }
    }

    #[test]
    fn stop_ends_the_executor() {
        for lean in [true, false] {
            // parked
            let wake = Arc::new(Wake::new(lean));
            let t = executor(&wake, |_| {});
            wake.kick();
            assert!(until(|| wake.done.lock().unwrap().0 == 1));
            if lean {
                assert!(until(|| parked(&wake)));
            }
            assert!(!wake.stopping());
            wake.stop();
            assert_eq!(wake.stopping(), lean);
            assert!(
                until(|| t.is_finished()),
                "lean {lean}: parked thread stops"
            );
            assert_eq!(t.join().unwrap(), 1);
            // draining, with kicks pending: the stop wins over them
            let wake = Arc::new(Wake::new(lean));
            let busy = Arc::new(AtomicBool::new(false));
            let release = Arc::new(AtomicBool::new(false));
            let (b, r) = (busy.clone(), release.clone());
            let t = executor(&wake, move |_| {
                b.store(true, Ordering::SeqCst);
                while !r.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
            });
            wake.kick();
            assert!(until(|| busy.load(Ordering::SeqCst)));
            wake.kick();
            wake.stop();
            release.store(true, Ordering::SeqCst);
            assert!(until(|| t.is_finished()), "lean {lean}: busy thread stops");
            assert_eq!(t.join().unwrap(), 1);
            // and a synchronous kick on the stopped thread returns false (the caller drains)
            assert!(!wake.kick_and_wait());
        }
    }

    /// Racing kicks from several threads into an executor that parks between short drains: every
    /// kick is drained (a lost wakeup leaves one waiting for 10 s and fails).
    #[test]
    fn no_lost_wakeup_under_racing_kicks() {
        for lean in [true, false] {
            let wake = Arc::new(Wake::new(lean));
            let t = executor(&wake, |_| {});
            let kickers: Vec<_> = (0..4)
                .map(|_| {
                    let w = wake.clone();
                    std::thread::spawn(move || {
                        for _ in 0..5000 {
                            let n = w.kick();
                            if !until(|| w.done.lock().unwrap().0 >= n) {
                                return false;
                            }
                        }
                        true
                    })
                })
                .collect();
            for k in kickers {
                assert!(k.join().unwrap(), "lean {lean}: a kick was never drained");
            }
            eprintln!("lean {lean}: {} signals for 20000 kicks", signals(&wake));
            wake.stop();
            assert_eq!(t.join().unwrap(), 20_000);
        }
    }

    /// The thread-local cache keeps four sessions round-robin: two sessions kicked in turn both
    /// hit, a fifth evicts the oldest, caching a cached session again takes no slot, and a
    /// stopped session misses.
    #[test]
    fn kicked_cache_keeps_four_sessions() {
        let w: Vec<Arc<Wake>> = (0..5).map(|_| Arc::new(Wake::new(true))).collect();
        let seq = |i: usize| w[i].seq.0.load(Ordering::SeqCst);
        let mut k = Kicked::default();
        assert!(!k.kick(0));
        k.keep(0, &w[0]);
        k.keep(1, &w[1]);
        for i in 0..100u64 {
            assert!(k.kick(i % 2));
        }
        assert_eq!((seq(0), seq(1)), (50, 50));
        k.keep(2, &w[2]);
        k.keep(3, &w[3]);
        k.keep(1, &w[1]);
        assert!((0..4).all(|h| k.kick(h)), "four sessions cached");
        k.keep(4, &w[4]);
        assert!(!k.kick(0), "the fifth evicts the oldest");
        assert!((1..5).all(|h| k.kick(h)));
        w[2].stop();
        assert!(!k.kick(2), "a stopped session misses");
        assert_eq!(seq(2), 2);
    }

    /// A synchronous kick returns after a drain that started after it, not after the drain in
    /// progress when it came.
    #[test]
    fn kick_and_wait_returns_after_a_later_drain() {
        for lean in [true, false] {
            let wake = Arc::new(Wake::new(lean));
            let started = Arc::new(Mutex::new(Vec::new()));
            let finished = Arc::new(AtomicU64::new(0));
            let release = Arc::new(AtomicBool::new(false));
            let (s, f, r) = (started.clone(), finished.clone(), release.clone());
            let t = executor(&wake, move |seq| {
                s.lock().unwrap().push(seq);
                if seq == 1 {
                    while !r.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                }
                f.fetch_add(1, Ordering::SeqCst);
            });
            wake.kick();
            assert!(until(|| started.lock().unwrap().len() == 1));
            let w = wake.clone();
            let f = finished.clone();
            let sync = std::thread::spawn(move || (w.kick_and_wait(), f.load(Ordering::SeqCst)));
            std::thread::sleep(Duration::from_millis(50));
            assert!(
                !sync.is_finished(),
                "lean {lean}: returned during the earlier drain"
            );
            release.store(true, Ordering::SeqCst);
            let (ok, drains) = sync.join().unwrap();
            assert!(ok);
            assert!(drains >= 2, "lean {lean}: returned after {drains} drains");
            assert_eq!(*started.lock().unwrap(), vec![1, 2]);
            wake.stop();
            t.join().unwrap();
        }
    }

    /// A deferred Present's time passes with nothing kicked: `Tail`; a kick before it: `Kick`.
    #[test]
    fn due_time_gives_a_tail() {
        for lean in [true, false] {
            let wake = Arc::new(Wake::new(lean));
            let t0 = Instant::now();
            let due = t0 + Duration::from_millis(20);
            assert_eq!(wake.next(0, Some(due)), Next::Tail);
            assert!(t0.elapsed() >= Duration::from_millis(20));
            let w = wake.clone();
            let k = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                w.kick();
            });
            let far = Instant::now() + Duration::from_secs(10);
            assert!(matches!(wake.next(0, Some(far)), Next::Kick { seq: 1, .. }));
            k.join().unwrap();
            assert!(!parked(&wake));
        }
    }

    /// ns per asynchronous kick, old path vs lean, with no executor thread and with one that is
    /// always busy draining (the case measured on FFXIV). Prints only:
    /// `cargo test -p vmmate-display --features gpu --lib --release -- --ignored --nocapture kick_cost`
    #[test]
    #[ignore]
    fn kick_cost() {
        const N: u64 = 2_000_000;
        for busy in [false, true] {
            for lean in [false, true] {
                let wake = Arc::new(Wake::new(lean));
                let t = busy.then(|| {
                    executor(&wake, |_| {
                        let t = Instant::now();
                        while t.elapsed() < Duration::from_micros(2) {
                            std::hint::spin_loop();
                        }
                    })
                });
                let t0 = Instant::now();
                for _ in 0..N {
                    wake.kick();
                }
                let ns = t0.elapsed().as_nanos() as f64 / N as f64;
                println!(
                    "kick_cost: {} executor, {}: {ns:.1} ns/kick, {} signals",
                    if busy { "busy" } else { "no" },
                    if lean { "lean" } else { "old " },
                    signals(&wake)
                );
                wake.stop();
                if let Some(t) = t {
                    t.join().unwrap();
                }
            }
        }
        // the lookup before the kick: the old path's session table and executor slot locks with
        // the Arc clones of parts(), vs this thread's cached wake (KICKED)
        type Slot = Arc<Mutex<Option<Arc<Wake>>>>;
        type Table = Mutex<std::collections::HashMap<u64, (Arc<u8>, Arc<u8>, Slot)>>;
        let table: Table = Mutex::new(std::collections::HashMap::new());
        let wake = Arc::new(Wake::new(true));
        let slot: Slot = Arc::new(Mutex::new(Some(wake.clone())));
        table
            .lock()
            .unwrap()
            .insert(7, (Arc::new(0), Arc::new(0), slot));
        let t0 = Instant::now();
        for _ in 0..N {
            let p = table
                .lock()
                .unwrap()
                .get(&std::hint::black_box(7))
                .map(|e| (e.0.clone(), e.1.clone(), e.2.clone()));
            let (_, _, s) = p.unwrap();
            let g = s.lock().unwrap();
            std::hint::black_box(g.as_ref().map(|w| w.lean));
        }
        let old = t0.elapsed().as_nanos() as f64 / N as f64;
        let cached = std::cell::RefCell::new(Some((7u64, wake)));
        let t0 = Instant::now();
        for _ in 0..N {
            let c = cached.borrow();
            std::hint::black_box(
                c.as_ref()
                    .filter(|(h, w)| *h == std::hint::black_box(7) && !w.stopping())
                    .is_some(),
            );
        }
        let lean = t0.elapsed().as_nanos() as f64 / N as f64;
        println!("kick_cost: lookup model, old {old:.1} ns, lean (cached) {lean:.1} ns");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_gpucmd::cmd::*;
    use vmmate_gpucmd::{Cmd, Data, List, OwnedRing, Producer};

    /// The fixture's `--d3d11-draw` scene (the bytes the e2e test runs under Wine).
    mod scene {
        include!("../../vmmate-fixture/src/d3d_scene.rs");
    }
    use scene::*;

    /// gfx-v3 review: an error value handed back as a copy number (a win32u from before
    /// gfx-v3 stores it) is nothing to wait for; real copy numbers are kept.
    #[test]
    fn vk_error_values_are_not_copy_numbers() {
        // gpu-test-guard: cpu-only: vmm_vk_layer_wait returns on an error value before vk_presenter
        assert_eq!(vk_copy_number(0), Some(0));
        assert_eq!(vk_copy_number(41), Some(41));
        assert_eq!(vk_copy_number((1 << 63) - 1), Some((1 << 63) - 1));
        for r in [VK_ERROR_SURFACE_LOST_KHR, VK_ERROR_OUT_OF_DATE_KHR] {
            assert_eq!(vk_copy_number(vk_error(r)), None, "{r}");
        }
        assert_eq!(vk_copy_number(u64::MAX), None);
        assert_eq!(vmm_vk_layer_wait(vk_error(VK_ERROR_OUT_OF_DATE_KHR), 0), 1);
    }

    /// OBS1: the detach summary keeps the bytes the harnesses parse (ctrsum.py, flipjudge.py).
    #[test]
    fn detached_line_bytes_are_unchanged() {
        // gpu-test-guard: cpu-only: formats a summary from plain counters
        let mut st = vmmate_gpu::Stats::default();
        (st.commands, st.draws, st.presents, st.zero_copy_presents) = (91234, 48810, 1802, 1790);
        (st.indirect_dropped, st.indirect_splits, st.errors) = (3, 12, 0);
        (
            st.indirect_skipped_uncompiled,
            st.indirect_miss_syncs,
            st.indirect_miss_unqueued,
        ) = (4, 2, 1);
        assert_eq!(
            detached_line(7, &st),
            "winemagic gpu 7: detached after 91234 commands, 48810 draws, 1802 presents (1790 zero-copy), 3 indirect dropped, 12 indirect splits, indirect_skipped_uncompiled=4 indirect_miss_syncs=2 indirect_miss_unqueued=1, 0 errors\n"
        );
        st.errors = 5;
        assert_eq!(
            detached_line(7, &st),
            "winemagic gpu 7: detached after 91234 commands, 48810 draws, 1802 presents (1790 zero-copy), 3 indirect dropped, 12 indirect splits, indirect_skipped_uncompiled=4 indirect_miss_syncs=2 indirect_miss_unqueued=1, 5 errors:\n"
        );
    }

    /// gfx-v3b: only `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT` swapchains are linear light.
    #[test]
    fn vk_colour_spaces() {
        assert!(vk_linear(VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT));
        assert!(!vk_linear(0)); // VK_COLOR_SPACE_SRGB_NONLINEAR_KHR
        assert!(!vk_linear(1_000_104_001)); // VK_COLOR_SPACE_DISPLAY_P3_NONLINEAR_EXT
    }

    /// GPU (gfx-v3 review): a frame copy that fails the same way for every image (no
    /// presenter, a format the copy refuses) is not a fault the app hears of (each
    /// `VK_ERROR_OUT_OF_DATE_KHR` would recreate its swapchain, every frame); a frame feed
    /// whose output fails so reports nothing to the next presents.
    #[test]
    fn persistent_frame_copy_failures_are_not_reported() {
        vmmate_gpulock::gpu_test_guard!();
        use vmmate_gpu::FrameOut;
        let _pool = vmmate_metal::Pool::new();
        let dev = vmmate_metal::Device::system_default().expect("Metal device");
        let tex = |format| {
            Arc::new(
                dev.new_texture_2d(
                    format,
                    16,
                    8,
                    vmmate_metal::TextureUsage::SHADER_READ,
                    vmmate_metal::StorageMode::Private,
                )
                .unwrap(),
            )
        };
        let mut no_presenter = VkFrameOut {
            hwnd: 0x5150,
            place: Arc::new(Mutex::new((0x5150, 0, 0))),
            presenter: None,
            pacer: Pacer::default(),
            shown: false,
            show: Arc::new(Mutex::new(FrameShow::default())),
        };
        let bgra = tex(vmmate_metal::PixelFormat::Bgra8Unorm);
        assert!(
            no_presenter.copy(&bgra, true).is_err(),
            "no presenter fails"
        );
        assert_eq!(no_presenter.show(&bgra, true), Ok(()), "but is no fault");
        let mut out = VkFrameOut {
            presenter: vmmate_gpu::SurfacePresenter::new(dev.clone()).ok(),
            ..no_presenter
        };
        let uint = tex(vmmate_metal::PixelFormat::Rgba8Uint);
        assert!(out.copy(&uint, true).is_err(), "a refused format fails");
        assert_eq!(out.show(&uint, true), Ok(()), "but is no fault");
        // through a frame feed: images whose output fails never become a fault
        let feed = Arc::new(vmmate_gpu::LayerFeed::frame(Box::new(out), &dev).unwrap());
        let q = dev.new_queue().unwrap();
        let presenter = std::sync::Mutex::new(vmmate_gpu::ExternalLayerPresenter::new(dev.clone()));
        for _ in 0..3 {
            // SAFETY: a live queue of `dev`.
            let (_, wait) = unsafe {
                vmmate_gpu::ExternalLayerPresenter::present_shared(
                    &presenter,
                    q.raw(),
                    &uint,
                    &feed,
                    0,
                    true,
                )
            }
            .unwrap();
            drop(wait);
            feed.wait_taken(feed.posted(), Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(30));
            assert!(!feed.take_fault(), "no fault reported");
        }
    }

    /// CPU only: the layer HUD image is the HUD box at the inset, white text on dark.
    #[test]
    fn hud_overlay_is_the_box_at_the_inset() {
        let text = "  60.0 FPS   16.7 MS";
        let o = hud_overlay(text);
        let (w, h) = crate::hud::size(text);
        assert_eq!((o.width, o.height), (w as u32, h as u32));
        assert_eq!((o.x, o.y), (HUD_INSET as u32, HUD_INSET as u32));
        assert_eq!(o.bgra.len(), w * h * 4);
        let px: Vec<u32> = o
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| u32::from_le_bytes(*p))
            .collect();
        assert!(px.iter().all(|&p| p == 0xFFFF_FFFF || p == 0xFF10_1010));
        assert!(px.iter().filter(|&&p| p == 0xFFFF_FFFF).count() > 100);
    }

    /// Window lookup stand-in: root = hwnd + 0x10, client origin at screen (7, 3).
    /// Windows with bit 0x800 set have their client origin at (-2, -1) instead (partly off
    /// the screen and their root's surface).
    unsafe extern "C" fn place(hwnd: u64, root: *mut u64, x: *mut i32, y: *mut i32) {
        let (cx, cy) = if hwnd & 0x800 != 0 { (-2, -1) } else { (7, 3) };
        // SAFETY: valid out pointers from `locate`.
        unsafe {
            *root = hwnd + 0x10;
            *x = cx;
            *y = cy;
        }
    }

    /// A frame for `root` in a private directory, registered as this process's own.
    struct TestFrame {
        dir: std::path::PathBuf,
        root: u64,
        /// A hung test ends in seconds.
        _watchdog: crate::testguard::Watchdog,
    }

    impl TestFrame {
        fn new(root: u64, w: u32, h: u32) -> TestFrame {
            let dir = std::env::temp_dir().join(format!("vmm-gpu-{}-{root:x}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let f = crate::Frame::create(&dir, root, w, h).unwrap();
            crate::registry()
                .lock()
                .unwrap()
                .insert(root, Arc::new(Mutex::new(f)));
            TestFrame {
                dir,
                root,
                _watchdog: crate::testguard::watchdog(
                    std::thread::current().name().unwrap_or("gpu test"),
                    120,
                ),
            }
        }
        /// RGB of frame pixel (x, y).
        fn px(&self, x: usize, y: usize) -> [u8; 3] {
            let s = crate::read(&self.dir, self.root).unwrap();
            let i = (y * s.width as usize + x) * 3;
            [s.rgb[i], s.rgb[i + 1], s.rgb[i + 2]]
        }
    }

    impl Drop for TestFrame {
        fn drop(&mut self) {
            crate::registry().lock().unwrap().remove(&self.root);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Pushes `cmds` (plus a fence) through a fresh ring and the bridge; returns the
    /// fence the executor reported.
    fn run<C: vmmate_gpucmd::Command>(cmds: &[C]) -> u64 {
        let _watchdog = crate::testguard::watchdog("gpu run()", 120);
        let mut ring = OwnedRing::new(1 << 16).unwrap();
        // SAFETY: the ring outlives both ends (detached below before it is dropped).
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; no heap.
        let h = unsafe {
            vmm_gpu_attach(
                ring.as_mut_ptr().cast(),
                ring.len() as u64,
                std::ptr::null_mut(),
                0,
                Some(place),
            )
        };
        assert_ne!(h, 0);
        for c in cmds {
            p.try_push(c).unwrap();
        }
        p.try_push(&Cmd::Fence { value: 5 }).unwrap();
        p.commit();
        vmm_gpu_kick(h);
        // Presents complete asynchronously, and the fence after one with them: the
        // executor's completion thread reports it when the GPU is done, no further kick.
        let waited = vmm_gpu_wait(h, 5, 10_000);
        let fence = p.completed_fence();
        assert_eq!(waited, fence, "the waiter and the ring agree");
        vmm_gpu_detach(h);
        vmm_gpu_kick(h); // detached: ignored
        let t = Instant::now();
        assert_eq!(vmm_gpu_wait(h, fence + 1, 10_000), u64::MAX, "detached");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "never blocks once detached"
        );
        fence
    }

    fn target(id: u32, w: u32, h: u32) -> [Cmd<'static>; 2] {
        target_fmt(id, w, h, 87) // B8G8R8A8_UNORM, like the fixture's swap chain
    }

    fn target_fmt(id: u32, w: u32, h: u32, format: u32) -> [Cmd<'static>; 2] {
        [
            Cmd::CreateTexture2D {
                id,
                desc: Texture2DDesc {
                    width: w,
                    height: h,
                    mip_levels: 1,
                    array_size: 1,
                    format,
                    sample_count: 1,
                    bind_flags: 0x20,
                    ..Default::default()
                },
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: id + 1,
                kind: ViewKind::RenderTarget,
                desc: ViewDesc {
                    resource: id,
                    dimension: 4,
                    ..Default::default()
                },
            },
        ]
    }

    #[test]
    fn error_log_counts_repeats_and_summarizes_most_frequent_first() {
        let mut l = ErrorLog::default();
        for m in ["b", "a", "b", "c", "b", "a"] {
            l.record(0, m.to_string());
        }
        assert_eq!(l.summary(), vec!["3 x b", "2 x a", "1 x c"]);
        for i in 0..2 * DISTINCT_LOG_LIMIT {
            l.record(0, format!("e{i}"));
        }
        assert_eq!(l.counts.len(), 3 + 2 * DISTINCT_LOG_LIMIT, "all counted");
    }

    #[test]
    fn bad_arguments_and_unknown_handles_are_harmless() {
        vmmate_gpulock::gpu_test_guard!();
        // SAFETY: null ring is rejected before any access.
        let h = unsafe { vmm_gpu_attach(std::ptr::null_mut(), 0, std::ptr::null_mut(), 0, None) };
        assert_eq!(h, 0);
        let mut junk = vec![0u64; 1024];
        // SAFETY: valid memory, but not an initialized ring: rejected.
        let h = unsafe {
            vmm_gpu_attach(
                junk.as_mut_ptr().cast(),
                8192,
                std::ptr::null_mut(),
                0,
                None,
            )
        };
        assert_eq!(h, 0);
        vmm_gpu_kick(0xdead);
        vmm_gpu_detach(0xdead);
    }

    #[test]
    fn visible_pieces_are_the_rect_inside_the_clip_in_surface_coordinates() {
        // surface at screen (100, 50); the window's rect 0..8 x 0..6 of the surface
        let clip = [
            [100, 50, 108, 52],
            [100, 52, 102, 54],
            [106, 52, 108, 54],
            [100, 54, 108, 56],
            [0, 0, 5, 5],
        ];
        let p = visible_pieces(&clip, [0, 0, 8, 6], (100, 50));
        assert_eq!(
            p,
            vec![[0, 0, 8, 2], [0, 2, 2, 4], [6, 2, 8, 4], [0, 4, 8, 6]],
            "off-surface clip dropped"
        );
        // a dirty-region present: only its part of the clip
        let p = visible_pieces(&clip, [3, 1, 7, 3], (100, 50));
        assert_eq!(p, vec![[3, 1, 7, 2], [6, 2, 7, 3]]);
        assert!(
            visible_pieces(&[], [0, 0, 8, 6], (100, 50)).is_empty(),
            "entirely covered"
        );
        let many = vec![[100, 50, 101, 51]; 100];
        assert_eq!(
            visible_pieces(&many, [0, 0, 8, 6], (100, 50)).len(),
            1 + vmmate_gpu::MAX_PIECES
        );
    }

    /// Ring -> Metal -> frame: a cleared 4x2 target presented through the bridge lands in
    /// the root window's frame at the client origin `place` reported.
    #[test]
    fn present_lands_in_the_root_frame_at_the_client_origin() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0010;
        let frame = TestFrame::new(HWND + 0x10, 32, 32);
        let colors = [ColorAttachment {
            rtv: 2,
            load: LoadAction::Clear,
            clear: [1.0, 0.0, 0.0, 1.0],
        }];
        let mut cmds = target(1, 4, 2).to_vec();
        cmds.extend([
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: 1,
                hwnd: HWND,
                sync_interval: 1,
                flags: 0,
            },
        ]);
        assert_eq!(run(&cmds), 5, "fence signalled by the kick");
        assert_eq!(frame.px(7, 3), [255, 0, 0], "client origin");
        assert_eq!(frame.px(10, 4), [255, 0, 0], "last presented pixel");
        assert_eq!(frame.px(11, 3), [0, 0, 0], "right of the 4x2 image");
        assert_eq!(frame.px(7, 5), [0, 0, 0], "below the 4x2 image");
    }

    /// Asynchronous kicks: the executor thread drains while the producer keeps recording;
    /// a Present lands at the placement looked up on the kicking thread, fences complete
    /// in order, a synchronous kick in between drains on the caller, and detach stops the
    /// thread and drains the rest.
    #[test]
    fn async_kicks_run_on_the_executor_thread_in_order() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0610; // client origin (7, 3)
        let frame = TestFrame::new(HWND + 0x10, 32, 32);
        let mut ring = OwnedRing::new(1 << 18).unwrap();
        // SAFETY: the ring outlives both ends (detached below before it is dropped).
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; no heap.
        let h = unsafe {
            vmm_gpu_attach(
                ring.as_mut_ptr().cast(),
                ring.len() as u64,
                std::ptr::null_mut(),
                0,
                Some(place),
            )
        };
        assert_ne!(h, 0);
        for c in target(1, 4, 2) {
            p.try_push(&c).unwrap();
        }
        let mut fence = 0;
        for i in 0..60u64 {
            let c = if i % 2 == 0 {
                [1.0, 0.0, 0.0, 1.0]
            } else {
                [0.0, 1.0, 0.0, 1.0]
            };
            for c in clear_and_present(1, HWND, c) {
                p.try_push(&c).unwrap();
            }
            fence += 1;
            p.try_push(&Cmd::Fence { value: fence }).unwrap();
            p.commit();
            if i == 30 {
                vmm_gpu_kick(h); // synchronous, between asynchronous ones
            } else {
                vmm_gpu_kick_async(h, HWND);
            }
            // At most 2 frames in flight, as the producer bounds it.
            if fence > 2 {
                assert!(vmm_gpu_wait(h, fence - 2, 10_000) >= fence - 2);
            }
        }
        assert_eq!(vmm_gpu_wait(h, fence, 10_000), fence);
        assert_eq!(p.completed_fence(), fence);
        assert_eq!(frame.px(7, 3), [0, 255, 0], "the last present, placed");
        assert_eq!(frame.px(10, 4), [0, 255, 0]);
        assert_eq!(frame.px(11, 3), [0, 0, 0]);
        // Committed but only kicked asynchronously right before detach: detach drains it.
        for c in clear_and_present(1, HWND, [0.0, 0.0, 1.0, 1.0]) {
            p.try_push(&c).unwrap();
        }
        p.commit();
        vmm_gpu_kick_async(h, HWND);
        vmm_gpu_detach(h);
        vmm_gpu_kick_async(h, HWND); // detached: ignored
        let t = Instant::now();
        while frame.px(7, 3) != [0, 0, 255] && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(frame.px(7, 3), [0, 0, 255], "drained at detach");
    }

    /// The fixture's draw scene on Metal: exactly the colours scripts/e2e.py `d3d11-draw`
    /// expects on screen (inside the triangle, the clear around it).
    #[test]
    fn fixture_draw_scene_renders_the_expected_colours() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0110;
        const W: u32 = 64;
        const H: u32 = 48;
        let frame = TestFrame::new(HWND + 0x10, 80, 60);
        let (vs, ps) = (scene_bytes(&SCENE_VS), scene_bytes(&SCENE_PS));
        let (verts, vs_cb, ps_cb) = (
            scene_bytes(&SCENE_VERTICES),
            scene_bytes(&SCENE_VS_CB),
            scene_bytes(&SCENE_PS_CB),
        );
        let elements = [
            InputElement {
                semantic: b"POSITION",
                semantic_index: 0,
                format: 16, // R32G32_FLOAT
                input_slot: 0,
                aligned_byte_offset: 0,
                per_instance: false,
                instance_step_rate: 0,
            },
            InputElement {
                semantic: b"COLOR",
                semantic_index: 0,
                format: 2, // R32G32B32A32_FLOAT
                input_slot: 0,
                aligned_byte_offset: 8,
                per_instance: false,
                instance_step_rate: 0,
            },
        ];
        let colors = [ColorAttachment {
            rtv: 2,
            load: LoadAction::Clear,
            clear: SCENE_CLEAR,
        }];
        let vbs = [VertexBuffer {
            buffer: 10,
            stride: SCENE_STRIDE,
            offset: 0,
        }];
        let viewport = [Viewport {
            x: 0.0,
            y: 0.0,
            width: W as f32,
            height: H as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        // bind_flags: 1 = vertex buffer, 4 = constant buffer
        let buffer = |id, bytes, bind_flags| Cmd::CreateBuffer {
            id,
            desc: BufferDesc {
                size: <[u8]>::len(bytes) as u32,
                bind_flags,
                ..Default::default()
            },
            init: Data::Inline(bytes),
        };
        let mut cmds = target(1, W, H).to_vec();
        cmds.extend([
            buffer(10, &verts, 1),
            buffer(11, &vs_cb, 4),
            buffer(12, &ps_cb, 4),
            Cmd::CreateShader {
                id: 20,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&vs),
            },
            Cmd::CreateShader {
                id: 21,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            },
            Cmd::CreateInputLayout {
                id: 22,
                elements: List::Slice(&elements),
                signature: Data::Inline(&vs),
            },
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    vs: 20,
                    ps: 21,
                    input_layout: 22,
                    topology: 4,
                    sample_mask: u32::MAX,
                    ..Default::default()
                },
            },
            Cmd::SetViewports {
                viewports: List::Slice(&viewport),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            },
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Vertex,
                slot: 0,
                buffer: 11,
                offset: 0,
                size: 0,
            },
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Pixel,
                slot: 0,
                buffer: 12,
                offset: 0,
                size: 0,
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: 1,
                hwnd: HWND,
                sync_interval: 1,
                flags: 0,
            },
        ]);
        assert_eq!(run(&cmds), 5);
        // Client (x, y) is frame (7 + x, 3 + y).
        let at = |x: u32, y: u32| frame.px(7 + x as usize, 3 + y as usize);
        assert_eq!(at(W / 2, H / 2), SCENE_INSIDE_RGB, "triangle centre");
        // Near the bottom-left vertex (NDC (-0.4, -0.45)), inside.
        assert_eq!(
            at(W * 3 / 10, H * 29 / 40),
            SCENE_INSIDE_RGB,
            "inside, bottom left"
        );
        for (x, y) in [
            (1, 1),
            (W - 2, 1),
            (1, H - 2),
            (W - 2, H - 2),
            (W * 7 / 10, H / 4),
        ] {
            assert_eq!(at(x, y), SCENE_CLEAR_RGB, "clear at {x},{y}");
        }
    }

    /// Clear `tex` (its RTV is `tex + 1`) to `rgba` and present it into `hwnd`.
    fn clear_and_present(tex: u32, hwnd: u64, rgba: [f32; 4]) -> Vec<Cmd<'static>> {
        // Leaked: a few bytes per call, test only (commands borrow their lists).
        let colors: &'static [ColorAttachment] = Box::leak(Box::new([ColorAttachment {
            rtv: tex + 1,
            load: LoadAction::Clear,
            clear: rgba,
        }]));
        vec![
            Cmd::BeginPass {
                colors: List::Slice(colors),
                depth: DepthAttachment::default(),
            },
            Cmd::EndPass,
            Cmd::Present {
                texture: tex,
                hwnd,
                sync_interval: 0,
                flags: 0,
            },
        ]
    }

    /// The frame's dirty rect (header bytes 32..48).
    fn frame_dirty(frame: &TestFrame) -> [i32; 4] {
        let bytes = std::fs::read(frame.dir.join(format!("{:x}.frame", frame.root))).unwrap();
        std::array::from_fn(|i| {
            i32::from_le_bytes(bytes[32 + i * 4..36 + i * 4].try_into().unwrap())
        })
    }

    /// Present1 dirty rects (protocol 1.2 `PresentRegion`): once the frame holds our
    /// previous present at the same place, only the region is copied and published; the
    /// first present, and the first after another writer touched the frame, copy all.
    #[test]
    fn dirty_region_presents_copy_only_the_region() {
        vmmate_gpulock::gpu_test_guard!();
        use vmmate_gpucmd::{Any, Ext};
        const HWND: u64 = 0x5e5e_0510; // client origin (7, 3)
        let frame = TestFrame::new(HWND + 0x10, 32, 32);
        let present = |rgba: [f32; 4], region: [u32; 4]| -> Vec<Any<'static>> {
            let mut v: Vec<Any<'static>> = target(1, 8, 4).into_iter().map(Any::Core).collect();
            let mut frame_cmds = clear_and_present(1, HWND, rgba);
            let p = frame_cmds.pop().unwrap();
            v.extend(frame_cmds.into_iter().map(Any::Core));
            let [left, top, right, bottom] = region;
            v.push(Any::Ext(Ext::PresentRegion {
                left,
                top,
                right,
                bottom,
            }));
            v.push(Any::Core(p));
            v
        };
        let image = |frame: &TestFrame| -> Vec<[u8; 3]> {
            (0..4)
                .flat_map(|y| (0..8).map(move |x| (x, y)))
                .map(|(x, y)| frame.px(7 + x, 3 + y))
                .collect()
        };
        let (g, r, b) = ([0, 255, 0], [255, 0, 0], [0, 0, 255]);
        // First present: nothing of ours in the frame yet -> the whole image.
        assert_eq!(run(&present([0.0, 1.0, 0.0, 1.0], [0, 0, 1, 1])), 5);
        assert_eq!(image(&frame), vec![g; 32]);
        assert_eq!(frame_dirty(&frame), [7, 3, 15, 7]);
        // Same place, nobody else wrote: only the 2x2 region (2, 1)-(4, 3).
        assert_eq!(run(&present([1.0, 0.0, 0.0, 1.0], [2, 1, 4, 3])), 5);
        let want: Vec<_> = (0..4)
            .flat_map(|y| (0..8).map(move |x| (x, y)))
            .map(|(x, y)| {
                if (2..4).contains(&x) && (1..3).contains(&y) {
                    r
                } else {
                    g
                }
            })
            .collect();
        assert_eq!(image(&frame), want);
        assert_eq!(frame_dirty(&frame), [9, 4, 11, 6]);
        // Another writer touched the frame (one pixel outside the image): copy all again.
        crate::registry_blit(HWND + 0x10, 0, 0, 1, 1, &[9, 9, 9, 255], false);
        assert_eq!(run(&present([0.0, 0.0, 1.0, 1.0], [2, 1, 4, 3])), 5);
        assert_eq!(image(&frame), vec![b; 32]);
        assert_eq!(frame_dirty(&frame), [7, 3, 15, 7]);
        // And partial again after that.
        assert_eq!(run(&present([0.0, 1.0, 0.0, 1.0], [7, 3, 8, 4])), 5);
        let mut want = vec![b; 32];
        want[31] = g;
        assert_eq!(image(&frame), want);
        assert_eq!(frame_dirty(&frame), [14, 6, 15, 7]);
    }

    /// RGBA swap chains are copied as-is and swapped to BGRA in place by a compute pass:
    /// they land exactly like BGRA ones (still zero-copy).
    #[test]
    fn rgba_presents_are_swapped_on_the_gpu_with_the_same_result() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0210;
        let frame = TestFrame::new(HWND + 0x10, 32, 32);
        let mut cmds = target_fmt(1, 4, 2, 28).to_vec(); // R8G8B8A8_UNORM
        cmds.extend(clear_and_present(1, HWND, [0.0, 1.0, 0.0, 1.0]));
        assert_eq!(run(&cmds), 5);
        assert_eq!(frame.px(7, 3), [0, 255, 0]);
        assert_eq!(frame.px(10, 4), [0, 255, 0]);
        assert_eq!(frame.px(11, 3), [0, 0, 0]);
    }

    /// A client area partly off its root's surface: only the visible part is copied, at
    /// the right place (the GPU copy is clipped like the CPU blit).
    #[test]
    fn zero_copy_present_is_clipped_to_the_root_surface() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0810; // client origin (-2, -1)
        let frame = TestFrame::new(HWND + 0x10, 8, 8);
        let mut cmds = target(1, 4, 3).to_vec();
        cmds.extend(clear_and_present(1, HWND, [0.0, 0.0, 1.0, 1.0]));
        assert_eq!(run(&cmds), 5);
        for y in 0..8 {
            for x in 0..8 {
                let want = if x < 2 && y < 2 {
                    [0, 0, 255]
                } else {
                    [0, 0, 0]
                };
                assert_eq!(frame.px(x, y), want, "pixel {x},{y}");
            }
        }
        let s = crate::read(&frame.dir, frame.root).unwrap();
        assert!(s.gpu, "GPU content flag set");
    }

    /// A window that a child window covers in part (Chromium's browser window under its
    /// web view): its zero-copy present copies only its visible pieces, the child's pixels
    /// stay.
    #[test]
    fn zero_copy_present_skips_the_pixels_a_child_window_covers() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0710; // client origin (7, 3)
        let frame = TestFrame::new(HWND + 0x10, 16, 10);
        // the child's pixels at screen (9..11, 4..6), green
        crate::with_window_frame(HWND + 0x10, |f| {
            f.blit(9, 4, 2, 2, &[0, 255, 0, 0].repeat(4), false)
        });
        let vis = [7, 3, 13, 4, 7, 4, 9, 6, 11, 4, 13, 6, 7, 6, 13, 7];
        // SAFETY: 4 rectangles of 4 values.
        unsafe { crate::vmm_frame_set_clip(HWND, vis.as_ptr(), 4) };
        let mut cmds = target(1, 6, 4).to_vec();
        cmds.extend(clear_and_present(1, HWND, [1.0, 0.0, 0.0, 1.0]));
        assert_eq!(run(&cmds), 5);
        // SAFETY: a negative count reads nothing.
        unsafe { crate::vmm_frame_set_clip(HWND, std::ptr::null(), -1) };
        for y in 0..10 {
            for x in 0..16 {
                let want = if (9..11).contains(&x) && (4..6).contains(&y) {
                    [0, 255, 0]
                } else if (7..13).contains(&x) && (3..7).contains(&y) {
                    [255, 0, 0]
                } else {
                    [0, 0, 0]
                };
                assert_eq!(frame.px(x, y), want, "pixel {x},{y}");
            }
        }
    }

    /// The frame's pages outlive a window destroyed while its present is in flight (the
    /// GPU copy holds the mapping), and a present into a window with no frame is dropped.
    #[test]
    fn destroying_the_frame_during_a_present_is_safe() {
        vmmate_gpulock::gpu_test_guard!();
        const HWND: u64 = 0x5e5e_0310;
        let frame = TestFrame::new(HWND + 0x10, 64, 64);
        let mut ring = OwnedRing::new(1 << 16).unwrap();
        // SAFETY: the ring outlives both ends (detached below before it is dropped).
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; no heap.
        let h = unsafe {
            vmm_gpu_attach(
                ring.as_mut_ptr().cast(),
                ring.len() as u64,
                std::ptr::null_mut(),
                0,
                Some(place),
            )
        };
        assert_ne!(h, 0);
        for c in target(1, 48, 48)
            .iter()
            .chain(&clear_and_present(1, HWND, [1.0, 0.0, 0.0, 1.0]))
        {
            p.try_push(c).unwrap();
        }
        p.commit();
        vmm_gpu_kick(h);
        drop(frame); // window gone (frame unregistered, file removed) while in flight
        for c in clear_and_present(1, HWND, [0.0, 1.0, 0.0, 1.0]) {
            p.try_push(&c).unwrap(); // no frame any more: skipped
        }
        p.commit();
        vmm_gpu_kick(h);
        vmm_gpu_detach(h);
    }

    /// Readers never see a torn frame: while presents of alternating colours are copied
    /// by the GPU and another writer keeps taking the seqlock (a GDI flush elsewhere in
    /// the window), every consistent snapshot shows the presented area in one colour.
    #[test]
    fn readers_never_see_a_torn_present() {
        vmmate_gpulock::gpu_test_guard!();
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        const HWND: u64 = 0x5e5e_0410;
        const W: u32 = 256;
        let frame = TestFrame::new(HWND + 0x10, 300, 280);
        let (dir, root) = (frame.dir.clone(), frame.root);
        let stop = Arc::new(AtomicBool::new(false));
        // The reader and writer loop until `stop`: set on every way out of the test (a
        // panic or a failed assertion included), not only after detach.
        let _stop_guard = crate::testguard::StopOnDrop(stop.clone());
        let checked = Arc::new(AtomicU32::new(0));
        let reader = {
            let (stop, checked, dir) = (stop.clone(), checked.clone(), dir.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok(s) = crate::read(&dir, root) else {
                        continue;
                    };
                    let px = |x: usize, y: usize| {
                        let i = (y * s.width as usize + x) * 3;
                        [s.rgb[i], s.rgb[i + 1], s.rgb[i + 2]]
                    };
                    let first = px(7, 3);
                    for y in (3..3 + W as usize).step_by(5) {
                        for x in (7..7 + W as usize).step_by(7) {
                            assert_eq!(px(x, y), first, "torn at {x},{y} (seq {})", s.seq);
                        }
                    }
                    checked.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let writer = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    crate::with_window_frame(root, |f| f.damage([280, 270, 290, 275]));
                    std::thread::yield_now();
                }
            })
        };
        let mut ring = OwnedRing::new(1 << 18).unwrap();
        // SAFETY: the ring outlives both ends (detached below before it is dropped).
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; no heap.
        let h = unsafe {
            vmm_gpu_attach(
                ring.as_mut_ptr().cast(),
                ring.len() as u64,
                std::ptr::null_mut(),
                0,
                Some(place),
            )
        };
        for c in target(1, W, W) {
            p.try_push(&c).unwrap();
        }
        for i in 0..200 {
            let c = if i % 2 == 0 {
                [1.0, 0.0, 0.0, 1.0]
            } else {
                [0.0, 0.0, 1.0, 1.0]
            };
            for c in clear_and_present(1, HWND, c) {
                p.try_push(&c).unwrap();
            }
            p.commit();
            vmm_gpu_kick(h);
        }
        vmm_gpu_detach(h);
        stop.store(true, Ordering::Relaxed);
        reader.join().expect("no torn frame");
        writer.join().unwrap();
        assert!(checked.load(Ordering::Relaxed) > 0, "the reader saw frames");
        assert_eq!(
            frame.px(7, 3),
            [0, 0, 255],
            "the last present (blue) is shown"
        );
    }
}

#[cfg(test)]
mod fc1_tests {
    use super::*;

    #[test]
    fn the_kick_line_splits_the_drain_per_second() {
        let k = Kick {
            cpu_ns: 1_000_000_000,
            first_use_us: 500_000,
            metal: vmmate_metal::timing::Totals {
                create_ns: 200_000_000,
                creates: 10,
                compile_ns: 600_000_000,
                compiles: 4,
                build_wait_ns: 100_000_000,
                build_waits: 2,
                wait_ns: 300_000_000,
                waits: 6,
            },
        };
        assert_eq!(
            kick_line(
                7,
                2.0,
                4,
                1_900_000_000,
                &k,
                (3, 9),
                (2, 40),
                [10, 16_000, 2, 1, 4, 2, 4, 6, 8],
                [3, 2, 3 << 20, 4, 5, 6]
            ),
            "winemagic gpu 7 kick 2.0s: presents 2.0/s; drain 950.0ms/s cpu 500.0ms/s; compile 300.0ms/s (2.0/s) build_wait 50.0ms/s (1.0/s) gpu_wait 150.0ms/s (3.0/s) create 100.0ms/s (5.0/s) rest 350.0ms/s; first_use 250.0ms/s; prewarm_queue 3 max 9; majflt 1.0/s nivcsw 20.0/s; restrides 5.0/s (8KB/s) hits 1.0/s arenas 0.5/s evictions 2.0/s; arenas_made 3 arenas_live 2 arena_kb 3072 arena_dropped 4 arena_cap_evictions 5 arena_conflicts 6; per_draw_off 1.0/s per_draw_stride0 2.0/s per_draw_no_range 3.0/s per_draw_window 4.0/s"
        );
    }

    #[test]
    fn the_rest_never_wraps() {
        let k = Kick {
            metal: vmmate_metal::timing::Totals {
                wait_ns: 5_000_000_000,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            kick_line(1, 1.0, 0, 1_000_000, &k, (0, 0), (0, 0), [0; 9], [0; 6])
                .contains("rest 0.0ms/s")
        );
    }

    #[test]
    fn thread_cpu_time_moves_with_work_not_sleep() {
        let c0 = thread_cpu_ns();
        let give_up = Instant::now() + Duration::from_secs(20);
        let mut x = 0u64;
        while thread_cpu_ns() - c0 < 10_000_000 && Instant::now() < give_up {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let c1 = thread_cpu_ns();
        std::thread::sleep(Duration::from_millis(30));
        let c2 = thread_cpu_ns();
        assert!(c1 - c0 >= 10_000_000, "spin {}", c1 - c0);
        assert!(c2 - c1 < 10_000_000, "sleep {}", c2 - c1);
    }

    #[test]
    fn kicks_add_and_subtract() {
        let a = Kick {
            cpu_ns: 5,
            first_use_us: 3,
            ..Default::default()
        };
        assert_eq!(a.plus(a).since(a), a);
        assert_eq!(Kick::default().since(a), Kick::default());
    }
}

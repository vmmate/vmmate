//! Frame-time benchmark (printed, not gated) and the allocation gate: steady-state frames
//! allocate the same (small) number of times whatever their draw count, i.e. nothing per
//! draw. Real timings need release mode:
//!   cargo test --release -p vmmate-gpu --test bench -- --nocapture
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, List};

/// Counts this thread's Rust heap allocations (Objective-C allocations are not seen).
struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator; the counter is a const-initialised
// thread-local Cell (no allocation, no reentrancy).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: forwarded caller contract.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: forwarded caller contract.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: forwarded caller contract.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs() -> u64 {
    ALLOCS.with(|c| c.get())
}

const BIG_RT: u32 = 60;
const BIG_RTV: u32 = 61;
const W: u32 = 1280;
const H: u32 = 720;

static BIG_COLORS: [ColorAttachment; 1] = [ColorAttachment {
    rtv: BIG_RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 0.0, 1.0],
}];
static BIG_LOAD: [ColorAttachment; 1] = [ColorAttachment {
    rtv: BIG_RTV,
    load: LoadAction::Load,
    clear: [0.0; 4],
}];
static BIG_VIEWPORT: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: W as f32,
    height: H as f32,
    min_depth: 0.0,
    max_depth: 1.0,
}];

fn bench_scene() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: BIG_RT,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, W, H),
            row_pitch: 0,
            init: vmmate_gpucmd::Data::None,
        },
        Cmd::CreateView {
            id: BIG_RTV,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(BIG_RT),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// Pushes one frame of `draws` draws (each with its own inline pixel constants) ending
/// in Present (readback) or a Fence. Returns the producer-side push time.
fn push_frame(rig: &mut Rig, draws: u32, present: bool, consts: &[[u8; 16]]) -> Duration {
    push_frame_region(rig, draws, present, consts, None)
}

/// [`push_frame`] whose Present carries a `PresentRegion` (left, top, right, bottom).
fn push_frame_region(
    rig: &mut Rig,
    draws: u32,
    present: bool,
    consts: &[[u8; 16]],
    region: Option<[u32; 4]>,
) -> Duration {
    let t = Instant::now();
    let head = [
        Cmd::BeginPass {
            colors: List::Slice(&BIG_COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&BIG_VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
    ];
    // No draws: no pass either (the Present re-shows the texture as it is).
    let head = if draws == 0 { &head[..0] } else { &head[..] };
    for c in head {
        rig.p.try_push(c).unwrap();
    }
    for i in 0..draws as usize {
        rig.p
            .try_push(&Cmd::SetConstantBytes {
                stage: ShaderStage::Pixel,
                slot: 0,
                bytes: &consts[i % consts.len()],
            })
            .unwrap();
        rig.p
            .try_push(&Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            })
            .unwrap();
    }
    if draws > 0 {
        rig.p.try_push(&Cmd::EndPass).unwrap();
    }
    if let (true, Some([left, top, right, bottom])) = (present, region) {
        rig.p
            .try_push(&vmmate_gpucmd::Ext::PresentRegion {
                left,
                top,
                right,
                bottom,
            })
            .unwrap();
    }
    let last = if present {
        Cmd::Present {
            texture: BIG_RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        }
    } else {
        Cmd::Fence { value: 1 }
    };
    rig.p.try_push(&last).unwrap();
    rig.p.commit();
    t.elapsed()
}

/// Drains one frame; returns (drain wall time, frames presented).
fn drain(rig: &mut Rig) -> (Duration, u32) {
    let mut presented = 0;
    let t = Instant::now();
    rig.exec
        .drain(&mut rig.c, &rig.heap, &mut |f| {
            assert_eq!((f.width, f.height), (W, H));
            presented += 1;
        })
        .unwrap();
    (t.elapsed(), presented)
}

fn consts() -> Vec<[u8; 16]> {
    (0..64)
        .map(|i| {
            let v = floats(&[i as f32 / 64.0, 0.1, 0.2, 0.0]);
            v.try_into().unwrap()
        })
        .collect()
}

#[test]
fn steady_state_frames_do_not_allocate_per_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = bench_scene();
    let consts = consts();
    let mut per_frame = Vec::new();
    // Recordings (parallel encoding) grow to the largest frame once, then are reused.
    let warm = [10, 10, 10, 100, 1000, 100];
    for draws in warm.into_iter().chain([100, 1000].repeat(5)) {
        let before = allocs();
        push_frame(&mut rig, draws, true, &consts);
        drain(&mut rig);
        per_frame.push((draws, allocs() - before));
    }
    assert_eq!(rig.take_errors(), vec![]);
    eprintln!("Rust heap allocations per frame (draws, allocs): {per_frame:?}");
    // The median: a frame makes a new end event (one more) when the GPU's thread hasn't handed
    // one back yet, which happens now and then on a busy Mac.
    let median = |draws| {
        let mut n: Vec<u64> = per_frame[warm.len()..]
            .iter()
            .filter(|f| f.0 == draws)
            .map(|f| f.1)
            .collect();
        n.sort_unstable();
        n[n.len() / 2]
    };
    let steady = median(1000);
    assert_eq!(
        median(100),
        steady,
        "allocation count depends on the draw count: {per_frame:?}"
    );
    // 3 for reading the commands, 1 for the render pass and 13 for the frame's one commit, whose
    // end is followed on the CPU (vmmate_metal::hold): the buffer's track, failed flag and mutex
    // (3), the part's state and mutex (2), the lists of parts, sent parts, signals and hand-over
    // actions (4), and the closures of the fence signal, its hand-over, the commit and the end
    // watch (4).
    assert!(steady <= 17, "{per_frame:?}");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

#[test]
fn bench_frame_time() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = bench_scene();
    let consts = consts();
    for _ in 0..5 {
        push_frame(&mut rig, 1000, true, &consts);
        drain(&mut rig);
    }
    for (draws, present) in [(1000, false), (100, true), (1000, true), (10000, false)] {
        const FRAMES: u32 = 30;
        // Start each phase with an idle GPU: fence frames do not wait, so their GPU work
        // would otherwise be billed to the next phase. The fence phase is then timed
        // including its final GPU drain.
        rig.exec.wait_idle(&rig.c);
        let (mut push, mut total, mut n) = (Duration::ZERO, Duration::ZERO, 0);
        for _ in 0..FRAMES {
            push += push_frame(&mut rig, draws, present, &consts);
            let (d, p) = drain(&mut rig);
            total += d;
            n += p;
        }
        assert_eq!(n, if present { FRAMES } else { 0 });
        // Fence frames return before the GPU finishes: time the remaining GPU work too.
        let t = Instant::now();
        rig.exec.wait_idle(&rig.c);
        let tail = t.elapsed();
        assert_eq!(rig.exec.pending_fences(), 0);
        let per = |d: Duration| ms(d) / f64::from(FRAMES);
        eprintln!(
            "{draws:>5} draws/frame, end={}: frame {:.3} ms ({}), {:.3} ms incl. GPU \
             completion, {:.0} ns/draw executor, producer push {:.3} ms",
            if present { "Present" } else { "Fence" },
            per(total),
            if present {
                "drain incl. GPU wait + 1280x720 readback"
            } else {
                "drain, fence async"
            },
            per(total + tail),
            total.as_nanos() as f64 / f64::from(FRAMES * draws),
            per(push),
        );
    }
    let s = rig.stats();
    assert_eq!(s.errors, 0);
    assert_eq!(s.pipelines_built, 1);
    // The 8-bit target keeps lossless compression (no format views asked for).
    assert_eq!(s.texture_upgrades, 0);
    eprintln!("{s:?}");
}

/// Process CPU time (user + system, all threads: app, presenter, Metal's own).
fn cpu_time() -> Duration {
    // SAFETY: getrusage fills the zeroed struct we pass.
    let ru = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut ru);
        ru
    };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// A window frame stand-in: page-aligned memory with a 1920-pixel row pitch (the
/// presented 1280x720 image lands at (64, 32), like a client area inside a root frame).
struct FrameMem {
    ptr: *mut u8,
    len: usize,
    zero_copy: bool,
    /// Copy only `PresentInfo::dirty` (what winemagic does once the frame holds the
    /// previous Present).
    dirty_only: bool,
    /// CPU path: time spent copying rows into the frame (the old sink's work).
    copy: Duration,
}

// SAFETY: plain memory owned by the test; the GPU writes it only between publish
// begin/end, the CPU path only from the draining thread.
unsafe impl Send for FrameMem {}
// SAFETY: as above.
unsafe impl Sync for FrameMem {}

const FRAME_STRIDE: usize = 1920 * 4;
const FRAME_ROWS: usize = 1080;
const FRAME_AT: usize = 32 * FRAME_STRIDE + 64 * 4;

struct Keep(*mut u8, usize);
// SAFETY: owns the allocation; only freed on drop.
unsafe impl Send for Keep {}
// SAFETY: as above.
unsafe impl Sync for Keep {}
impl Drop for Keep {
    fn drop(&mut self) {
        // SAFETY: allocated by `FrameSink::new` with this layout.
        unsafe { System.dealloc(self.0, Layout::from_size_align(self.1, 16384).unwrap()) };
    }
}

struct NoPublish;
impl vmmate_gpu::Publish for NoPublish {
    fn begin(&mut self) {}
    fn end(self: Box<Self>, _ok: bool) {}
}

struct FrameSink {
    mem: FrameMem,
    keep: std::sync::Arc<Keep>,
}

impl vmmate_gpu::Sink for FrameSink {
    fn present(&mut self, f: &vmmate_gpu::Frame<'_>) {
        let t = Instant::now();
        let row = f.width as usize * 4;
        for y in 0..f.height as usize {
            let src = &f.pixels[y * row..][..row];
            // SAFETY: rows of the 1280x720 image fit the 1920x1080 frame at FRAME_AT.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr(),
                    self.mem.ptr.add(FRAME_AT + y * FRAME_STRIDE),
                    row,
                )
            };
        }
        self.mem.copy += t.elapsed();
    }

    fn target(&mut self, p: &vmmate_gpu::PresentInfo) -> vmmate_gpu::Target {
        if !self.mem.zero_copy {
            return vmmate_gpu::Target::Cpu;
        }
        let src = match p.dirty {
            Some(d) if self.mem.dirty_only => d,
            _ => (0, 0, p.width, p.height),
        };
        let at = FRAME_AT + src.1 as usize * FRAME_STRIDE + src.0 as usize * 4;
        // SAFETY: 16 KiB-aligned allocation of a 16 KiB multiple, kept by `Keep`.
        vmmate_gpu::Target::Gpu(unsafe {
            vmmate_gpu::GpuTarget::new(
                self.mem.ptr,
                self.mem.len,
                self.keep.clone(),
                at,
                FRAME_STRIDE,
                src,
                Box::new(NoPublish),
            )
        })
    }
}

impl FrameSink {
    fn new(zero_copy: bool) -> FrameSink {
        let len = (FRAME_STRIDE * FRAME_ROWS).next_multiple_of(16384);
        // SAFETY: non-zero size, valid alignment.
        let ptr = unsafe { System.alloc_zeroed(Layout::from_size_align(len, 16384).unwrap()) };
        assert!(!ptr.is_null());
        let m = FrameMem {
            ptr,
            len,
            zero_copy,
            dirty_only: false,
            copy: Duration::ZERO,
        };
        FrameSink {
            mem: m,
            keep: std::sync::Arc::new(Keep(ptr, len)),
        }
    }
}

/// A 60 fps Present loop (10 draws, 1280x720 BGRA into a 1920x1080 frame), old path
/// (GPU wait + readback + CPU copy) vs zero-copy (GPU copy into the frame, published by
/// the presenter thread). Prints process CPU % and per-Present costs.
///   cargo test --release -p vmmate-gpu --test bench bench_present_paths -- --nocapture
#[test]
fn bench_present_paths() {
    vmmate_gpulock::gpu_test_guard!();
    const FRAMES: u32 = 90;
    let period = Duration::from_nanos(16_666_667);
    let consts = consts();
    for zero_copy in [false, true, false, true] {
        let mut rig = bench_scene();
        let mut sink = FrameSink::new(zero_copy);
        for _ in 0..5 {
            push_frame(&mut rig, 10, true, &consts);
            rig.p.commit();
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .unwrap();
        }
        rig.exec.wait_idle(&rig.c);
        sink.mem.copy = Duration::ZERO;
        let (c0, t0) = (cpu_time(), Instant::now());
        let mut drain = Duration::ZERO;
        for i in 0..FRAMES {
            push_frame(&mut rig, 10, true, &consts);
            let t = Instant::now();
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .unwrap();
            drain += t.elapsed();
            let next = t0 + period * (i + 1);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        rig.exec.wait_idle(&rig.c);
        let (cpu, wall) = (cpu_time() - c0, t0.elapsed());
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        assert_eq!(s.zero_copy_presents > 0, zero_copy);
        let per = |d: Duration| d.as_secs_f64() * 1e3 / f64::from(FRAMES);
        eprintln!(
            "{:>9}: process CPU {:.1}% at 60 fps ({:.3} ms CPU per frame); Present drain \
             (app thread blocked) {:.3} ms/frame, of which CPU copy into the frame {:.3} ms",
            if zero_copy { "zero-copy" } else { "readback" },
            100.0 * cpu.as_secs_f64() / wall.as_secs_f64(),
            per(cpu),
            per(drain),
            per(sink.mem.copy),
        );
    }
    // The old path's readback alone: getBytes from the shared 1280x720 BGRA render
    // target (de-tiling on the CPU), GPU idle.
    use vmmate_metal::{
        ColorTarget, Device, Layers, Load, PixelFormat, RenderPass, StorageMode, TextureDesc,
        TextureType, TextureUsage,
    };
    let dev = Device::system_default().unwrap();
    let queue = dev.new_queue().unwrap();
    let tex = dev
        .new_texture(&TextureDesc {
            ty: TextureType::D2,
            format: PixelFormat::Bgra8Unorm,
            width: W,
            height: H,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            storage: StorageMode::Shared,
            cpu_optimized: false,
        })
        .unwrap();
    let mut out = vec![0u8; (W * H * 4) as usize];
    let (mut wait, mut read) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..30 {
        let mut cb = queue.command_buffer();
        cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &tex,
            load: Load::Clear([0.2, 0.4, 0.6, 1.0]),
            layers: Layers::SINGLE,
        })]));
        let t = Instant::now();
        cb.commit();
        cb.wait().unwrap();
        wait += t.elapsed();
        let t = Instant::now();
        tex.read((0, 0, W, H), &mut out, W as usize * 4).unwrap();
        read += t.elapsed();
    }
    eprintln!(
        "readback path parts: commit + wait for a clear {:.3} ms, getBytes 1280x720 {:.3} ms",
        wait.as_secs_f64() * 1e3 / 30.0,
        read.as_secs_f64() * 1e3 / 30.0
    );
}

/// Dirty-region Presents (Present1 dirty rects, protocol 1.2): a caret-sized change in a
/// 1280x720 swap chain presented zero-copy at 60 fps, whole image vs only the 2x18 region,
/// with no rendering in between (so the Present's own cost shows). Prints process CPU %,
/// the latency per Present (drain -> published: gate wake-up + GPU copy) and the bytes
/// written into the frame.
///   cargo test --release -p vmmate-gpu --test bench bench_present_dirty -- --nocapture
#[test]
fn bench_present_dirty() {
    vmmate_gpulock::gpu_test_guard!();
    const FRAMES: u32 = 120;
    let period = Duration::from_nanos(16_666_667);
    let consts = consts();
    let caret = [600, 300, 602, 318];
    for dirty in [false, true, false, true] {
        let mut rig = bench_scene();
        let mut sink = FrameSink::new(true);
        sink.mem.dirty_only = dirty;
        for _ in 0..5 {
            push_frame_region(&mut rig, 0, true, &consts, Some(caret));
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .unwrap();
        }
        rig.exec.wait_idle(&rig.c);
        let px0 = rig.stats().zero_copy_pixels;
        let (c0, t0) = (cpu_time(), Instant::now());
        let mut latency = Duration::ZERO;
        for i in 0..FRAMES {
            push_frame_region(&mut rig, 0, true, &consts, Some(caret));
            let done = rig.exec.zero_copy_completed();
            let t = Instant::now();
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .unwrap();
            // Published: the presenter thread saw the GPU copy complete (polled at 50 us).
            while rig.exec.zero_copy_completed() <= done {
                std::thread::sleep(Duration::from_micros(50));
            }
            latency += t.elapsed();
            let next = t0 + period * (i + 1);
            if let Some(d) = next.checked_duration_since(Instant::now()) {
                std::thread::sleep(d);
            }
        }
        rig.exec.wait_idle(&rig.c);
        let (cpu, wall) = (cpu_time() - c0, t0.elapsed());
        assert_eq!(rig.take_errors(), vec![]);
        let px = rig.stats().zero_copy_pixels - px0;
        assert_eq!(
            px,
            u64::from(FRAMES) * if dirty { 2 * 18 } else { u64::from(W * H) }
        );
        eprintln!(
            "{:>11}: process CPU {:.1}% at 60 fps; drain -> published {:.3} ms/Present; \
             {:.1} KiB written per Present",
            if dirty { "dirty 2x18" } else { "full" },
            100.0 * cpu.as_secs_f64() / wall.as_secs_f64(),
            latency.as_secs_f64() * 1e3 / f64::from(FRAMES),
            px as f64 * 4.0 / 1024.0 / f64::from(FRAMES),
        );
    }
}

/// What a Metal command buffer costs the CPU per frame (process CPU incl. Metal's own
/// submission and completion threads), at 30 frames per second like OBS's preview: one
/// buffer, one buffer that also signals a shared event (every executor commit does), two
/// such buffers (a Flush and a Present per frame). Printed, not gated.
///   cargo test --release --target x86_64-apple-darwin -p vmmate-gpu --test bench bench_commit_costs -- --nocapture
#[test]
fn bench_commit_costs() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_metal::{
        ColorTarget, Device, Layers, Load, PixelFormat, RenderPass, StorageMode, TextureDesc,
        TextureType, TextureUsage,
    };
    const FRAMES: u32 = 120;
    let period = Duration::from_nanos(33_333_333);
    let dev = Device::system_default().unwrap();
    let queue = dev.new_queue().unwrap();
    let event = dev.new_shared_event().unwrap();
    let tex = dev
        .new_texture(&TextureDesc {
            ty: TextureType::D2,
            format: PixelFormat::Bgra8Unorm,
            width: 64,
            height: 64,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage: TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
            storage: StorageMode::Private,
            cpu_optimized: false,
        })
        .unwrap();
    let mut serial = 0u64;
    for round in 0..2 {
        for (name, buffers, signal) in [
            ("1 buffer", 1, false),
            ("1 buffer + signal", 1, true),
            ("2 buffers + signal", 2, true),
        ] {
            let (c0, t0) = (cpu_time(), Instant::now());
            let mut last = None;
            for i in 0..FRAMES {
                for _ in 0..buffers {
                    let mut cb = queue.command_buffer();
                    cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
                        texture: &tex,
                        load: Load::Clear([0.0, 0.0, 0.0, 1.0]),
                        layers: Layers::SINGLE,
                    })]));
                    if signal {
                        serial += 1;
                        cb.encode_signal(&event, serial);
                    }
                    cb.commit();
                    last = Some(cb);
                }
                let next = t0 + period * (i + 1);
                if let Some(d) = next.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
            }
            if let Some(cb) = last {
                cb.wait().unwrap();
            }
            let (cpu, wall) = (cpu_time() - c0, t0.elapsed());
            eprintln!(
                "round {round} {name:>20}: process CPU {:.2}% at 30 fps ({:.0} us per frame)",
                100.0 * cpu.as_secs_f64() / wall.as_secs_f64(),
                cpu.as_secs_f64() * 1e6 / f64::from(FRAMES),
            );
        }
    }
}

/// One frame shaped like FFXIV's (~7 commands per draw,
/// a Map(DISCARD) per draw, textures and samplers changing per draw, a shader change every 16
/// draws, indexed draws into one big index buffer), for profiling the executor's per-draw cost.
/// Printed, not gated. `VMMATE_BENCH_CHURN_SECS=<n>` keeps it running for `sample`.
/// `VMMATE_BENCH_CHURN_RING=1`: FFXIV's measured shape instead (18 region switches a frame for
/// 2278 maps: NO_OVERWRITE into one 64 KiB constant buffer bound at an offset per draw, the index
/// buffer in producer memory); `VMMATE_BENCH_CHURN_PASSES=<n>`: the draws split over n passes.
#[test]
fn bench_draw_churn() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::Ext;
    use vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN;
    const IB: u32 = 100;
    const VB2: u32 = 101;
    const TEX: u32 = 110;
    const SRV: u32 = 120;
    const SMP: u32 = 130;
    const PS2: u32 = 140;
    const DYN_CB: u32 = 150;
    const TEXTURES: u32 = 8;
    const REGIONS: usize = 16;
    const INDICES: u32 = 60_000;
    const PER_DRAW: u32 = 300;
    const DRAWS: u32 = 1900;
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    let ring = env("VMMATE_BENCH_CHURN_RING") == Some(1);
    let passes = env("VMMATE_BENCH_CHURN_PASSES").unwrap_or(1).clamp(1, 256);
    const CB_BYTES: u32 = 65536;
    let mut rig = bench_scene();
    // a tiny triangle in the corner, repeated: rasterising costs the GPU next to nothing
    let verts: Vec<u8> = (0..4096)
        .flat_map(|k| {
            let (x, y) = [(-1.0, -1.0), (-0.999, -0.99), (-0.99, -1.0)][k % 3];
            floats(&[x, y, 0.4, 0.2, 0.5, 1.0])
        })
        .collect();
    let indices: Vec<u8> = (0..INDICES)
        .flat_map(|i| ((i * 7 % 4093) as u16).to_le_bytes())
        .collect();
    let mut setup = vec![
        Cmd::CreateBuffer {
            id: IB,
            desc: BufferDesc {
                size: indices.len() as u32,
                bind_flags: 2,
                ..Default::default()
            },
            init: vmmate_gpucmd::Data::Inline(&indices),
        },
        Cmd::CreateBuffer {
            id: VB2,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: vmmate_gpucmd::Data::Inline(&verts),
        },
        Cmd::CreateBuffer {
            id: DYN_CB,
            desc: BufferDesc {
                size: if ring { CB_BYTES } else { 256 },
                bind_flags: 4,
                usage: 2,
                cpu_access: 0x10000,
                ..Default::default()
            },
            init: vmmate_gpucmd::Data::None,
        },
    ];
    for t in 0..TEXTURES {
        setup.push(Cmd::CreateTexture2D {
            id: TEX + t,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 64, 64),
            row_pitch: 0,
            init: vmmate_gpucmd::Data::None,
        });
        setup.push(Cmd::CreateView {
            id: SRV + t,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(TEX + t),
        });
    }
    for (i, address) in [1, 3].into_iter().enumerate() {
        setup.push(Cmd::CreateSampler {
            id: SMP + i as u32,
            desc: sampler_desc(0x15, address),
        });
    }
    let ps2 = sampling_pixel_shader();
    setup.push(Cmd::CreateShader {
        id: PS2,
        stage: ShaderStage::Pixel,
        dxbc: vmmate_gpucmd::Data::Inline(&ps2),
    });
    rig.exec_cmds(&setup);
    assert_eq!(rig.take_errors(), vec![]);
    // the dynamic constant buffer's producer regions (Map(DISCARD) cycles through them)
    let align = (BUFFER_MEMORY_ALIGN as usize).max(CB_BYTES as usize);
    let ib_bytes = indices.len().next_multiple_of(align);
    let layout = std::alloc::Layout::from_size_align(align * REGIONS + ib_bytes, align).unwrap();
    // SAFETY: nonzero size; freed below with the same layout.
    let mem = unsafe { std::alloc::alloc_zeroed(layout) };
    assert!(!mem.is_null());
    for r in 0..REGIONS {
        let v = floats(&[0.5 + r as f32 / 64.0, 1.0, 1.0, 1.0]);
        // SAFETY: inside region r of the allocation.
        unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), mem.add(r * align), v.len()) };
    }
    // SAFETY: the index region follows the constant buffer's regions in the allocation.
    let ib_mem = unsafe { mem.add(align * REGIONS) };
    if ring {
        // SAFETY: ib_bytes >= indices.len() bytes at ib_mem.
        unsafe { std::ptr::copy_nonoverlapping(indices.as_ptr(), ib_mem, indices.len()) };
        rig.exec_cmds(&[Ext::BufferMemory {
            buffer: IB,
            addr: ib_mem as u64,
            len: ib_bytes as u64,
        }]);
        assert_eq!(rig.take_errors(), vec![]);
    }
    let consts = consts();
    let states = [state(), PipelineState { ps: PS2, ..state() }];
    let vbs = [VertexBuffer {
        buffer: VB2,
        stride: 24,
        offset: 0,
    }];
    let frame = |rig: &mut Rig| {
        for c in [
            Cmd::BeginPass {
                colors: List::Slice(&BIG_COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&BIG_VIEWPORT),
            },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            },
            Cmd::SetIndexBuffer {
                buffer: IB,
                format: 57, // DXGI_FORMAT_R16_UINT
                offset: 0,
            },
        ] {
            rig.p.try_push(&c).unwrap();
        }
        for i in 0..DRAWS {
            if i > 0 && i % DRAWS.div_ceil(passes) == 0 {
                // (the wire protocol's draw bindings do not outlive a pass)
                for c in [
                    Cmd::EndPass,
                    Cmd::BeginPass {
                        colors: List::Slice(&BIG_LOAD),
                        depth: DepthAttachment::default(),
                    },
                    Cmd::SetViewports {
                        viewports: List::Slice(&BIG_VIEWPORT),
                    },
                    Cmd::SetVertexBuffers {
                        start_slot: 0,
                        buffers: List::Slice(&vbs),
                    },
                    Cmd::SetIndexBuffer {
                        buffer: IB,
                        format: 57,
                        offset: 0,
                    },
                ] {
                    rig.p.try_push(&c).unwrap();
                }
            }
            let s = (i / 16 % 2) as usize;
            if i % 16 == 0 {
                rig.p.try_push(&Cmd::SetState { state: states[s] }).unwrap();
            }
            // ring: a region switch every 106 draws (FFXIV: 18 a frame), NO_OVERWRITE between
            let (switch, r) = match ring {
                true => (i % 106 == 0, (i / 106) as usize % REGIONS),
                false => (true, i as usize % REGIONS),
            };
            if switch {
                rig.p
                    .try_push(&Ext::BufferMemory {
                        buffer: DYN_CB,
                        // SAFETY: inside the allocation (r < REGIONS).
                        addr: unsafe { mem.add(r * align) } as u64,
                        len: align as u64,
                    })
                    .unwrap();
            }
            let (offset, size) = match ring {
                true => (i % (CB_BYTES / 256) * 256, 256),
                false => (0, 0),
            };
            rig.p
                .try_push(&Cmd::SetConstantBuffer {
                    stage: ShaderStage::Vertex,
                    slot: 0,
                    buffer: DYN_CB,
                    offset,
                    size,
                })
                .unwrap();
            if s == 0 {
                rig.p
                    .try_push(&Cmd::SetConstantBytes {
                        stage: ShaderStage::Pixel,
                        slot: 0,
                        bytes: &consts[i as usize % consts.len()],
                    })
                    .unwrap();
            }
            let views = [SRV + i % TEXTURES, SRV + (i + 3) % TEXTURES];
            rig.p
                .try_push(&Cmd::SetShaderResources {
                    stage: ShaderStage::Pixel,
                    start_slot: 0,
                    views: List::Slice(&views),
                })
                .unwrap();
            if i % 4 == 0 {
                let smp = [SMP + i / 4 % 2];
                rig.p
                    .try_push(&Cmd::SetSamplers {
                        stage: ShaderStage::Pixel,
                        start_slot: 0,
                        samplers: List::Slice(&smp),
                    })
                    .unwrap();
            }
            rig.p
                .try_push(&Cmd::DrawIndexed {
                    index_count: PER_DRAW,
                    instance_count: 1,
                    start_index: i * PER_DRAW % (INDICES - PER_DRAW),
                    base_vertex: 0,
                    start_instance: 0,
                })
                .unwrap();
        }
        rig.p.try_push(&Cmd::EndPass).unwrap();
        rig.p
            .try_push(&Cmd::Present {
                texture: BIG_RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            })
            .unwrap();
        rig.p.commit();
    };
    let thread_cpu = || {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: fills the timespec we pass.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    };
    for _ in 0..5 {
        frame(&mut rig);
        drain(&mut rig);
    }
    assert_eq!(rig.take_errors(), vec![]);
    let secs: u64 = std::env::var("VMMATE_BENCH_CHURN_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let start = Instant::now();
    let mut round = 0;
    loop {
        const FRAMES: u32 = 30;
        rig.exec.wait_idle(&rig.c);
        let (mut wall, mut cpu) = (Duration::ZERO, Duration::ZERO);
        for _ in 0..FRAMES {
            frame(&mut rig);
            let c0 = thread_cpu();
            let (d, n) = drain(&mut rig);
            cpu += thread_cpu() - c0;
            wall += d;
            assert_eq!(n, 1);
        }
        let per_draw = |d: Duration| d.as_nanos() as f64 / f64::from(FRAMES * DRAWS);
        eprintln!(
            "churn round {round}: {DRAWS} draws/frame, drain {:.2} ms/frame (incl. GPU wait + readback), \
             executor thread CPU {:.2} ms/frame = {:.0} ns/draw (wall {:.0} ns/draw)",
            ms(wall) / f64::from(FRAMES),
            ms(cpu) / f64::from(FRAMES),
            per_draw(cpu),
            per_draw(wall),
        );
        round += 1;
        if start.elapsed().as_secs() >= secs {
            break;
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    eprintln!("{:?}", rig.stats());
    rig.exec.wait_idle(&rig.c);
    drop(rig);
    // SAFETY: allocated above with this layout; the executor that wrapped it is gone.
    unsafe { std::alloc::dealloc(mem, layout) };
}

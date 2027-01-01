//! Zero-copy Present: the GPU copies the presented texture into sink memory (a no-copy
//! buffer), gated and published by the presenter thread; CPU fallback and Skip.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vmmate_gpu::{GpuTarget, MAX_QUEUED, PresentInfo, Publish, Sink, Target};
use vmmate_gpucmd::Cmd;

/// See tests/frame.rs: the canned scene's centre and clear colours as BGRA.
const CENTER: [u8; 4] = [51, 51, 153, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const PAGE: usize = 16384;

/// Page-aligned zeroed memory (what a frame file mapping looks like to Metal).
struct Mem {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: plain memory; the tests read it only after the presenter published it.
unsafe impl Send for Mem {}
// SAFETY: as above.
unsafe impl Sync for Mem {}

impl Mem {
    fn new(len: usize) -> Arc<Mem> {
        let len = len.next_multiple_of(PAGE);
        // SAFETY: non-zero size, valid alignment.
        let ptr = unsafe { alloc_zeroed(Layout::from_size_align(len, PAGE).unwrap()) };
        assert!(!ptr.is_null());
        Arc::new(Mem { ptr, len })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `len` bytes allocated in `new`; read after the GPU copy completed.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr, Layout::from_size_align(self.len, PAGE).unwrap()) };
    }
}

/// A frame-like destination: `stride`-byte rows; the image's pixel (0, 0) lands at
/// (`at.0`, `at.1`), clipped to `size`.
struct MemSink {
    mem: Arc<Mem>,
    stride: usize,
    size: (i32, i32),
    at: (i32, i32),
    /// "begin" / "end ok" / "end failed", and what the destination held at begin.
    log: Arc<Mutex<Vec<String>>>,
    cpu_frames: u32,
    infos: Vec<PresentInfo>,
    mode: Mode,
    /// The image drawn scaled to this size first (`GpuTarget::scaled`).
    scale: Option<(u32, u32)>,
    /// The image drawn into (x, y, w, h) of a canvas of this size (`GpuTarget::fitted`).
    fit: Option<Fit>,
    /// How long each publication holds the destination (a slow reader).
    delay: Duration,
}

/// A canvas size and the image's (x, y, w, h) in it.
type Fit = ((u32, u32), (u32, u32, u32, u32));

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Gpu,
    Cpu,
    Skip,
    /// A destination outside the memory (refused by the executor).
    Bad,
    /// Like Gpu, but copies only `PresentInfo::dirty` when there is one (what winemagic
    /// does once the frame holds the previous Present).
    DirtyOnly,
    /// Defers each Present 50 ms (the headless frame cap), then copies it like Gpu when
    /// asked again.
    Defer,
}

struct LogPublish {
    log: Arc<Mutex<Vec<String>>>,
    mem: Arc<Mem>,
    probe: usize,
    delay: Duration,
}

impl Publish for LogPublish {
    fn begin(&mut self) {
        std::thread::sleep(self.delay);
        let b = &self.mem.bytes()[self.probe..self.probe + 4];
        self.log.lock().unwrap().push(format!("begin {b:?}"));
    }
    fn end(self: Box<Self>, ok: bool) {
        let what = if ok { "end ok" } else { "end failed" };
        self.log.lock().unwrap().push(what.into());
    }
}

impl MemSink {
    fn new(stride: usize, rows: usize, at: (i32, i32)) -> MemSink {
        MemSink {
            mem: Mem::new(stride * rows),
            stride,
            size: ((stride / 4) as i32, rows as i32),
            at,
            log: Arc::default(),
            cpu_frames: 0,
            infos: Vec::new(),
            mode: Mode::Gpu,
            scale: None,
            fit: None,
            delay: Duration::ZERO,
        }
    }

    fn px(&self, x: usize, y: usize) -> [u8; 4] {
        self.mem.bytes()[y * self.stride + x * 4..][..4]
            .try_into()
            .unwrap()
    }
}

impl Sink for MemSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {
        self.cpu_frames += 1;
    }

    fn target(&mut self, p: &PresentInfo) -> Target {
        self.infos.push(*p);
        match self.mode {
            Mode::Cpu => return Target::Cpu,
            Mode::Skip => return Target::Skip,
            Mode::Defer if !p.deferred => {
                return Target::Defer(Instant::now() + Duration::from_millis(50));
            }
            _ => {}
        }
        let (ox, oy) = self.at;
        let (iw, ih) = self
            .fit
            .map(|(c, _)| c)
            .or(self.scale)
            .unwrap_or((p.width, p.height));
        let l = ox.clamp(0, self.size.0);
        let t = oy.clamp(0, self.size.1);
        let r = (ox + iw as i32).clamp(l, self.size.0);
        let b = (oy + ih as i32).clamp(t, self.size.1);
        if l == r || t == b {
            return Target::Skip;
        }
        let (mut l, mut t, mut r, mut b) = (l, t, r, b);
        if let (Mode::DirtyOnly, Some((dx, dy, dw, dh))) = (self.mode, p.dirty) {
            let (dl, dt) = (ox + dx as i32, oy + dy as i32);
            (l, t) = (l.max(dl), t.max(dt));
            (r, b) = (r.min(dl + dw as i32).max(l), b.min(dt + dh as i32).max(t));
            if l == r || t == b {
                return Target::Skip;
            }
        }
        let src = (
            (l - ox) as u32,
            (t - oy) as u32,
            (r - l) as u32,
            (b - t) as u32,
        );
        let mut offset = t as usize * self.stride + l as usize * 4;
        if self.mode == Mode::Bad {
            offset = self.mem.len - 4;
        }
        let publish = Box::new(LogPublish {
            log: self.log.clone(),
            mem: self.mem.clone(),
            probe: offset,
            delay: self.delay,
        });
        // SAFETY: `Mem` is page-aligned, a page multiple, and stays allocated while the
        // keep-alive (a clone of the Arc) lives.
        let target = unsafe {
            GpuTarget::new(
                self.mem.ptr,
                self.mem.len,
                self.mem.clone(),
                offset,
                self.stride,
                src,
                publish,
            )
        };
        Target::Gpu(match (self.fit, self.scale) {
            (Some((canvas, image)), _) => target.fitted(canvas, image),
            (None, Some((w, h))) => target.scaled(w, h),
            (None, None) => target,
        })
    }
}

/// Runs the queued commands with `sink`, then waits until `n` zero-copy Presents are
/// published.
fn run_with(rig: &mut Rig, sink: &mut MemSink, published: u64) {
    rig.p.commit();
    rig.exec
        .drain_with(&mut rig.c, &mut rig.heap, sink)
        .expect("no ring error");
    let end = Instant::now() + Duration::from_secs(5);
    while rig.exec.zero_copy_completed() < published {
        assert!(Instant::now() < end, "presents not published");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn zero_copy_present_lands_in_sink_memory_gated_and_published() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    // 64-pixel rows, image at (5, 3): the 16x16 frame covers x 5..21, y 3..19.
    let mut sink = MemSink::new(256, 32, (5, 3));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sink.cpu_frames, 0, "no readback");
    assert_eq!(
        sink.infos,
        vec![PresentInfo {
            hwnd: HWND,
            width: SIZE,
            height: SIZE,
            sync_interval: 1,
            zero_copy: true,
            dirty: None,
            compile_waits: 1,
            skipped_draws: 0,
            scaling: 0,
            deferred: false,
            shared: false,
        }]
    );
    // The GPU wrote nothing before the presenter took the lock.
    assert_eq!(
        *sink.log.lock().unwrap(),
        vec!["begin [0, 0, 0, 0]".to_string(), "end ok".to_string()]
    );
    assert_eq!(sink.px(5 + 8, 3 + 8), CENTER, "centre");
    for (x, y) in [(5, 3), (20, 3), (5, 18), (20, 18)] {
        assert_eq!(sink.px(x, y), BLUE, "corner {x},{y}");
    }
    for (x, y) in [(4, 3), (21, 3), (5, 2), (5, 19), (0, 0), (63, 31)] {
        assert_eq!(sink.px(x, y), [0; 4], "outside {x},{y}");
    }
    let s = rig.stats();
    assert_eq!((s.presents, s.zero_copy_presents, s.errors), (1, 1, 0));
}

/// Protocol 1.2: a `PresentRegion` before a Present reaches the sink as that Present's
/// dirty rectangle (clipped to the texture), for that Present only; a sink that honours it
/// copies just the region.
#[test]
fn present_region_reaches_the_sink_for_one_present() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::Ext;
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (5, 3));
    sink.mode = Mode::DirtyOnly;
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let region = |l, t, r, b| Ext::PresentRegion {
        left: l,
        top: t,
        right: r,
        bottom: b,
    };
    // Region (6, 7)-(10, 9): only those 4x2 pixels reach the memory.
    let mut cmds = frame_cmds(&cb);
    let present = cmds.pop().unwrap();
    rig.push(&cmds);
    rig.push(&[region(6, 7, 10, 9)]);
    rig.push(&[present]);
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sink.infos[0].dirty, Some((6, 7, 4, 2)));
    for y in 0..16 {
        for x in 0..16 {
            let inside = (6..10).contains(&x) && (7..9).contains(&y);
            // Every presented pixel is opaque (clear or triangle); untouched memory is 0.
            let alpha = sink.px(5 + x, 3 + y)[3];
            assert_eq!(alpha, if inside { 255 } else { 0 }, "pixel {x},{y}");
        }
    }
    assert_eq!(
        (rig.stats().zero_copy_pixels, rig.stats().region_presents),
        (8, 1)
    );
    // The next Present has no region: the whole texture.
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 2);
    assert_eq!(sink.infos[1].dirty, None);
    assert_eq!(sink.px(5 + 8, 3 + 8), CENTER);
    assert_eq!(
        (rig.stats().zero_copy_pixels, rig.stats().region_presents),
        (8 + 16 * 16, 1)
    );
    // Clipped to the texture; a region entirely outside it means "everything".
    rig.push(&cmds);
    rig.push(&[region(12, 14, 400, 300)]);
    rig.push(&[present]);
    rig.push(&cmds);
    rig.push(&[region(20, 0, 30, 4)]);
    rig.push(&[present]);
    run_with(&mut rig, &mut sink, 4);
    assert_eq!(sink.infos[2].dirty, Some((12, 14, 4, 2)));
    assert_eq!(sink.infos[3].dirty, None);
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn zero_copy_present_is_clipped_by_the_sink() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    // Image at (-8, -8) on a 12x10 surface: its bottom-right quarter shows at (0, 0).
    let mut sink = MemSink::new(48, 10, (-8, -8));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sink.px(0, 0), CENTER, "image pixel (8, 8)");
    assert_eq!(sink.px(7, 7), BLUE, "image pixel (15, 15)");
    assert_eq!(sink.px(8, 0), [0; 4], "right of the image");
    assert_eq!(sink.px(0, 8), [0; 4], "below the image");
}

/// An emulated display mode smaller than the screen: the 16x16 image is
/// drawn scaled to 40x24 (bilinear) and that image copied, clipped, into the memory; BGRA
/// and RGBA (swapped after the copy) alike.
#[test]
fn scaled_presents_cover_the_scaled_rectangle() {
    vmmate_gpulock::gpu_test_guard!();
    for format in [DXGI_B8G8R8A8_UNORM, DXGI_R8G8B8A8_UNORM] {
        let mut rig = scene(format);
        let mut sink = MemSink::new(64 * 4, 32, (4, 2));
        sink.scale = Some((40, 24));
        let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
        rig.push(&frame_cmds(&cb));
        run_with(&mut rig, &mut sink, 1);
        assert_eq!(rig.take_errors(), vec![], "format {format}");
        assert_eq!(sink.cpu_frames, 0);
        assert_eq!(sink.px(4 + 20, 2 + 12), CENTER, "centre, format {format}");
        for (x, y) in [(4, 2), (43, 2), (4, 25), (43, 25)] {
            assert_eq!(sink.px(x, y), BLUE, "corner {x},{y}, format {format}");
        }
        for (x, y) in [(3, 2), (44, 2), (4, 1), (4, 26)] {
            assert_eq!(sink.px(x, y), [0; 4], "outside {x},{y}, format {format}");
        }
        // clipped by the memory: the scaled image's right part is cut
        let mut rig = scene(format);
        let mut sink = MemSink::new(32 * 4, 32, (4, 2));
        sink.scale = Some((40, 24));
        rig.push(&frame_cmds(&cb));
        run_with(&mut rig, &mut sink, 1);
        assert_eq!(rig.take_errors(), vec![], "clipped, format {format}");
        assert_eq!(
            sink.px(4 + 20, 2 + 12),
            CENTER,
            "clipped centre, format {format}"
        );
        assert_eq!(sink.px(31, 2), BLUE, "clipped edge, format {format}");
    }
}

/// A Present fitted into a wider canvas (DXGI ASPECT_RATIO_STRETCH, a mode's pillarbox):
/// the bars are opaque black, the image keeps its colours (docs/designs/display-modes.md).
#[test]
fn fitted_presents_get_black_bars() {
    vmmate_gpulock::gpu_test_guard!();
    const BAR: [u8; 4] = [0, 0, 0, 255];
    for format in [DXGI_B8G8R8A8_UNORM, DXGI_R8G8B8A8_UNORM] {
        let mut rig = scene(format);
        // canvas 48x24 at (2, 1); the 16x16 image scaled 1.5x to 24x24 at x 12..36
        let mut sink = MemSink::new(64 * 4, 32, (2, 1));
        sink.fit = Some(((48, 24), (12, 0, 24, 24)));
        let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
        rig.push(&frame_cmds(&cb));
        run_with(&mut rig, &mut sink, 1);
        assert_eq!(rig.take_errors(), vec![], "format {format}");
        assert_eq!(sink.px(2 + 24, 1 + 12), CENTER, "centre, format {format}");
        for (x, y) in [(14, 1), (37, 1), (14, 24), (37, 24)] {
            assert_eq!(sink.px(x, y), BLUE, "image corner {x},{y}, format {format}");
        }
        for (x, y) in [(2, 1), (13, 12), (38, 12), (49, 24)] {
            assert_eq!(sink.px(x, y), BAR, "bar {x},{y}, format {format}");
        }
        for (x, y) in [(1, 1), (50, 1), (2, 0), (2, 25)] {
            assert_eq!(sink.px(x, y), [0; 4], "outside {x},{y}, format {format}");
        }
    }
}

/// An exact integer ratio uses nearest (the `auto` filter): every 2x2 block of the 2x Present
/// is its source pixel, read from a 1:1 Present of the same frame.
#[test]
fn integer_scaling_is_pixel_exact() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut one = MemSink::new(64 * 4, 40, (0, 0));
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut one, 1);
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut two = MemSink::new(64 * 4, 40, (0, 0));
    two.scale = Some((32, 32));
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut two, 1);
    assert_eq!(rig.take_errors(), vec![]);
    let mut edges = 0;
    for y in 0..16 {
        for x in 0..16 {
            let p = one.px(x, y);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                assert_eq!(two.px(2 * x + dx, 2 * y + dy), p, "{x},{y} +{dx},{dy}");
            }
            edges += usize::from(x > 0 && one.px(x - 1, y) != p);
        }
    }
    assert!(edges > 0, "the scene has edges (a blur would have shown)");
}

/// Shrinking (linear) and an image outside its canvas (refused, nothing published).
#[test]
fn shrunk_presents_and_bad_canvases() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(64 * 4, 32, (0, 0));
    sink.scale = Some((8, 8));
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(sink.px(0, 0), BLUE);
    assert_eq!(sink.px(8, 0), [0; 4], "only 8x8 written");
    for fit in [
        ((48, 24), (40, 0, 24, 24)), // past the canvas' right edge
        ((48, 24), (0, 0, 0, 24)),   // empty
        ((48, 24), (u32::MAX, 0, 2, 2)),
        ((20000, 24), (0, 0, 16, 16)),
    ] {
        let mut rig = scene(DXGI_B8G8R8A8_UNORM);
        let mut sink = MemSink::new(64 * 4, 32, (0, 0));
        sink.fit = Some(fit);
        rig.push(&frame_cmds(&cb));
        run_with(&mut rig, &mut sink, 0);
        let errors = rig.take_errors();
        assert_eq!(errors.len(), 1, "{fit:?}: {errors:?}");
        assert!(
            sink.log.lock().unwrap().is_empty(),
            "{fit:?}: never published"
        );
    }
}

#[test]
fn rgba_presents_are_swapped_to_bgra_on_the_gpu() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // Odd placement and pitch: the swap covers exactly the copied rectangle.
    let mut sink = MemSink::new(100 * 4, 24, (3, 2));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(sink.infos[0].zero_copy);
    assert_eq!(sink.cpu_frames, 0);
    assert_eq!(sink.px(3 + 8, 2 + 8), CENTER, "BGRA in the frame");
    assert_eq!(sink.px(3, 2), BLUE);
    assert_eq!(sink.px(18, 17), BLUE);
    for (x, y) in [(2, 2), (19, 2), (3, 1), (3, 18)] {
        assert_eq!(sink.px(x, y), [0; 4], "outside {x},{y}");
    }
    assert_eq!(rig.stats().zero_copy_presents, 1);
}

/// VMMATE_HEADLESS_FRAME_CAP: a deferred Present copies nothing until it is due; then
/// `present_deferred` shows it once, whole, as the same Present; a newer Present of the
/// window replaces a deferred one.
#[test]
fn deferred_presents_land_once_due_unless_replaced() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (5, 3));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    sink.mode = Mode::Defer;
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 0);
    let due = rig.exec.deferred_due().expect("deferred");
    rig.exec
        .present_deferred(due - Duration::from_millis(1), &mut sink);
    assert_eq!(rig.stats().zero_copy_presents, 0, "not due yet");
    rig.exec.present_deferred(due, &mut sink);
    let end = Instant::now() + Duration::from_secs(5);
    while rig.exec.zero_copy_completed() < 1 {
        assert!(
            Instant::now() < end,
            "the deferred Present was not published"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(sink.px(5 + 8, 3 + 8), CENTER, "the trailing image landed");
    let asked: Vec<bool> = sink.infos.iter().map(|i| i.deferred).collect();
    assert_eq!(asked, vec![false, true], "asked again, marked deferred");
    assert_eq!(rig.exec.deferred_due(), None, "shown once");
    let s = rig.stats();
    assert_eq!(
        (s.presents, s.zero_copy_presents),
        (1, 1),
        "one Present, one copy"
    );

    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 1);
    assert!(rig.exec.deferred_due().is_some(), "deferred again");
    sink.mode = Mode::Gpu;
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 2);
    assert_eq!(
        rig.exec.deferred_due(),
        None,
        "a newer Present of the window replaced the deferred one"
    );
    let s = rig.stats();
    assert_eq!((s.presents, s.zero_copy_presents), (3, 2));
    assert_eq!(rig.take_errors(), vec![]);
}

/// A deferred Present is dropped once a command ran after it: the app may be drawing its next
/// frame into the same back buffer (D3D9 and D3D11 swap chains reuse it), so the frame keeps
/// what it had and the next Present lands instead.
#[test]
fn a_deferral_is_dropped_once_the_app_draws_again() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (5, 3));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    sink.mode = Mode::Defer;
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 0);
    let due = rig.exec.deferred_due().expect("deferred");
    let mut next = frame_cmds(&cb);
    let present = next.pop().expect("a frame");
    assert!(
        matches!(present, Cmd::Present { .. }),
        "frame_cmds ends with its Present"
    );
    rig.push(&next);
    run_with(&mut rig, &mut sink, 0);
    rig.exec.present_deferred(due, &mut sink);
    assert_eq!(rig.exec.deferred_due(), None, "dropped, not kept");
    let s = rig.stats();
    assert_eq!((s.presents, s.zero_copy_presents), (1, 0), "nothing copied");
    assert_eq!(sink.infos.len(), 1, "the sink was not asked again");
    assert_eq!(sink.px(5 + 8, 3 + 8), [0; 4], "the frame kept its contents");

    sink.mode = Mode::Gpu;
    rig.push(&[present]);
    run_with(&mut rig, &mut sink, 1);
    assert_eq!(sink.px(5 + 8, 3 + 8), CENTER, "the next Present lands");
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn skip_drops_the_frame_and_the_sink_may_ask_for_a_readback() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (0, 0));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    sink.mode = Mode::Skip;
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 0);
    assert_eq!(sink.cpu_frames, 0, "skipped: no readback either");
    let s = rig.stats();
    assert_eq!((s.presents, s.zero_copy_presents), (1, 0));

    sink.mode = Mode::Cpu;
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 0);
    assert_eq!(sink.cpu_frames, 1, "read back on request");
    assert_eq!(sink.px(0, 0), [0; 4], "the GPU target was not used");
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn bad_targets_are_refused_and_the_gpu_keeps_going() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (0, 0));
    sink.mode = Mode::Bad;
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&frame_cmds(&cb));
    run_with(&mut rig, &mut sink, 0);
    let errors = rig.take_errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(format!("{errors:?}").contains("destination"), "{errors:?}");
    assert!(sink.log.lock().unwrap().is_empty(), "never published");
    // The next (good) Present goes through: nothing was left waiting on the gate.
    sink.mode = Mode::Gpu;
    rig.push(&frame_cmds(&cb));
    rig.push(&[Cmd::Fence { value: 9 }]);
    run_with(&mut rig, &mut sink, 1);
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.p.completed_fence(), 9);
    assert_eq!(sink.px(8, 8), CENTER);
}

#[test]
fn many_presents_queue_in_order_and_are_throttled() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (0, 0));
    rig.exec
        .set_frame_latency(vmmate_gpucmd::latency::Mode::Off)
        .expect("presenter");
    let depth = MAX_QUEUED;
    for i in 0..40u32 {
        let cb = floats(&[i as f32 / 64.0, 0.0, -0.3, 0.0]);
        rig.push(&frame_cmds(&cb));
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .unwrap();
        // Throttled: never more than the queue depth outstanding after a Present returns
        // (pinned: the runner may inherit an LQ1 arm's VMMATE_FRAME_LATENCY).
        let issued = u64::from(i) + 1;
        assert!(
            issued - rig.exec.zero_copy_completed() <= depth,
            "{issued} issued, {} done",
            rig.exec.zero_copy_completed()
        );
    }
    run_with(&mut rig, &mut sink, 40);
    assert_eq!(rig.take_errors(), vec![]);
    let log = sink.log.lock().unwrap();
    assert_eq!(log.len(), 80);
    assert!(
        log.chunks(2)
            .all(|p| p[0].starts_with("begin") && p[1] == "end ok"),
        "begin/end pairs in order"
    );
    // The last frame's colour: red 0.4 * 0.5 + 39/64 = 0.809 -> 206.
    assert_eq!(sink.px(8, 8), [51, 51, 206, 255]);
}

/// LQ1's deepest queue (3 Presents outstanding) with the frame copy queue (FQ1): the snapshot
/// ring has a slot per outstanding Present plus the one being encoded, so a slow reader fills
/// the queue without any snapshot write waiting on the GPU for an unreleased copy (the render
/// queue never waits on the CPU), and every frame is published in order.
#[test]
fn the_deepest_queue_with_the_frame_copy_queue_never_waits_on_the_cpu() {
    vmmate_gpulock::gpu_test_guard!();
    let depth = vmmate_gpucmd::latency::MAX_DEPTH;
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (0, 0));
    sink.delay = Duration::from_millis(4);
    rig.exec
        .set_frame_latency(vmmate_gpucmd::latency::Mode::Fixed(depth))
        .expect("presenter");
    rig.exec.set_frame_copy_queue(true);
    let mut deepest = 0;
    for i in 0..40u32 {
        let cb = floats(&[i as f32 / 64.0, 0.0, -0.3, 0.0]);
        rig.push(&frame_cmds(&cb));
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .unwrap();
        let outstanding = u64::from(i) + 1 - rig.exec.zero_copy_completed();
        assert!(outstanding <= depth, "{outstanding} outstanding");
        deepest = deepest.max(outstanding);
    }
    run_with(&mut rig, &mut sink, 40);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(deepest, depth, "the slow reader filled the queue");
    let s = rig.stats();
    assert_eq!(s.fq_copies, 40, "every Present on the copy queue");
    assert_eq!(s.fq_render_waits, 0, "no snapshot write waited for a copy");
    let log = sink.log.lock().unwrap();
    assert_eq!(log.len(), 80);
    assert!(
        log.chunks(2)
            .all(|p| p[0].starts_with("begin") && p[1] == "end ok")
    );
    assert_eq!(sink.px(8, 8), [51, 51, 206, 255]);
}

#[test]
fn dropping_the_executor_publishes_what_is_queued() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = MemSink::new(256, 32, (0, 0));
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.push(&frame_cmds(&cb));
    rig.p.commit();
    rig.exec
        .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
        .unwrap();
    drop(rig);
    assert_eq!(
        sink.log.lock().unwrap().len(),
        2,
        "published before the drop returned"
    );
    assert_eq!(sink.px(8, 8), CENTER);
}

/// No-op publication (the test waits for the copy through the presenter's count).
struct Quiet;

impl Publish for Quiet {
    fn begin(&mut self) {}
    fn end(self: Box<Self>, _ok: bool) {}
}

/// GPU (gfx-v3): 10-bit and half-float images (Vulkan RGB10A2 / A2R10G10B10 / RGBA16F swap
/// chains) reach a BGRX frame converted to 8-bit BGRA: unorm quantised, half float taken as
/// linear light and sRGB-encoded. They were not shown at all before (black windows), and a
/// plain copy of an 8-byte texel into 4-byte rows would not even fit.
#[test]
fn wide_format_images_are_converted_into_the_frame() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_metal::{PixelFormat as P, StorageMode, TextureUsage};
    let _pool = vmmate_metal::Pool::new();
    let dev = vmmate_metal::Device::system_default().expect("Metal device");
    let mut sp = vmmate_gpu::SurfacePresenter::new(dev.clone()).unwrap();
    let (w, h) = (8u32, 4u32);
    let half = |v: f32| vmmate_gpu::formats::f32_to_f16(v).to_le_bytes();
    // (format, one texel's bytes, bytes per texel, the BGRA the frame must hold, swap_rb asked)
    let r10: u32 = 1023 | (512 << 10) | (3 << 30);
    let b10: u32 = (512 << 10) | (1023 << 20) | (3 << 30);
    let f16: Vec<u8> = [1.0, 0.5, 0.0, 1.0].into_iter().flat_map(half).collect();
    type Case = (P, Vec<u8>, usize, [u8; 4], bool);
    let cases: [Case; 3] = [
        (
            P::Rgb10a2Unorm,
            r10.to_le_bytes().to_vec(),
            4,
            [0, 128, 255, 255],
            true,
        ),
        (
            P::Bgr10a2Unorm,
            b10.to_le_bytes().to_vec(),
            4,
            [0, 128, 255, 255],
            false,
        ),
        (P::Rgba16Float, f16, 8, [0, 188, 255, 255], false),
    ];
    for (format, texel, bpp, want, swap_rb) in cases {
        let src = dev
            .new_texture_2d(format, w, h, TextureUsage::SHADER_READ, StorageMode::Shared)
            .unwrap();
        let px: Vec<u8> = texel
            .iter()
            .copied()
            .cycle()
            .take(texel.len() * (w * h) as usize)
            .collect();
        src.upload_box(0, 0, ((0, 0, 0), (w, h, 1)), &px, w as usize * bpp, 0)
            .unwrap();
        let mem = Mem::new(PAGE);
        let stride = 64;
        // SAFETY: `Mem` is page-aligned, a page multiple, and stays allocated while the
        // keep-alive (a clone of the Arc) lives.
        let t = unsafe {
            GpuTarget::new(
                mem.ptr,
                mem.len,
                mem.clone(),
                0,
                stride,
                (0, 0, w, h),
                Box::new(Quiet),
            )
        };
        let n = sp.present_swapped(&src, t, swap_rb).unwrap();
        assert!(
            sp.wait_completed(n, Duration::from_secs(5)),
            "{format:?} copied"
        );
        for y in 0..h as usize {
            for x in 0..w as usize {
                let got = &mem.bytes()[y * stride + x * 4..][..4];
                assert!(
                    got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 1),
                    "{format:?} ({x},{y}): {got:?}, want {want:?}"
                );
            }
        }
    }
}

/// A sink that presents into a CAMetalLayer (in no window).
struct LayerSink(Arc<vmmate_metal::MetalLayer>);

impl Sink for LayerSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {}
    fn target(&mut self, _p: &PresentInfo) -> Target {
        Target::Layer(self.0.clone())
    }
}

/// Window layer Presents copy on the copy queue after the frame: a fence after each
/// Present completes (the frame's work), every Present reaches the layer, and the next
/// frame's rendering into the same back buffer waits for the copy (no errors, in order).
#[test]
fn layer_present_copies_run_after_the_frame_and_fences_complete() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let layer = Arc::new(vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer"));
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    let mut sink = LayerSink(layer.clone());
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for v in 1..=4u64 {
        let mut cmds = frame_cmds(&cb);
        if let Some(Cmd::Present { sync_interval, .. }) = cmds.last_mut() {
            *sync_interval = 0;
        }
        cmds.push(Cmd::Fence { value: v });
        rig.push(&cmds);
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
        // as a producer waiting for the fence: kick again (an empty drain waits for it)
        let end = Instant::now() + Duration::from_secs(5);
        while rig.p.completed_fence() < v {
            assert!(Instant::now() < end, "fence {v} not completed");
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .expect("no ring error");
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.presents, s.layer_presents, s.errors), (4, 4, 0));
    assert_eq!(s.layer_copies_queued, 4, "copies on the copy queue");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// A feed layer keeps three drawables while in-CB presents are on (the default: one is parked
/// as the spare, so 2 would leave the app one and block it in `nextDrawable`). With
/// `VMMATE_PRESENT_INCB=0` or `VMMATE_PRESENT_ZEROCOPY=0` it keeps two (BET-PRESENT S1b) unless
/// `VMMATE_FEED_DRAWABLES` says 0 or 3. Either way it still shows every Present.
#[test]
fn feed_layers_keep_three_drawables_with_incb() {
    vmmate_gpulock::gpu_test_guard!();
    for v in [None, Some("1"), Some("2"), Some(" 0"), Some("3")] {
        assert_eq!(
            vmmate_gpu::feed_drawables_for(v, true),
            3,
            "{v:?} with in-CB"
        );
    }
    assert_eq!(vmmate_gpu::feed_drawables_for(None, false), 2);
    assert_eq!(vmmate_gpu::feed_drawables_for(Some("1"), false), 2);
    assert_eq!(vmmate_gpu::feed_drawables_for(Some("2"), false), 2);
    assert_eq!(vmmate_gpu::feed_drawables_for(Some(" 0"), false), 3);
    assert_eq!(vmmate_gpu::feed_drawables_for(Some("3"), false), 3);
    let want = vmmate_gpu::feed_drawables_for(
        vmmate_brand::var("VMMATE_FEED_DRAWABLES").ok().as_deref(),
        vmmate_brand::var("VMMATE_PRESENT_INCB").ok().as_deref() != Some("0")
            && vmmate_brand::var("VMMATE_PRESENT_ZEROCOPY").ok().as_deref() != Some("0"),
    );
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let layer = Arc::new(vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer"));
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    assert_eq!(
        layer.maximum_drawable_count(),
        3,
        "Core Animation's default"
    );
    let feed = vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    assert_eq!(layer.maximum_drawable_count(), want);
    let mut sink = LayerSink(layer.clone());
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for v in 1..=6u64 {
        let mut cmds = frame_cmds(&cb);
        if let Some(Cmd::Present { sync_interval, .. }) = cmds.last_mut() {
            *sync_interval = 0;
        }
        cmds.push(Cmd::Fence { value: v });
        rig.push(&cmds);
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
        let end = Instant::now() + Duration::from_secs(5);
        while rig.p.completed_fence() < v {
            assert!(Instant::now() < end, "fence {v} not completed");
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .expect("no ring error");
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().layer_presents, 6);
    assert_eq!(feed.posted(), 6);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// Present feedback (BET-PRESENT S1 spike) on a feed layer that is a remote context's root
/// (PR1's in-process layer, committed with explicit flushes in a thread with no run loop) but
/// hosted by nobody: drawables take presented handlers, every Present is drawn, and no handler
/// reports more images than were drawn. On macOS 27 (M2, 18 Nov) no handler fired within 3 s for
/// such an unhosted layer, so whether they fire once a presenter hosts it is the hosted
/// fixture's queue line (BET-PRESENT §8 row 9), not this test.
#[test]
fn presented_handlers_on_an_unhosted_feed_layer() {
    vmmate_gpulock::gpu_test_guard!();
    if !vmmate_gpucmd::dispstats::switch(std::env::var("VMMATE_PRESENT_FEEDBACK").ok().as_deref()) {
        eprintln!("skipped: VMMATE_PRESENT_FEEDBACK=0");
        return;
    }
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let layer = vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer");
    let ctx = vmmate_metal::remote::RemoteContext::new(&layer);
    let layer = Arc::new(layer);
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    let feed = vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    feed.set_flush(true);
    assert_eq!(
        feed.display_totals(),
        Some(vmmate_gpucmd::dispstats::Delta::default())
    );
    {
        let _pool = vmmate_metal::Pool::new();
        let probe = vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer");
        probe.set_device(&device);
        probe.set_pixel_format(vmmate_metal::PixelFormat::Bgra8Unorm);
        probe.set_drawable_size(16, 16);
        let d = probe.next_drawable().expect("drawable");
        assert!(
            d.on_presented(Box::new(|_| {})),
            "MTLDrawable addPresentedHandler: (macOS 10.15.4+)"
        );
    }
    let mut sink = LayerSink(layer.clone());
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for v in 1..=8u64 {
        let mut cmds = frame_cmds(&cb);
        if let Some(Cmd::Present { sync_interval, .. }) = cmds.last_mut() {
            *sync_interval = 1;
        }
        cmds.push(Cmd::Fence { value: v });
        rig.push(&cmds);
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
        let end = Instant::now() + Duration::from_secs(5);
        while rig.p.completed_fence() < v {
            assert!(Instant::now() < end, "fence {v} not completed");
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .expect("no ring error");
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    let end = Instant::now() + Duration::from_secs(3);
    let reports = |t: vmmate_gpucmd::dispstats::Delta| t.displayed + t.dropped;
    while reports(feed.display_totals().unwrap()) == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    let t = feed.display_totals().unwrap();
    eprintln!(
        "present feedback on an unhosted remote-context layer: {t:?} (remote context: {})",
        ctx.is_some()
    );
    assert!(
        reports(t) <= feed.draws(),
        "at most one report per drawn image: {t:?}"
    );
    // pending handlers live no longer than their drawables: once the feed and the layer are
    // gone, every copied block was released and nothing holds the feedback state
    let stats = feed.display_stats_weak().expect("feedback on");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
    drop(feed);
    drop(ctx);
    drop(layer);
    let end = Instant::now() + Duration::from_secs(3);
    while stats.strong_count() > 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        stats.strong_count(),
        0,
        "presented-handler blocks still hold the feedback state"
    );
}

/// A feed set to copy in order (PR1's in-process layers, T79-PR1) takes no copy-queue copy, so
/// the next frame's command buffer has no copy to wait for: every Present still reaches the
/// layer and every fence completes.
#[test]
fn in_order_layer_present_copies_in_the_executor_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let layer = Arc::new(vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer"));
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    let feed = vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    feed.set_copy_in_order(true);
    assert!(feed.copies_in_order());
    let mut sink = LayerSink(layer.clone());
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for v in 1..=4u64 {
        let mut cmds = frame_cmds(&cb);
        if let Some(Cmd::Present { sync_interval, .. }) = cmds.last_mut() {
            *sync_interval = 0;
        }
        cmds.push(Cmd::Fence { value: v });
        rig.push(&cmds);
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
        let end = Instant::now() + Duration::from_secs(5);
        while rig.p.completed_fence() < v {
            assert!(Instant::now() < end, "fence {v} not completed");
            rig.exec
                .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
                .expect("no ring error");
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.presents, s.layer_presents, s.errors), (4, 4, 0));
    assert_eq!(s.layer_copies_queued, 0, "no copy on the copy queue");
    assert_eq!(feed.posted(), 4, "every image posted");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// Second render target of the copy-race tests (drawn while the back buffer is copied).
const RT2: u32 = 100;
const RTV2: u32 = 101;
static COLORS2: [vmmate_gpucmd::cmd::ColorAttachment; 1] = [vmmate_gpucmd::cmd::ColorAttachment {
    rtv: RTV2,
    load: vmmate_gpucmd::cmd::LoadAction::Clear,
    clear: [0.0, 1.0, 0.0, 1.0],
}];
/// What the racing UpdateSubresource writes into the back buffer.
const SCRIBBLE: u8 = 7;

/// A layer rig: the canned scene, a second render target, a feed on an offscreen layer.
fn layer_rig() -> (Rig, Arc<vmmate_metal::MetalLayer>, LayerSink) {
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT2,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: vmmate_gpucmd::Data::None,
        },
        Cmd::CreateView {
            id: RTV2,
            kind: vmmate_gpucmd::cmd::ViewKind::RenderTarget,
            desc: rtv_desc(RT2),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let layer = Arc::new(vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer"));
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    let sink = LayerSink(layer.clone());
    (rig, layer, sink)
}

/// Drains `cmds` (ending with a fence `v`) and waits for the fence and the feed's last
/// image; returns that image's BGRA pixels (read back through a shared texture).
fn run_and_read_layer(
    rig: &mut Rig,
    sink: &mut dyn Sink,
    layer: &Arc<vmmate_metal::MetalLayer>,
    cmds: &[Cmd<'_>],
    v: u64,
) -> Vec<u8> {
    rig.push(cmds);
    rig.p.commit();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, sink)
            .expect("no ring error");
        if rig.p.completed_fence() >= v {
            break;
        }
        assert!(Instant::now() < end, "fence {v} not completed");
    }
    let feed = vmmate_gpu::layer_feed(layer).expect("feed");
    let image = feed
        .last_image_ready(Duration::from_secs(5))
        .expect("a posted image, its copy completed");
    read_back(&image)
}

/// `image`'s BGRA pixels, read back through a shared texture.
fn read_back(image: &Arc<vmmate_metal::Texture>) -> Vec<u8> {
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    let shared = device
        .new_texture_2d(
            image.format(),
            image.width(),
            image.height(),
            vmmate_metal::TextureUsage::SHADER_READ,
            vmmate_metal::StorageMode::Shared,
        )
        .expect("readback texture");
    let queue = device.new_queue().expect("queue");
    let mut cb = queue.command_buffer();
    let b = ((0, 0, 0), (image.width(), image.height(), 1));
    cb.blit()
        .copy_texture(image, (0, 0), b, &shared, (0, 0), (0, 0, 0))
        .expect("readback blit");
    cb.end_encoding();
    cb.commit();
    cb.wait().expect("readback");
    let row = image.width() as usize * 4;
    let mut out = vec![0u8; row * image.height() as usize];
    shared
        .read((0, 0, image.width(), image.height()), &mut out, row)
        .expect("read");
    out
}

/// The presented image is frame 1's (clear blue corner, nothing of the scribble).
fn assert_intact(px: &[u8], what: &str) {
    assert_eq!(px[..4], BLUE, "{what}: clear colour in the corner");
    assert!(
        !px.chunks(4).any(|p| p == [SCRIBBLE; 4]),
        "{what}: the presented image holds the next frame's UpdateSubresource (torn)"
    );
}

/// A Present copies the back buffer on the copy queue; the next frame draws elsewhere
/// (pass open) and updates the back buffer, which hoists the upload ahead of the frame
/// (the prologue). The upload must wait for the copy: the presented image stays frame 1's.
#[test]
fn hoisted_back_buffer_upload_waits_for_the_layer_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let scribble = vec![SCRIBBLE; (SIZE * SIZE * 4) as usize];
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    // The race is intermittent (about one run in two on M2 without the wait): 8 rounds.
    for _round in 0..8 {
        let (mut rig, layer, mut sink) = layer_rig();
        let before = rig.stats();
        let mut cmds = frame_cmds(&cb);
        if let Some(Cmd::Present { sync_interval, .. }) = cmds.last_mut() {
            *sync_interval = 0;
        }
        // the pass state again (frame_cmds' SetState .. SetConstantBytes)
        let state: Vec<Cmd<'_>> = frame_cmds(&cb)[1..6].to_vec();
        cmds.push(Cmd::BeginPass {
            colors: vmmate_gpucmd::List::Slice(&COLORS2),
            depth: Default::default(),
        });
        cmds.extend(state);
        cmds.extend([
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::UpdateSubresource {
                id: RT,
                subresource: 0,
                dst_box: None,
                row_pitch: 0,
                depth_pitch: 0,
                data: vmmate_gpucmd::Data::Inline(&scribble),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Fence { value: 1 },
        ]);
        let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 1);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 1);
        assert_eq!(
            s.hoisted_uploads - before.hoisted_uploads,
            1,
            "the upload was hoisted"
        );
        assert_intact(&px, "hoisted upload");
        drop(rig);
        vmmate_gpu::release_layer_feed(&layer);
    }
}

/// `frame_cmds`, its Present with sync interval 0 and buffer model `flip` (present_flags FLIP_*).
fn flip_frame(cb: &[u8], flip: u32) -> Vec<Cmd<'_>> {
    let mut cmds = frame_cmds(cb);
    if let Some(Cmd::Present {
        sync_interval,
        flags,
        ..
    }) = cmds.last_mut()
    {
        *sync_interval = 0;
        *flags = vmmate_gpucmd::cmd::present_flags::with_flip(0, flip);
    }
    cmds
}

/// F2 zero-copy presents of a D3D11 flip swap chain (FLIP_RENAME): the back buffer itself goes to
/// the feed, and the id gets another texture of its ring. The app's next write (an
/// UpdateSubresource right after the Present) lands in that texture, not in the image shown,
/// and its cached RTV follows the rename: frame 2 draws into the new texture and shows it whole.
#[test]
fn renamed_back_buffers_present_without_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let scribble = vec![SCRIBBLE; (SIZE * SIZE * 4) as usize];
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink) = layer_rig();
    rig.exec.set_present_zero_copy(1);
    // the feed path (in-CB presents do not rename: incb_* tests)
    rig.exec.set_present_incb(false);
    let before = rig.stats();
    let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
    cmds.extend([
        Cmd::UpdateSubresource {
            id: RT,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: vmmate_gpucmd::Data::Inline(&scribble),
        },
        Cmd::Fence { value: 1 },
    ]);
    let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 1);
    assert_intact(&px, "frame 1");
    for v in 2..=5u64 {
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
        cmds.push(Cmd::Fence { value: v });
        let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        assert_intact(&px, &format!("frame {v}: drawn through the renamed RTV"));
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.layer_presents - before.layer_presents, 5);
    assert_eq!(s.layer_zero_copies - before.layer_zero_copies, 5, "no copy");
    assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 0);
    let feed = vmmate_gpu::layer_feed(&layer).expect("feed");
    assert!(feed.external_slots() <= 3, "a ring of at most 3 textures");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// Without a buffer model (FLIP_NONE: blt swap chains, older producers) or with the switch off,
/// the layer present copies as before.
#[test]
fn zero_copy_presents_need_a_flip_model_and_the_switch() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink) = layer_rig();
    rig.exec.set_present_incb(false);
    use vmmate_gpucmd::cmd::present_flags as pf;
    for (v, mode, flip) in [
        (1u64, 1u8, pf::FLIP_NONE),
        (2, 0, pf::FLIP_RENAME),
        (3, 1, pf::FLIP_DISCARD_BLT),
    ] {
        rig.exec.set_present_zero_copy(mode);
        let before = rig.stats();
        let mut cmds = flip_frame(&cb, flip);
        cmds.push(Cmd::Fence { value: v });
        let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        assert_intact(&px, &format!("mode {mode} flip {flip}"));
        let s = rig.stats();
        assert_eq!(
            s.layer_zero_copies - before.layer_zero_copies,
            0,
            "mode {mode} flip {flip}"
        );
        assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 1);
    }
    // level 2 takes blt DISCARD swap chains
    rig.exec.set_present_zero_copy(2);
    let before = rig.stats();
    let mut cmds = flip_frame(&cb, pf::FLIP_DISCARD_BLT);
    cmds.push(Cmd::Fence { value: 4 });
    let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 4);
    assert_intact(&px, "blt DISCARD at level 2");
    assert_eq!(rig.stats().layer_zero_copies - before.layer_zero_copies, 1);
    assert_eq!(rig.take_errors(), vec![]);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// D3D12 (FLIP_DISTINCT): two back buffers presented in turn, neither renamed; each frame's draw
/// into the other buffer waits for the feed's draw of it, and every image is shown whole.
#[test]
fn distinct_back_buffers_present_in_turn_without_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink) = layer_rig();
    rig.exec.set_present_zero_copy(1);
    // the feed path (in-CB presents post no external slot: incb_* tests)
    rig.exec.set_present_incb(false);
    let before = rig.stats();
    for v in 1..=6u64 {
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_DISTINCT);
        if v % 2 == 0 {
            for c in &mut cmds {
                match c {
                    Cmd::BeginPass { colors, .. } => *colors = vmmate_gpucmd::List::Slice(&COLORS2),
                    Cmd::Present { texture, .. } => *texture = RT2,
                    _ => {}
                }
            }
        }
        cmds.push(Cmd::Fence { value: v });
        let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        // RT2's clear is green (BGRA 0, 255, 0, 255)
        let want = if v % 2 == 0 { [0, 255, 0, 255] } else { BLUE };
        assert_eq!(px[..4], want, "frame {v}: its own buffer's clear colour");
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.layer_zero_copies - before.layer_zero_copies, 6, "no copy");
    assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 0);
    let feed = vmmate_gpu::layer_feed(&layer).expect("feed");
    assert_eq!(feed.external_slots(), 2, "the two buffers themselves");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// D3D11 software rendering: UpdateSubresource(back buffer), Present,
/// UpdateSubresource(back buffer) with no GPU work of the executor's in flight. The
/// second update must not write the (shared) texture from the CPU while the copy queue
/// still reads it.
#[test]
fn cpu_back_buffer_upload_waits_for_the_layer_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let first = vec![200u8; (SIZE * SIZE * 4) as usize];
    let scribble = vec![SCRIBBLE; (SIZE * SIZE * 4) as usize];
    let (mut rig, layer, mut sink) = layer_rig();
    let update = |data| Cmd::UpdateSubresource {
        id: RT,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: vmmate_gpucmd::Data::Inline(data),
    };
    let cmds = [
        update(&first),
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
        update(&scribble),
        Cmd::Fence { value: 1 },
    ];
    let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 1);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().layer_copies_queued, 1);
    assert!(
        px.iter().all(|&b| b == 200),
        "the presented image is the first update's (got {:?} at 0,0)",
        &px[..4]
    );
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// A 10-bit swap chain (DXGI_FORMAT_R10G10B10A2_UNORM, Wicked Engine's): presented through
/// an 8-bit BGRA copy (`present_convert`), not refused.
#[test]
fn ten_bit_back_buffers_present_as_8_bit() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    let texel = 0xC000_03FFu32.to_le_bytes(); // red, opaque
    let data: Vec<u8> = texel.iter().copied().cycle().take(16 * 8 * 4).collect();
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 900,
            desc: vmmate_gpucmd::cmd::Texture2DDesc {
                bind_flags: 0x20,
                ..tex_desc(24, 16, 8)
            },
            row_pitch: 64,
            init: vmmate_gpucmd::Data::Inline(&data),
        },
        Cmd::Present {
            texture: 900,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let f = rig.frames.last().expect("a frame");
    assert_eq!((f.width, f.height), (16, 8));
    assert!(
        f.pixels.chunks(4).all(|p| p == [0, 0, 255, 255]),
        "{:?}",
        &f.pixels[..8]
    );
}

/// A linear float (scRGB) back buffer is sRGB-encoded into the 8-bit copy
/// (linear 0.5 shows as 188, not 128; 1.0 stays 255), and consecutive presents alternate
/// the copy's images (a copy of the previous frame may still read one).
#[test]
fn float_back_buffers_present_srgb_encoded() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    // RGBA16F (0.5, 1.0, 0.0, 1.0): half 0.5 = 0x3800, 1.0 = 0x3C00
    let texel: Vec<u8> = [0x3800u16, 0x3C00, 0, 0x3C00]
        .iter()
        .flat_map(|h| h.to_le_bytes())
        .collect();
    let data: Vec<u8> = texel.iter().copied().cycle().take(16 * 8 * 8).collect();
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: 901,
            desc: vmmate_gpucmd::cmd::Texture2DDesc {
                bind_flags: 0x20,
                ..tex_desc(10, 16, 8) // R16G16B16A16_FLOAT
            },
            row_pitch: 128,
            init: vmmate_gpucmd::Data::Inline(&data),
        },
        Cmd::Present {
            texture: 901,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
        Cmd::Present {
            texture: 901,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(rig.frames.len() >= 2);
    for f in rig.frames.iter().rev().take(2) {
        assert_eq!((f.width, f.height), (16, 8));
        // BGRA: blue 0, green 255, red srgb(0.5) = 188 (+-1)
        assert!(
            f.pixels
                .chunks(4)
                .all(|p| p[0] == 0 && p[1] == 255 && (187..=189).contains(&p[2]) && p[3] == 255),
            "{:?}",
            &f.pixels[..8]
        );
    }
}

/// The feed of `layer` (an offscreen layer of `layer_rig`), made to hand out drawables (a device,
/// and no display sync: nothing composites it) and to capture every draw.
fn drawing_feed(layer: &Arc<vmmate_metal::MetalLayer>) -> Arc<vmmate_gpu::LayerFeed> {
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    layer.set_device(&device);
    layer.set_display_sync(false);
    let feed = vmmate_gpu::layer_feed(layer).expect("feed");
    feed.capture_draws(true);
    feed
}

/// The last image of a remote context's layer that macOS never reports as shown (nobody hosts this
/// one) is drawn once more, unchanged and without a new image number, and then never again; a layer
/// without the context's flush is drawn once.
#[test]
fn an_unshown_last_image_is_drawn_once_more() {
    vmmate_gpulock::gpu_test_guard!();
    let off = |k: &str| std::env::var(k).ok().as_deref() == Some("0");
    if off("VMMATE_PRESENT_FEEDBACK") || off("VMMATE_PRESENT_REPEAT") {
        eprintln!("skipped: VMMATE_PRESENT_FEEDBACK=0 or VMMATE_PRESENT_REPEAT=0");
        return;
    }
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for (flush, want) in [(true, 2), (false, 1)] {
        let (mut rig, layer, mut sink) = layer_rig();
        rig.exec.set_present_zero_copy(0);
        let feed = drawing_feed(&layer);
        feed.set_flush(flush);
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_NONE);
        cmds.push(Cmd::Fence { value: 1 });
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 1);
        let (n, first) = shown_image(&feed);
        assert_intact(&first, "the image");
        let end = Instant::now() + Duration::from_secs(5);
        while feed.draws() < want && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(feed.draws(), want, "flush {flush}: draws of one image");
        assert_eq!(feed.repeats(), want - 1, "flush {flush}: repeats counted");
        assert_eq!((feed.posted(), feed.taken()), (n, n), "flush {flush}");
        assert_eq!(shown_image(&feed), (n, first), "flush {flush}: same image");
        assert_eq!(rig.take_errors(), vec![]);
        drop(rig);
        vmmate_gpu::release_layer_feed(&layer);
    }
}

/// The image the feed's layer was last shown (`capture_draws` on): its number and BGRA pixels,
/// once the newest posted image is the one drawn (the feed thread may still be drawing it, or an
/// earlier image's capture may be the newest one).
fn shown_image(feed: &vmmate_gpu::LayerFeed) -> (u64, Vec<u8>) {
    let (want, until) = (
        feed.posted(),
        std::time::Instant::now() + Duration::from_secs(5),
    );
    loop {
        if let Some((n, tex)) = feed.captured(Duration::from_millis(100))
            && n >= want
        {
            return (n, read_back(&tex));
        }
        assert!(
            std::time::Instant::now() < until,
            "image {want}: drawn and its draw completed"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A layer rig with zero-copy and in-CB presents on, whose feed captures every draw; one
/// FLIP_RENAME frame (fence 1) already shown through the feed thread (no spare at first), and the
/// spare the feed took after it parked.
fn incb_rig() -> (
    Rig,
    Arc<vmmate_metal::MetalLayer>,
    LayerSink,
    Arc<vmmate_gpu::LayerFeed>,
) {
    let (mut rig, layer, mut sink) = layer_rig();
    rig.exec.set_present_zero_copy(1);
    rig.exec.set_present_incb(true);
    let feed = drawing_feed(&layer);
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
    cmds.push(Cmd::Fence { value: 1 });
    let px = run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 1);
    assert_intact(&px, "frame 1");
    let s = rig.stats();
    assert_eq!(
        (s.layer_incb_presents, s.layer_incb_misses),
        (0, 1),
        "no spare yet"
    );
    shown_image(&feed);
    assert!(
        feed.wait_spare(Duration::from_secs(5)),
        "the feed parks a spare"
    );
    (rig, layer, sink, feed)
}

/// With a spare parked, a zero-copy Present draws its image into the drawable as the
/// last encoder of the frame's own command buffer: the drawable shows the frame whole, the feed's
/// thread draws nothing (no CPU wait for the batch, no feed queue buffer), and nothing is renamed.
#[test]
fn incb_presents_draw_in_the_frame_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink, feed) = incb_rig();
    for v in 2..=6u64 {
        assert!(
            feed.wait_spare(Duration::from_secs(5)),
            "frame {v}: a spare"
        );
        let (before, draws) = (rig.stats(), feed.draws());
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
        cmds.push(Cmd::Fence { value: v });
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        let (n, px) = shown_image(&feed);
        assert_eq!(n, feed.posted(), "frame {v}: the newest image was drawn");
        assert_intact(&px, &format!("frame {v} in the drawable"));
        let s = rig.stats();
        assert_eq!(
            s.layer_incb_presents - before.layer_incb_presents,
            1,
            "frame {v}"
        );
        assert_eq!(s.layer_zero_copies - before.layer_zero_copies, 1);
        assert_eq!(s.layer_zero_copy_waits - before.layer_zero_copy_waits, 0);
        assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 0);
        assert_eq!(feed.draws(), draws, "frame {v}: no draw on the feed thread");
    }
    assert_eq!(rig.take_errors(), vec![]);
    assert!(feed.external_slots() <= 1, "only frame 1 went to the feed");
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// Performance mode's RCAS (PM3) applies to in-CB presents too: with a nonzero weight the pre-built
/// pipeline and the draw's share one key (sharpened), so every Present still goes in-CB, with no
/// miss and no draw on the feed thread, and the drawable shows the frame whole (RCAS leaves the
/// flat clear colour as it is).
#[test]
fn incb_presents_sharpen_like_the_feed() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink, feed) = incb_rig();
    rig.exec.set_present_incb_sharpness(Some(0.84));
    for v in 2..=4u64 {
        assert!(
            feed.wait_spare(Duration::from_secs(5)),
            "frame {v}: a spare"
        );
        let (before, draws) = (rig.stats(), feed.draws());
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
        cmds.push(Cmd::Fence { value: v });
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        let (n, px) = shown_image(&feed);
        assert_eq!(n, feed.posted(), "frame {v}: the newest image was drawn");
        assert_intact(&px, &format!("frame {v} sharpened in the drawable"));
        let s = rig.stats();
        assert_eq!(
            (
                s.layer_incb_presents - before.layer_incb_presents,
                s.layer_incb_misses - before.layer_incb_misses
            ),
            (1, 0),
            "frame {v}: in-CB with the sharpened pipeline"
        );
        assert_eq!(feed.draws(), draws, "frame {v}: no draw on the feed thread");
    }
    assert_eq!(rig.take_errors(), vec![]);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// An UpdateSubresource of the back buffer right after an in-CB Present (no rename: it writes the
/// texture just presented), hoisted ahead of the next frame's draws, must land after the drawable
/// draw on the queue: the drawable shows frame 1's image.
#[test]
fn incb_present_is_ordered_before_the_next_frames_writes() {
    vmmate_gpulock::gpu_test_guard!();
    let scribble = vec![SCRIBBLE; (SIZE * SIZE * 4) as usize];
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    for _round in 0..8 {
        let (mut rig, layer, mut sink, feed) = incb_rig();
        let before = rig.stats();
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
        let state: Vec<Cmd<'_>> = frame_cmds(&cb)[1..6].to_vec();
        cmds.push(Cmd::BeginPass {
            colors: vmmate_gpucmd::List::Slice(&COLORS2),
            depth: Default::default(),
        });
        cmds.extend(state);
        cmds.extend([
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::UpdateSubresource {
                id: RT,
                subresource: 0,
                dst_box: None,
                row_pitch: 0,
                depth_pitch: 0,
                data: vmmate_gpucmd::Data::Inline(&scribble),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
            Cmd::Fence { value: 2 },
        ]);
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 2);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        assert_eq!(
            s.layer_incb_presents - before.layer_incb_presents,
            1,
            "in the frame's buffer"
        );
        let (_, px) = shown_image(&feed);
        assert_intact(&px, "in-CB present");
        drop(rig);
        vmmate_gpu::release_layer_feed(&layer);
    }
}

/// D3D12 (FLIP_DISTINCT) buffers presented in turn in the frame's buffer: the feed never draws
/// them, so no executor buffer waits for a feed draw, and each drawable shows its own buffer.
#[test]
fn incb_distinct_buffers_wait_for_no_feed_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink) = layer_rig();
    rig.exec.set_present_zero_copy(1);
    rig.exec.set_present_incb(true);
    let feed = drawing_feed(&layer);
    let mut incb = 0;
    for v in 1..=6u64 {
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_DISTINCT);
        if v % 2 == 0 {
            for c in &mut cmds {
                match c {
                    Cmd::BeginPass { colors, .. } => *colors = vmmate_gpucmd::List::Slice(&COLORS2),
                    Cmd::Present { texture, .. } => *texture = RT2,
                    _ => {}
                }
            }
        }
        cmds.push(Cmd::Fence { value: v });
        if v > 1 {
            assert!(
                feed.wait_spare(Duration::from_secs(5)),
                "frame {v}: a spare"
            );
        }
        let before = rig.stats();
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        let s = rig.stats();
        incb += s.layer_incb_presents - before.layer_incb_presents;
        if v > 2 {
            assert_eq!(
                s.layer_incb_presents - before.layer_incb_presents,
                1,
                "frame {v}"
            );
            assert_eq!(
                s.layer_zero_copy_waits - before.layer_zero_copy_waits,
                0,
                "frame {v}: no wait for a feed draw"
            );
        }
        let (n, px) = shown_image(&feed);
        assert_eq!(n, feed.posted());
        let want = if v % 2 == 0 { [0, 255, 0, 255] } else { BLUE };
        assert_eq!(px[..4], want, "frame {v}: its own buffer's clear colour");
    }
    assert!(incb >= 4, "{incb} in-CB presents");
    assert_eq!(rig.take_errors(), vec![]);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// A layer sink whose window shows a HUD overlay.
struct HudSink(Arc<vmmate_metal::MetalLayer>);

impl Sink for HudSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {}
    fn target(&mut self, _p: &PresentInfo) -> Target {
        Target::Layer(self.0.clone())
    }
    fn overlay(&mut self, _hwnd: u64) -> Option<vmmate_gpu::Overlay> {
        Some(vmmate_gpu::Overlay {
            bgra: vec![255; 4 * 4 * 4],
            width: 4,
            height: 4,
            x: 60,
            y: 60,
        })
    }
}

/// With a spare parked, the kill switch sends a zero-copy Present to the feed thread (which draws
/// it with the spare) without trying a take, and a Present with a HUD overlay keeps the copy and
/// the feed draw: no in-CB present in either, and the feed thread draws each.
#[test]
fn incb_falls_back_for_the_hud_and_the_kill_switch() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (mut rig, layer, mut sink, feed) = incb_rig();
    rig.exec.set_present_incb(false);
    let (before, draws) = (rig.stats(), feed.draws());
    let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
    cmds.push(Cmd::Fence { value: 2 });
    run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, 2);
    let (n, px) = shown_image(&feed);
    assert_eq!(n, feed.posted());
    assert_intact(&px, "kill switch");
    let s = rig.stats();
    assert_eq!(
        s.layer_incb_presents - before.layer_incb_presents,
        0,
        "kill switch"
    );
    assert_eq!(
        s.layer_incb_misses - before.layer_incb_misses,
        0,
        "no take tried"
    );
    assert_eq!(
        s.layer_zero_copies - before.layer_zero_copies,
        1,
        "F2 still"
    );
    assert_eq!(
        feed.draws() - draws,
        1,
        "kill switch: drawn by the feed thread"
    );
    rig.exec.set_present_incb(true);
    let mut hud = HudSink(layer.clone());
    let (before, draws) = (rig.stats(), feed.draws());
    let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
    cmds.push(Cmd::Fence { value: 3 });
    run_and_read_layer(&mut rig, &mut hud, &layer, &cmds, 3);
    let (n, px) = shown_image(&feed);
    assert_eq!(n, feed.posted());
    assert_eq!(px[..4], BLUE, "the HUD frame shown");
    let s = rig.stats();
    assert_eq!(s.layer_incb_presents - before.layer_incb_presents, 0, "HUD");
    assert_eq!(
        s.layer_zero_copies - before.layer_zero_copies,
        0,
        "HUD: a copy"
    );
    assert_eq!(feed.draws() - draws, 1, "HUD: drawn by the feed thread");
    assert_eq!(rig.take_errors(), vec![]);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
}

/// PR1's in-process layer (VMMATE_PRESENT_INPROC, vmmate-display inproc.rs `make_layer`): a remote
/// context's root with a device, its feed flushing transactions and copying in order. Its zero-copy
/// Presents go in-CB as a winemac layer's do (the executor flushes its own thread's transaction),
/// and every drawable shows its frame whole.
#[test]
fn incb_presents_into_an_in_process_layer() {
    vmmate_gpulock::gpu_test_guard!();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    rig.exec.set_present_zero_copy(1);
    rig.exec.set_present_incb(true);
    let device = vmmate_metal::Device::system_default().expect("Metal device");
    let layer = vmmate_metal::MetalLayer::new_offscreen().expect("CAMetalLayer");
    layer.set_device(&device);
    layer.set_pixel_format(vmmate_metal::PixelFormat::Bgra8Unorm);
    let ctx = vmmate_metal::remote::RemoteContext::new(&layer);
    let layer = Arc::new(layer);
    let feed = vmmate_gpu::open_layer_feed(&layer, &device).expect("feed");
    feed.set_flush(true);
    feed.set_copy_in_order(true);
    layer.set_display_sync(false);
    feed.capture_draws(true);
    let mut sink = LayerSink(layer.clone());
    let before = rig.stats();
    for v in 1..=5u64 {
        if v > 1 {
            assert!(
                feed.wait_spare(Duration::from_secs(5)),
                "frame {v}: a spare"
            );
        }
        let mut cmds = flip_frame(&cb, vmmate_gpucmd::cmd::present_flags::FLIP_RENAME);
        cmds.push(Cmd::Fence { value: v });
        run_and_read_layer(&mut rig, &mut sink, &layer, &cmds, v);
        let (n, px) = shown_image(&feed);
        assert_eq!(n, feed.posted(), "frame {v}");
        assert_intact(
            &px,
            &format!("frame {v} (remote context: {})", ctx.is_some()),
        );
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(
        s.layer_incb_presents - before.layer_incb_presents,
        4,
        "frames 2-5 in-CB"
    );
    assert_eq!(s.layer_copies_queued - before.layer_copies_queued, 0);
    drop(rig);
    vmmate_gpu::release_layer_feed(&layer);
    drop(feed);
    drop(ctx);
}

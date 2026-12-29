//! MetalFX spatial at present with letterbox bars (`VMMATE_UPSCALE=spatial`, read once per
//! process, so this file is its own test binary): the MetalFX image is placed 1:1 into the
//! canvas and the bars are black (docs/designs/display-modes.md).
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use vmmate_gpu::{GpuTarget, PresentInfo, Publish, Sink, Target};

const PAGE: usize = 16384;
const STRIDE: usize = 128 * 4;
const ROWS: usize = 64;

struct Mem(*mut u8);
// SAFETY: plain memory, read after the presenter published it.
unsafe impl Send for Mem {}
// SAFETY: as above.
unsafe impl Sync for Mem {}

impl Mem {
    fn len() -> usize {
        (STRIDE * ROWS).next_multiple_of(PAGE)
    }
    fn new() -> Arc<Mem> {
        // SAFETY: non-zero size, valid alignment.
        let p = unsafe { alloc_zeroed(Layout::from_size_align(Mem::len(), PAGE).unwrap()) };
        assert!(!p.is_null());
        Arc::new(Mem(p))
    }
    fn px(&self, x: usize, y: usize) -> [u8; 4] {
        // SAFETY: inside the allocation; read after the copy completed.
        let b = unsafe { std::slice::from_raw_parts(self.0, Mem::len()) };
        b[y * STRIDE + x * 4..][..4].try_into().unwrap()
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.0, Layout::from_size_align(Mem::len(), PAGE).unwrap()) };
    }
}

struct Count(Arc<AtomicU32>);
impl Publish for Count {
    fn begin(&mut self) {}
    fn end(self: Box<Self>, ok: bool) {
        if ok {
            self.0.fetch_add(1, Ordering::Release);
        }
    }
}

/// The 16x16 frame drawn 3x into (8, 0, 48, 48) of a 64x48 canvas at the memory's origin.
struct FitSink {
    mem: Arc<Mem>,
    ok: Arc<AtomicU32>,
}

impl Sink for FitSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {}
    fn target(&mut self, _p: &PresentInfo) -> Target {
        // SAFETY: `Mem` is page-aligned, a page multiple, and stays allocated while the
        // keep-alive (a clone of the Arc) lives.
        let t = unsafe {
            GpuTarget::new(
                self.mem.0,
                Mem::len(),
                self.mem.clone(),
                0,
                STRIDE,
                (0, 0, 64, 48),
                Box::new(Count(self.ok.clone())),
            )
        };
        Target::Gpu(t.fitted((64, 48), (8, 0, 48, 48)))
    }
}

#[test]
fn metalfx_spatial_present_into_a_canvas_with_bars() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: set before anything in this process reads the profile (one test in this binary).
    unsafe { std::env::set_var("VMMATE_UPSCALE", "spatial") };
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    let mut sink = FitSink {
        mem: Mem::new(),
        ok: Arc::default(),
    };
    rig.push(&frame_cmds(&floats(&[0.4, 0.0, -0.3, 0.0])));
    rig.p.commit();
    rig.exec
        .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
        .expect("no ring error");
    let end = Instant::now() + Duration::from_secs(10);
    while sink.ok.load(Ordering::Acquire) < 1 {
        assert!(Instant::now() < end, "not published");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.take_errors(), vec![]);
    // bars (MetalFX or not, the canvas outside the image is black)
    for (x, y) in [(0, 0), (7, 47), (56, 0), (63, 47)] {
        assert_eq!(sink.mem.px(x, y), [0, 0, 0, 255], "bar {x},{y}");
    }
    // the image: the clear colour (blue) in its corners, the scene's centre colour in the
    // middle, within MetalFX's tolerance (an edge-adaptive filter, not exact)
    let near = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 24);
    for (x, y) in [(9, 1), (54, 1), (9, 46), (54, 46)] {
        let p = sink.mem.px(x, y);
        assert!(near(p, [255, 0, 0, 255]), "image corner {x},{y}: {p:?}");
    }
    let c = sink.mem.px(32, 24);
    assert!(near(c, [51, 51, 153, 255]), "centre {c:?}");
}

//! The fused present scaler (`VMMATE_PERFMODE_SCALER=fused` with `VMMATE_UPSCALE=spatial`, read
//! once per process, so this file is its own test binary): one kernel filters the app's image
//! straight into the visible rectangle of the frame's memory, bars black, channels packed BGRA
//! from an RGBA swap chain (no swap pass), byte-identical to the plain copy at an integer factor
//! (docs/designs/perfmode.md section 2b).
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

/// The first Present copied as it is (16x16) into `plain`; the next one drawn 3x into
/// (8, 0, 48, 48) of a 64x48 canvas, of which the rectangle (4, 2, 56, 40) goes to the origin
/// of `scaled` (a window partly off the screen).
struct FusedSink {
    plain: Arc<Mem>,
    scaled: Arc<Mem>,
    ok: Arc<AtomicU32>,
    presents: u32,
}

impl Sink for FusedSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {}
    fn target(&mut self, _p: &PresentInfo) -> Target {
        self.presents += 1;
        let first = self.presents == 1;
        let (mem, src) = if first {
            (&self.plain, (0, 0, 16, 16))
        } else {
            (&self.scaled, (4, 2, 56, 40))
        };
        // SAFETY: `Mem` is page-aligned, a page multiple, and stays allocated while the
        // keep-alive (a clone of the Arc) lives.
        let t = unsafe {
            GpuTarget::new(
                mem.0,
                Mem::len(),
                mem.clone(),
                0,
                STRIDE,
                src,
                Box::new(Count(self.ok.clone())),
            )
        };
        if first {
            Target::Gpu(t)
        } else {
            Target::Gpu(t.fitted((64, 48), (8, 0, 48, 48)))
        }
    }
}

fn present_twice() -> FusedSink {
    // SAFETY: set before anything in this process reads the profile (every test of this
    // binary sets the same values).
    unsafe {
        std::env::set_var("VMMATE_UPSCALE", "spatial");
        std::env::set_var("VMMATE_PERFMODE_SCALER", "fused");
    }
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let mut sink = FusedSink {
        plain: Mem::new(),
        scaled: Mem::new(),
        ok: Arc::default(),
        presents: 0,
    };
    for n in 1..=2 {
        rig.push(&frame_cmds(&floats(&[0.4, 0.0, -0.3, 0.0])));
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
        let end = Instant::now() + Duration::from_secs(10);
        while sink.ok.load(Ordering::Acquire) < n {
            assert!(Instant::now() < end, "present {n} not published");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    sink
}

#[test]
fn fused_scaler_writes_the_visible_rectangle_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    let sink = present_twice();
    // the plain copy: BGRA bytes of the scene (clear blue at a corner)
    assert_eq!(sink.plain.px(0, 0), [255, 0, 0, 255]);
    for y in 0..40 {
        for x in 0..56 {
            let (cx, cy) = (x + 4, y + 2);
            let got = sink.scaled.px(x, y);
            if !(8..56).contains(&cx) {
                assert_eq!(got, [0, 0, 0, 255], "bar at canvas {cx},{cy}");
                continue;
            }
            // 3x on both axes: nearest, byte-identical to the plain copy's pixel
            let want = sink.plain.px((cx - 8) / 3, cy / 3);
            assert_eq!(got, want, "canvas {cx},{cy}");
        }
    }
    // nothing written outside the rectangle (row pitch honoured, no full-canvas write)
    assert_eq!(sink.scaled.px(56, 0), [0, 0, 0, 0]);
    assert_eq!(sink.scaled.px(0, 40), [0, 0, 0, 0]);
}

#[test]
fn fused_scaler_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["fused_scaler_writes_the_visible_rectangle_exactly"]);
}

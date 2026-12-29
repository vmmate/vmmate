//! Frame copy queue (FQ1, `VMMATE_FRAME_COPY_QUEUE=1`): zero-copy Presents copied on the copy
//! queue from a snapshot. 1,000 frames from a one-buffer and a three-buffer chain, each with
//! its own colour, read back exactly at each publication while the presenter thread is slow:
//! no frame torn, none stale, none skipped, and the render queue never waited.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use vmmate_gpu::{GpuTarget, PresentInfo, Publish, Sink, Target};
use vmmate_gpucmd::cmd::{ColorAttachment, DepthAttachment, LoadAction, ViewKind};
use vmmate_gpucmd::{Cmd, Data, List};

const PAGE: usize = 16384;
const FRAMES: usize = 1000;
const STRIDE: usize = 256;
const BLUE: [u8; 4] = [255, 0, 0, 255];

/// Turns the copy queue on for this test binary (read once per process, before the first
/// Present; every test here sets the same value).
fn copy_queue_on() {
    // SAFETY: set before any executor exists; every test of this binary sets the same value.
    unsafe { std::env::set_var("VMMATE_FRAME_COPY_QUEUE", "1") };
}

struct Mem {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: plain memory; read under the publication lock (between begin and end).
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

    fn px(&self, x: usize, y: usize) -> [u8; 4] {
        // SAFETY: inside the allocation (16x16 image, 256-byte rows, 16 rows).
        let s = unsafe { std::slice::from_raw_parts(self.ptr.add(y * STRIDE + x * 4), 4) };
        s.try_into().unwrap()
    }
}

impl Drop for Mem {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.ptr, Layout::from_size_align(self.len, PAGE).unwrap()) };
    }
}

/// Frame `i`'s centre colour (BGRA): red 51 + i % 200, green 51 + 10 * (i / 200).
fn colour(i: usize) -> [u8; 4] {
    [51, 51 + 10 * (i / 200) as u8, 51 + (i % 200) as u8, 255]
}

/// The pixel shader constant that draws `colour(i)` (centre = 0.2 + cb, blue 0.5 - 0.3).
fn constants(i: usize) -> Vec<u8> {
    floats(&[
        (i % 200) as f32 / 255.0,
        (10 * (i / 200)) as f32 / 255.0,
        -0.3,
        0.0,
    ])
}

/// Checks the published image at the end of each copy: the Present's own frame, whole.
struct Check {
    mem: Arc<Mem>,
    published: Arc<AtomicUsize>,
    bad: Arc<Mutex<Vec<String>>>,
}

impl Publish for Check {
    fn begin(&mut self) {
        // a slow presenter: the render queue runs ahead while the copies wait for it
        let n = self.published.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_micros((n as u64 * 7919) % 3000));
    }

    fn end(self: Box<Self>, ok: bool) {
        let n = self.published.fetch_add(1, Ordering::Relaxed);
        let want = colour(n);
        let mut bad = Vec::new();
        if !ok {
            bad.push(format!("frame {n}: copy failed"));
        }
        for (x, y) in [(8, 8), (8, 6), (8, 10), (6, 10), (10, 10)] {
            let got = self.mem.px(x, y);
            if got != want {
                bad.push(format!("frame {n} ({x},{y}): {got:?}, want {want:?}"));
            }
        }
        for (x, y) in [(0, 0), (15, 0), (0, 15), (15, 15)] {
            if self.mem.px(x, y) != BLUE {
                bad.push(format!("frame {n} corner ({x},{y})"));
            }
        }
        if !bad.is_empty() {
            self.bad.lock().unwrap().extend(bad);
        }
    }
}

struct FrameSink {
    mem: Arc<Mem>,
    published: Arc<AtomicUsize>,
    bad: Arc<Mutex<Vec<String>>>,
}

impl Sink for FrameSink {
    fn present(&mut self, _f: &vmmate_gpu::Frame<'_>) {
        self.bad.lock().unwrap().push("CPU present".into());
    }

    fn target(&mut self, p: &PresentInfo) -> Target {
        let publish = Box::new(Check {
            mem: self.mem.clone(),
            published: self.published.clone(),
            bad: self.bad.clone(),
        });
        // SAFETY: `Mem` is page-aligned, a page multiple, and stays allocated while the
        // keep-alive (a clone of the Arc) lives.
        Target::Gpu(unsafe {
            GpuTarget::new(
                self.mem.ptr,
                self.mem.len,
                self.mem.clone(),
                0,
                STRIDE,
                (0, 0, p.width, p.height),
                publish,
            )
        })
    }
}

/// Render targets beyond the scene's (`RT`/`RTV`): ids 100+ and 110+.
fn extra_buffers(rig: &mut Rig, n: u32) {
    for b in 0..n {
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: 100 + b,
                desc: tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE),
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: 110 + b,
                kind: ViewKind::RenderTarget,
                desc: rtv_desc(100 + b),
            },
        ]);
    }
    assert_eq!(rig.take_errors(), vec![]);
}

/// `frame_cmds` drawing into `colors` and presenting `texture`.
fn frame<'a>(colors: &'a [ColorAttachment], texture: u32, cb: &'a [u8]) -> Vec<Cmd<'a>> {
    let mut cmds = frame_cmds(cb);
    cmds[0] = Cmd::BeginPass {
        colors: List::Slice(colors),
        depth: DepthAttachment::default(),
    };
    if let Some(Cmd::Present { texture: t, .. }) = cmds.last_mut() {
        *t = texture;
    }
    cmds
}

fn run_chain(buffers: u32) {
    copy_queue_on();
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    if buffers > 1 {
        extra_buffers(&mut rig, buffers);
    }
    let colors: Vec<[ColorAttachment; 1]> = (0..buffers)
        .map(|b| {
            [ColorAttachment {
                rtv: if buffers > 1 { 110 + b } else { RTV },
                load: LoadAction::Clear,
                clear: [0.0, 0.0, 1.0, 1.0],
            }]
        })
        .collect();
    let mut sink = FrameSink {
        mem: Mem::new(STRIDE * SIZE as usize),
        published: Arc::default(),
        bad: Arc::default(),
    };
    for i in 0..FRAMES {
        let b = i % buffers as usize;
        let texture = if buffers > 1 { 100 + b as u32 } else { RT };
        let cb = constants(i);
        rig.push(&frame(&colors[b], texture, &cb));
        rig.p.commit();
        rig.exec
            .drain_with(&mut rig.c, &mut rig.heap, &mut sink)
            .expect("no ring error");
    }
    let end = Instant::now() + Duration::from_secs(30);
    while rig.exec.zero_copy_completed() < FRAMES as u64 {
        assert!(Instant::now() < end, "presents not published");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rig.take_errors(), vec![]);
    let bad = sink.bad.lock().unwrap();
    assert!(
        bad.is_empty(),
        "{} bad: {:?}",
        bad.len(),
        &bad[..bad.len().min(10)]
    );
    assert_eq!(sink.published.load(Ordering::Relaxed), FRAMES);
    let s = rig.stats();
    assert_eq!(
        (s.zero_copy_presents, s.fq_copies, s.fq_render_waits),
        (FRAMES as u64, FRAMES as u64, 0),
        "every Present on the copy queue, no render-queue wait"
    );
    assert_eq!(
        (s.fq_fallback_no_bounded_wait, s.fq_fallback_staged),
        (0, 0)
    );
}

#[test]
fn one_buffer_chain_reads_back_every_frame_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    run_chain(1);
}

#[test]
fn three_buffer_chain_reads_back_every_frame_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    run_chain(3);
}

#[test]
fn copy_queue_frames_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["one_buffer_chain_reads_back_every_frame_exactly"]);
}

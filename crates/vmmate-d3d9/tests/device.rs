//! The Direct3D 9 device core (vmmate-d3d's `d3d9/core.rs`, compiled here from its source
//! with the recorder, like vmmate-gpu's recorder tests) driving the real Metal executor:
//! what SDL2's renderer does (fixed function, FVF, UP and buffer draws, managed texture
//! uploads, clears, Present), triangle fans, partial clears, readback.
#![cfg(target_os = "macos")]
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

#[allow(
    dead_code,
    reason = "a production module compiled into the test (the all-on build's switches read through it)"
)]
#[path = "../../vmmate-d3d/src/allon.rs"]
mod allon;
#[allow(
    dead_code,
    reason = "a production module compiled into the test; the test uses only part of it"
)]
#[path = "../../vmmate-d3d/src/bstats.rs"]
mod bstats;
#[path = "../../vmmate-d3d/src/d3d9/core.rs"]
mod core9;
#[allow(
    dead_code,
    reason = "a production module compiled into the test; the test uses only part of it"
)]
#[path = "../../vmmate-d3d/src/fasthash.rs"]
mod fasthash;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts pipeline statistics with it)"
)]
#[path = "../../vmmate-d3d/src/pipestats.rs"]
mod pipestats;
#[path = "../../vmmate-d3d/src/prof.rs"]
mod prof;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder reads its switch and policy)"
)]
#[path = "../../vmmate-d3d/src/readback2.rs"]
mod readback2;
#[path = "../../vmmate-d3d/src/recorder.rs"]
mod recorder;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts retired memory with it)"
)]
#[path = "../../vmmate-d3d/src/retire2.rs"]
mod retire2;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder reports long waits with it)"
)]
#[path = "../../vmmate-d3d/src/stall.rs"]
mod stall;
#[allow(
    dead_code,
    reason = "a production module compiled into the test (the recorder counts fence timeouts in it)"
)]
#[path = "../../vmmate-d3d/src/stats.rs"]
mod stats;

/// core.rs's `super::msaa_on` (vmmate-d3d's `d3d9::msaa_on`, VMMATE_D3D9_MSAA): off here.
fn msaa_on() -> bool {
    false
}

/// core.rs's `super::lock_nowait` (vmmate-d3d's `d3d9::lock_nowait`, VMMATE_D3D9_LOCK_NOWAIT):
/// off here (vmmate-d3d's d3d9 lock tests cover it).
fn lock_nowait() -> bool {
    false
}

/// core.rs's `super::keep_copies` (vmmate-d3d's `d3d9::keep_copies`,
/// VMMATE_D3D9_KEEP_COPIES, the kill switch of the copy hand-over alone): off here, so
/// system-memory copies are handed over to the executor as by default (d3d9-tables-o.md OM-5).
fn keep_copies() -> bool {
    false
}

use core9::{self as c, Core, Graveyard, ImageDesc, ImageKind, Stream, Viewport9};
use recorder::Recorder;
use std::sync::{Arc, Mutex};
use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::fvf::d3dfvf;
use vmmate_d3d9::rs::{d3drs, d3dsamp, d3dtss};
use vmmate_gpu::{ExecError, Executor};
use vmmate_gpucmd::Consumer;

type Frames = Arc<Mutex<Vec<(u32, u32, Vec<u8>)>>>;

struct Gpu {
    exec: Executor,
    consumer: Consumer,
    heap: *mut u8,
    heap_len: usize,
    frames: Frames,
}

// SAFETY: the heap pointer is the recorder's heap mapping, which outlives the kick hook.
unsafe impl Send for Gpu {}

impl Gpu {
    fn kick(&mut self) {
        // SAFETY: see `Gpu`; the producer is blocked in this kick.
        let heap = unsafe { std::slice::from_raw_parts_mut(self.heap, self.heap_len) };
        let frames = self.frames.clone();
        self.exec
            .drain_mut(&mut self.consumer, heap, &mut |f| {
                frames
                    .lock()
                    .unwrap()
                    .push((f.width, f.height, f.pixels.to_vec()))
            })
            .expect("no ring error");
    }
}

fn recorder() -> (Recorder, Frames, Arc<Mutex<Vec<ExecError>>>) {
    let mut rec = Recorder::new_host().expect("host recorder");
    let (ring, ring_len) = rec.ring_memory();
    let (heap, heap_len) = rec.heap_memory();
    // SAFETY: the ring was initialized by the recorder and outlives the hook.
    let consumer = unsafe { Consumer::attach(ring, ring_len) }.expect("consumer");
    let mut exec = Executor::system_default().expect("Metal device");
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    let frames: Frames = Arc::new(Mutex::new(Vec::new()));
    let mut gpu = Gpu {
        exec,
        consumer,
        heap,
        heap_len,
        frames: frames.clone(),
    };
    rec.set_kick(Box::new(move || gpu.kick()));
    (rec, frames, errors)
}

const W: u32 = 32;
const H: u32 = 32;

struct Dev {
    rec: Recorder,
    core: Core,
    g: Arc<Graveyard>,
    bb: Arc<c::Image>,
    frames: Frames,
    errors: Arc<Mutex<Vec<ExecError>>>,
}

impl Drop for Dev {
    /// Waits for the GPU before the recorder's ring and heap are freed (the executor's
    /// in-flight work reads them): a buffer readback completes only after all prior work.
    fn drop(&mut self) {
        let b = self.rec.create_buffer(
            vmmate_gpucmd::cmd::BufferDesc {
                size: 16,
                bind_flags: 1,
                ..Default::default()
            },
            Some(&[0u8; 16]),
        );
        let mut out = [0u8; 16];
        self.rec.readback_buffer(b, &mut out);
    }
}

impl Dev {
    fn new() -> Dev {
        let (mut rec, frames, errors) = recorder();
        let g = Arc::new(Graveyard::default());
        let bb = Arc::new(
            c::create_image(
                Some(&mut rec),
                &g,
                ImageDesc {
                    kind: ImageKind::RenderTarget,
                    d3dfmt: d3dfmt::X8R8G8B8,
                    width: W,
                    height: H,
                    depth: 1,
                    levels: 1,
                    usage: c::usage::RENDERTARGET,
                    pool: c::pool::DEFAULT,
                    samples: 1,
                    lockable: false,
                },
            )
            .unwrap(),
        );
        let mut core = Core::new(g.clone(), W, H, false);
        core.set_render_target(0, Some((bb.clone(), 0)));
        Dev {
            rec,
            core,
            g,
            bb,
            frames,
            errors,
        }
    }

    /// Presents and returns the frame as RGBA rows.
    fn frame(&mut self) -> Vec<u8> {
        self.core.present(&mut self.rec, &self.bb, 1, 0, None, true);
        self.rec.flush();
        let errs = self.errors.lock().unwrap().clone();
        assert_eq!(errs, vec![]);
        let f = self.frames.lock().unwrap().pop().expect("a frame");
        assert_eq!((f.0, f.1), (W, H));
        f.2.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0], p[3]])
            .collect()
    }

    /// SDL2's D3D9 renderer state (SDL_render_d3d.c D3D_InitRenderState + an ortho
    /// projection for the whole target).
    fn sdl2_state(&mut self) {
        let c = &mut self.core;
        c.set_fvf(d3dfvf::XYZ | d3dfvf::DIFFUSE | (1 << d3dfvf::TEXCOUNT_SHIFT));
        c.set_render_state(d3drs::ZENABLE as u32, 0);
        c.set_render_state(d3drs::CULLMODE as u32, 1);
        c.set_render_state(d3drs::LIGHTING as u32, 0);
        c.set_stage_state(0, d3dtss::COLOROP as u32, 4);
        c.set_stage_state(0, d3dtss::COLORARG1 as u32, 2);
        c.set_stage_state(0, d3dtss::COLORARG2 as u32, 0);
        c.set_stage_state(0, d3dtss::ALPHAOP as u32, 4);
        c.set_stage_state(0, d3dtss::ALPHAARG1 as u32, 2);
        c.set_stage_state(0, d3dtss::ALPHAARG2 as u32, 0);
        c.set_stage_state(1, d3dtss::COLOROP as u32, 1);
        c.set_stage_state(1, d3dtss::ALPHAOP as u32, 1);
        let mut m = c::IDENTITY;
        m[0][0] = 2.0 / W as f32;
        m[1][1] = -2.0 / H as f32;
        m[3][0] = -1.0;
        m[3][1] = 1.0;
        c.set_transform(c::ts::PROJECTION, m);
        c.set_viewport(Viewport9 {
            x: 0,
            y: 0,
            width: W,
            height: H,
            min_z: 0.0,
            max_z: 1.0,
        });
    }

    fn texture(&mut self, w: u32, h: u32, f: u32, texels: &[u8]) -> Arc<c::Image> {
        let img = Arc::new(
            c::create_image(
                Some(&mut self.rec),
                &self.g,
                ImageDesc {
                    kind: ImageKind::Texture,
                    d3dfmt: f,
                    width: w,
                    height: h,
                    depth: 1,
                    levels: 1,
                    usage: 0,
                    pool: c::pool::MANAGED,
                    samples: 1,
                    lockable: false,
                },
            )
            .unwrap(),
        );
        let (p, pitch, _) = img.lock(Some(&mut self.rec), 0, None, 0).unwrap();
        // rows of the D3D9 layout: texel rows, or block rows for DXT
        let rows = img.fmt.rows(h) as usize;
        let row = texels.len() / rows;
        assert!(row <= pitch as usize);
        for y in 0..rows {
            // SAFETY: the lock covers `rows` rows of `pitch` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    texels[y * row..].as_ptr(),
                    p.add(y * pitch as usize),
                    row,
                )
            };
        }
        img.unlock(&mut self.rec, 0, None).unwrap();
        img
    }
}

/// XYZ | DIFFUSE | TEX1 vertex (24 bytes).
fn vtx(x: f32, y: f32, color: u32, u: f32, v: f32) -> Vec<u8> {
    let mut b = Vec::new();
    for f in [x, y, 0.0] {
        b.extend_from_slice(&f.to_le_bytes());
    }
    b.extend_from_slice(&color.to_le_bytes());
    for f in [u, v] {
        b.extend_from_slice(&f.to_le_bytes());
    }
    b
}

/// A quad as two triangles (SDL2's geometry path), pixel coordinates.
fn quad(x0: f32, y0: f32, x1: f32, y1: f32, color: u32) -> Vec<u8> {
    [
        (x0, y0, 0.0, 0.0),
        (x1, y0, 1.0, 0.0),
        (x0, y1, 0.0, 1.0),
        (x0, y1, 0.0, 1.0),
        (x1, y0, 1.0, 0.0),
        (x1, y1, 1.0, 1.0),
    ]
    .iter()
    .flat_map(|&(x, y, u, v)| vtx(x, y, color, u, v))
    .collect()
}

fn px(img: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * W + x) * 4) as usize;
    img[i..i + 4].try_into().unwrap()
}

/// The element list of XYZ | DIFFUSE | TEX1, as CreateVertexDeclaration would get it.
fn xyz_diffuse_tex1() -> Vec<vmmate_d3d9::fvf::VertexElement> {
    vmmate_d3d9::fvf::from_fvf(d3dfvf::XYZ | d3dfvf::DIFFUSE | (1 << d3dfvf::TEXCOUNT_SHIFT))
}

#[test]
fn declarations_with_equal_elements_share_a_serial() {
    let a = c::Decl9::new(xyz_diffuse_tex1(), 0);
    let b = c::Decl9::new(xyz_diffuse_tex1(), 0);
    assert_eq!(a.serial, b.serial, "made again: the same input layouts");
    let mut other = xyz_diffuse_tex1();
    other[1].offset += 4;
    assert_ne!(c::Decl9::new(other, 0).serial, a.serial);
}

/// Spacewar creates and releases two vertex declarations per frame (15 DrawPrimitiveUP
/// each, games-steam.md finding 4): every declaration had a new serial, so every draw made a
/// new executor input layout that nothing destroyed (~1 MB/s at 83 fps). Equal declarations
/// made again must reuse the layouts: no executor object per draw.
#[test]
fn recreated_declarations_reuse_input_layouts() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    let frame = |d: &mut Dev| {
        for i in 0..15 {
            d.core
                .set_decl(Some(Arc::new(c::Decl9::new(xyz_diffuse_tex1(), 0))));
            let x = (i % 4) as f32 * 8.0;
            let v = quad(x - 0.5, -0.5, x + 7.5, 7.5, 0xff00_ff00);
            d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
        }
        d.frame()
    };
    frame(&mut d);
    let before = d.rec.alloc_id();
    let mut img = Vec::new();
    for _ in 0..10 {
        img = frame(&mut d);
    }
    let made = d.rec.alloc_id() - before - 1;
    assert!(
        made < 15,
        "{made} executor ids for 150 draws of re-made declarations"
    );
    assert_eq!(
        px(&img, 4, 4)[..3],
        [0, 255, 0],
        "drawn with the shared layout"
    );
    assert_eq!(px(&img, 28, 4)[..3], [0, 255, 0]);
}

#[test]
fn sdl2_fill_and_textured_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_00ff, 1.0, 0)
        .unwrap();
    // a filled rect (no texture): diffuse red; SDL subtracts half a pixel itself
    let v = quad(-0.5, -0.5, 7.5, 7.5, 0xffff_0000);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    // a 2x2 texture copied 1:1 at (16,16), modulated by white
    let tex = d.texture(
        2,
        2,
        d3dfmt::A8R8G8B8,
        &[
            0, 0, 255, 255, 0, 255, 0, 255, // BGRA: red, green
            255, 0, 0, 255, 255, 255, 255, 255, // blue, white
        ],
    );
    d.core.set_texture(0, Some(tex));
    d.core.set_sampler_state(0, d3dsamp::MINFILTER as u32, 1);
    d.core.set_sampler_state(0, d3dsamp::MAGFILTER as u32, 1);
    let v = quad(15.5, 15.5, 17.5, 17.5, 0xffff_ffff);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 0, 0), [255, 0, 0, 255]);
    assert_eq!(px(&img, 7, 7), [255, 0, 0, 255]);
    assert_eq!(px(&img, 8, 8), [0, 0, 255, 255], "outside the rect: clear");
    assert_eq!(px(&img, 16, 16), [255, 0, 0, 255]);
    assert_eq!(px(&img, 17, 16), [0, 255, 0, 255]);
    assert_eq!(px(&img, 16, 17), [0, 0, 255, 255]);
    assert_eq!(px(&img, 17, 17), [255, 255, 255, 255]);
    assert_eq!(px(&img, 18, 16), [0, 0, 255, 255]);
    assert_eq!(d.core.stats.draws, 2);
}

#[test]
fn vertex_buffer_fans_and_indexed_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    // a fan over a vertex buffer: quad (0,0)-(16,16) green
    let corners = [(-0.5, -0.5), (15.5, -0.5), (15.5, 15.5), (-0.5, 15.5)];
    let data: Vec<u8> = corners
        .iter()
        .flat_map(|&(x, y)| vtx(x, y, 0xff00_ff00, 0.0, 0.0))
        .collect();
    let vb =
        Arc::new(c::create_buffer(Some(&mut d.rec), &d.g, data.len() as u32, 0, 0, 0, 0).unwrap());
    let p = vb.lock(&mut d.rec, 0, 0, 0).unwrap();
    // SAFETY: the lock covers the whole buffer.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
    vb.unlock(&mut d.rec).unwrap();
    d.core.streams[0] = Stream {
        buffer: Some(vb.clone()),
        offset: 0,
        stride: 24,
    };
    d.core.draw(&mut d.rec, 6, 0, 2).unwrap();
    // indexed: the same 4 vertices, offset by base vertex, as a list into the right half
    let shifted: Vec<u8> = corners
        .iter()
        .flat_map(|&(x, y)| vtx(x + 16.0, y + 16.0, 0xff00_00ff, 0.0, 0.0))
        .collect();
    let mut both = data.clone();
    both.extend_from_slice(&shifted);
    let vb2 =
        Arc::new(c::create_buffer(Some(&mut d.rec), &d.g, both.len() as u32, 0, 0, 0, 0).unwrap());
    let p = vb2.lock(&mut d.rec, 0, 0, 0).unwrap();
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(both.as_ptr(), p, both.len()) };
    vb2.unlock(&mut d.rec).unwrap();
    let idx: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let ib =
        Arc::new(c::create_buffer(Some(&mut d.rec), &d.g, 12, 0, 0, 0, d3dfmt::INDEX16).unwrap());
    let p = ib.lock(&mut d.rec, 0, 0, 0).unwrap();
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(idx.as_ptr(), p, idx.len()) };
    ib.unlock(&mut d.rec).unwrap();
    d.core.streams[0].buffer = Some(vb2);
    d.core.indices = Some(ib);
    d.core.draw_indexed(&mut d.rec, 4, 4, 0, 2).unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 0, 0), [0, 255, 0, 255]);
    assert_eq!(px(&img, 15, 15), [0, 255, 0, 255]);
    assert_eq!(px(&img, 16, 16), [0, 0, 255, 255]);
    assert_eq!(px(&img, 31, 31), [0, 0, 255, 255]);
    assert_eq!(px(&img, 20, 5), [0, 0, 0, 255]);
}

#[test]
fn partial_clears_respect_rects_and_viewport() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    d.core
        .clear(
            &mut d.rec,
            &[[4, 4, 8, 8]],
            c::clear::TARGET,
            0xffff_ffff,
            1.0,
            0,
        )
        .unwrap();
    d.core.set_viewport(Viewport9 {
        x: 16,
        y: 0,
        width: 16,
        height: 8,
        min_z: 0.0,
        max_z: 1.0,
    });
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xffff_0000, 1.0, 0)
        .unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 3, 3), [0, 0, 0, 255]);
    assert_eq!(px(&img, 4, 4), [255, 255, 255, 255]);
    assert_eq!(px(&img, 7, 7), [255, 255, 255, 255]);
    assert_eq!(px(&img, 8, 8), [0, 0, 0, 255]);
    assert_eq!(px(&img, 16, 0), [255, 0, 0, 255]);
    assert_eq!(px(&img, 31, 7), [255, 0, 0, 255]);
    assert_eq!(px(&img, 31, 8), [0, 0, 0, 255]);
}

#[test]
fn render_target_readback_and_dxt_upload() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff10_2030, 1.0, 0)
        .unwrap();
    // a DXT1 4x4 texture: solid white block, drawn 4x4 at (0,0)
    let tex = d.texture(4, 4, d3dfmt::DXT1, &[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
    d.core.set_texture(0, Some(tex));
    let v = quad(-0.5, -0.5, 3.5, 3.5, 0xff80_8080);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    // read the render target back through a SYSTEMMEM surface (GetRenderTargetData)
    let sys = c::create_image(
        None,
        &d.g,
        ImageDesc {
            kind: ImageKind::Offscreen,
            d3dfmt: d3dfmt::X8R8G8B8,
            width: W,
            height: H,
            depth: 1,
            levels: 1,
            usage: 0,
            pool: c::pool::SYSTEMMEM,
            samples: 1,
            lockable: false,
        },
    )
    .unwrap();
    d.bb.read_into(&mut d.rec, 0, &sys, 0).unwrap();
    let (p, pitch, _) = sys.lock(None, 0, None, c::lock::READONLY).unwrap();
    // SAFETY: the lock covers H rows of `pitch` bytes.
    let row0 = unsafe { std::slice::from_raw_parts(p, pitch as usize) };
    assert_eq!(
        &row0[0..3],
        &[0x80, 0x80, 0x80],
        "BGR of the modulated DXT texel"
    );
    assert_eq!(&row0[16..19], &[0x30, 0x20, 0x10], "the clear colour");
}

/// Shaders larger than the inline limit travel through the upload heap.
#[test]
fn large_shaders_arrive_intact() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_dxbc::ShaderKind;
    use vmmate_dxbc::asm::*;
    let mut d = Dev::new();
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.ins("dcl_output", &[o(0, "xyzw")]);
    a.full("dcl_temps", 0, &[], &[], &[1]);
    for i in 0..600 {
        a.ins("mov", &[r(0, "xyzw"), Opnd::immf([i as f32; 4])]);
    }
    a.ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]).ins("ret", &[]);
    let dxbc = shader(
        &[Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    );
    assert!(dxbc.len() > 8192, "{}", dxbc.len());
    d.rec
        .create_shader(vmmate_gpucmd::cmd::ShaderStage::Pixel, &dxbc);
    d.rec.flush();
    assert_eq!(d.errors.lock().unwrap().clone(), vec![]);
}

/// D3D9's default culling (D3DCULL_CCW) keeps triangles that are clockwise on screen and
/// drops counter-clockwise ones.
#[test]
fn default_culling_keeps_clockwise_triangles() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core.set_render_state(d3drs::CULLMODE as u32, 3); // CCW (D3D9 default)
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    // left: clockwise on screen (top-left, top-right, bottom-left), red
    let cw: Vec<u8> = [(0.0, 0.0), (15.0, 0.0), (0.0, 31.0)]
        .iter()
        .flat_map(|&(x, y)| vtx(x, y, 0xffff_0000, 0.0, 0.0))
        .collect();
    d.core.draw_up(&mut d.rec, 4, 1, &cw, 24).unwrap();
    // right: counter-clockwise on screen (top-left, bottom-left, top-right), green
    let ccw: Vec<u8> = [(16.0, 0.0), (16.0, 31.0), (31.0, 0.0)]
        .iter()
        .flat_map(|&(x, y)| vtx(x, y, 0xff00_ff00, 0.0, 0.0))
        .collect();
    d.core.draw_up(&mut d.rec, 4, 1, &ccw, 24).unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 2, 2), [255, 0, 0, 255], "clockwise drawn");
    assert_eq!(px(&img, 18, 2), [0, 0, 0, 255], "counter-clockwise culled");
}

/// User clip planes with the fixed function: planes are in world space (identity world
/// and view here, the projection maps pixels); -x + 16 >= 0 keeps the left half.
#[test]
fn fixed_function_user_clip_planes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    d.core.clip_planes[0] = [-1.0, 0.0, 0.0, 16.0];
    d.core.clip_planes_changed();
    d.core.set_render_state(d3drs::CLIPPLANEENABLE as u32, 1);
    let v = quad(-0.5, -0.5, 31.5, 31.5, 0xffff_0000);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    // disabled again: a later band at the bottom is not clipped
    d.core.set_render_state(d3drs::CLIPPLANEENABLE as u32, 0);
    let v = quad(-0.5, 23.5, 31.5, 31.5, 0xff00_ff00);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 4, 4), [255, 0, 0, 255], "inside the plane");
    assert_eq!(px(&img, 28, 4), [0, 0, 0, 255], "clipped");
    assert_eq!(px(&img, 28, 28), [0, 255, 0, 255], "plane disabled");
}

/// D3DUSAGE_DYNAMIC vertex buffers live in place (protocol 1.4): DISCARD renames (the
/// draw before keeps its data), NOOVERWRITE writes into the region in use.
#[test]
fn dynamic_buffers_discard_and_nooverwrite() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    let vb = Arc::new(
        c::create_buffer(
            Some(&mut d.rec),
            &d.g,
            8192,
            c::usage::DYNAMIC | c::usage::WRITEONLY,
            c::pool::DEFAULT,
            0,
            0,
        )
        .unwrap(),
    );
    assert!(vb.data.lock().unwrap().dynamic.is_some(), "kept in place");
    let put = |d: &mut Dev, off: u32, flags: u32, v: &[u8]| {
        let p = vb.lock(&mut d.rec, off, v.len() as u32, flags).unwrap();
        // SAFETY: the lock covers v.len() bytes.
        unsafe { std::ptr::copy_nonoverlapping(v.as_ptr(), p, v.len()) };
        vb.unlock(&mut d.rec).unwrap();
    };
    d.core.streams[0] = Stream {
        buffer: Some(vb.clone()),
        offset: 0,
        stride: 24,
    };
    put(
        &mut d,
        0,
        c::lock::DISCARD,
        &quad(-0.5, -0.5, 7.5, 7.5, 0xffff_0000),
    );
    d.core.draw(&mut d.rec, 4, 0, 2).unwrap();
    put(
        &mut d,
        0,
        c::lock::DISCARD,
        &quad(23.5, -0.5, 31.5, 7.5, 0xff00_ff00),
    );
    d.core.draw(&mut d.rec, 4, 0, 2).unwrap();
    let blue = quad(-0.5, 23.5, 7.5, 31.5, 0xff00_00ff);
    put(&mut d, 6 * 24, c::lock::NOOVERWRITE, &blue);
    d.core.draw(&mut d.rec, 4, 6, 2).unwrap();
    let img = d.frame();
    assert_eq!(
        px(&img, 2, 2),
        [255, 0, 0, 255],
        "the first draw kept its data"
    );
    assert_eq!(px(&img, 28, 2), [0, 255, 0, 255]);
    assert_eq!(px(&img, 2, 28), [0, 0, 255, 255]);
    assert_eq!(px(&img, 16, 16), [0, 0, 0, 255]);
}

/// Instancing (SetStreamSourceFreq): stream 0 one quad, stream 1 a colour per instance;
/// three instances over the same band, the last (blue) on top.
#[test]
fn stream_frequency_instancing() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    let el = |stream, ty, usage| VertexElement {
        stream,
        offset: 0,
        ty,
        method: 0,
        usage,
        usage_index: 0,
    };
    d.core.set_decl(Some(Arc::new(c::Decl9::new(
        vec![el(0, decltype::FLOAT3, 0), el(1, decltype::D3DCOLOR, 10)],
        0,
    ))));
    let mk = |d: &mut Dev, bytes: &[u8], index: u32| {
        let b = Arc::new(
            c::create_buffer(
                Some(&mut d.rec),
                &d.g,
                bytes.len() as u32,
                0,
                c::pool::MANAGED,
                0,
                index,
            )
            .unwrap(),
        );
        let p = b.lock(&mut d.rec, 0, 0, 0).unwrap();
        // SAFETY: the whole buffer.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
        b.unlock(&mut d.rec).unwrap();
        b
    };
    let pos: Vec<u8> = [(-0.5f32, -0.5f32), (31.5, -0.5), (31.5, 7.5), (-0.5, 7.5)]
        .iter()
        .flat_map(|&(x, y)| [x, y, 0.0f32])
        .flat_map(f32::to_le_bytes)
        .collect();
    let colors: Vec<u8> = [0xffff_0000u32, 0xff00_ff00, 0xff00_00ff]
        .iter()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    let idx: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let vb0 = mk(&mut d, &pos, 0);
    let vb1 = mk(&mut d, &colors, 0);
    let ib = mk(&mut d, &idx, d3dfmt::INDEX16);
    d.core.streams[0] = Stream {
        buffer: Some(vb0),
        offset: 0,
        stride: 12,
    };
    d.core.streams[1] = Stream {
        buffer: Some(vb1),
        offset: 0,
        stride: 4,
    };
    d.core.indices = Some(ib);
    d.core.stream_freq[0] = c::stream_freq::INDEXEDDATA | 3;
    d.core.stream_freq[1] = c::stream_freq::INSTANCEDATA | 1;
    d.core.draw_indexed(&mut d.rec, 4, 0, 0, 2).unwrap();
    d.core.stream_freq = [1; 16];
    let img = d.frame();
    assert_eq!(px(&img, 4, 4), [0, 0, 255, 255], "instance 2 drawn last");
    assert_eq!(px(&img, 4, 20), [0, 0, 0, 255]);
}

/// StretchRect with scaling: a 2x2 render target stretched point-sampled over 16x16.
#[test]
fn stretch_rect_scales() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    let rt = Arc::new(
        c::create_image(
            Some(&mut d.rec),
            &d.g,
            ImageDesc {
                kind: ImageKind::RenderTarget,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 2,
                height: 2,
                depth: 1,
                levels: 1,
                usage: c::usage::RENDERTARGET,
                pool: c::pool::DEFAULT,
                samples: 1,
                lockable: false,
            },
        )
        .unwrap(),
    );
    d.core.set_render_target(0, Some((rt.clone(), 0)));
    d.core.set_viewport(Viewport9 {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        min_z: 0.0,
        max_z: 1.0,
    });
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xffff_0000, 1.0, 0)
        .unwrap();
    d.core
        .clear(
            &mut d.rec,
            &[[1, 0, 2, 2]],
            c::clear::TARGET,
            0xff00_ff00,
            1.0,
            0,
        )
        .unwrap();
    d.core.set_render_target(0, Some((d.bb.clone(), 0)));
    let bb = d.bb.clone();
    d.core
        .stretch_rect(
            &mut d.rec,
            (&rt, 0, [0, 0, 2, 2]),
            (&bb, 0, [0, 0, 16, 16]),
            false,
        )
        .unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 3, 3), [255, 0, 0, 255]);
    assert_eq!(px(&img, 12, 3), [0, 255, 0, 255]);
    assert_eq!(px(&img, 20, 20), [0, 0, 0, 255], "outside the destination");
}

/// Point lists: D3DRS_POINTSIZE 8 and point sprites over a 2x2 texture (point-sampled):
/// the 8x8 square shows the four texels as quadrants (texture coordinates are the point
/// coordinate, origin top left).
#[test]
fn point_size_and_sprites() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    let tex = d.texture(
        2,
        2,
        d3dfmt::A8R8G8B8,
        &[
            0, 0, 255, 255, 0, 255, 0, 255, // BGRA: red, green
            255, 0, 0, 255, 255, 255, 255, 255, // blue, white
        ],
    );
    d.core.set_texture(0, Some(tex));
    d.core.set_sampler_state(0, d3dsamp::MINFILTER as u32, 1);
    d.core.set_sampler_state(0, d3dsamp::MAGFILTER as u32, 1);
    d.core
        .set_render_state(d3drs::POINTSIZE as u32, 8.0f32.to_bits());
    d.core.set_render_state(d3drs::POINTSPRITEENABLE as u32, 1);
    // one point centred on pixel boundary (16, 16): covers pixels 12..20
    let v = vtx(15.5, 15.5, 0xffff_ffff, 0.0, 0.0);
    d.core.draw_up(&mut d.rec, 1, 1, &v, 24).unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 13, 13), [255, 0, 0, 255], "top left texel");
    assert_eq!(px(&img, 18, 13), [0, 255, 0, 255], "top right texel");
    assert_eq!(px(&img, 13, 18), [0, 0, 255, 255], "bottom left texel");
    assert_eq!(px(&img, 18, 18), [255, 255, 255, 255], "bottom right texel");
    assert_eq!(px(&img, 10, 16), [0, 0, 0, 255], "outside the point");
}

/// sRGB: D3DSAMP_SRGBTEXTURE reads 0x80 as linear ~0x37; with D3DRS_SRGBWRITEENABLE too
/// the value goes back to ~0x80. ColorFill fills a rectangle only.
#[test]
fn srgb_reads_and_writes_and_color_fill_rect() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    d.core
        .clear(&mut d.rec, &[], c::clear::TARGET, 0xff00_0000, 1.0, 0)
        .unwrap();
    let tex = d.texture(1, 1, d3dfmt::A8R8G8B8, &[0x80, 0x80, 0x80, 0xff]);
    d.core.set_texture(0, Some(tex));
    d.core.set_sampler_state(0, d3dsamp::SRGBTEXTURE as u32, 1);
    let v = quad(-0.5, -0.5, 7.5, 7.5, 0xffff_ffff);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    d.core.set_render_state(d3drs::SRGBWRITEENABLE as u32, 1);
    let v = quad(7.5, -0.5, 15.5, 7.5, 0xffff_ffff);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    d.core.set_render_state(d3drs::SRGBWRITEENABLE as u32, 0);
    let bb = d.bb.clone();
    d.core
        .color_fill(&mut d.rec, &bb, 0, Some([16, 16, 24, 24]), 0xff00_ff00)
        .unwrap();
    let img = d.frame();
    let near = |got: [u8; 4], want: u8| got[..3].iter().all(|c| c.abs_diff(want) <= 2);
    assert!(
        near(px(&img, 2, 2), 0x37),
        "sRGB read: {:?}",
        px(&img, 2, 2)
    );
    assert!(
        near(px(&img, 10, 2), 0x80),
        "sRGB round trip: {:?}",
        px(&img, 10, 2)
    );
    assert_eq!(px(&img, 20, 20), [0, 255, 0, 255], "filled rect");
    assert_eq!(px(&img, 26, 20), [0, 0, 0, 255], "outside the rect");
}

/// D3D9 lets the depth buffer be larger than the render target (d3d9-tables-o.md OD-1): the
/// pass covers the target.
#[test]
fn depth_buffer_larger_than_render_target() {
    vmmate_gpulock::gpu_test_guard!();
    let mut d = Dev::new();
    d.sdl2_state();
    let mk = |d: &mut Dev, kind, f, w, usage| {
        Arc::new(
            c::create_image(
                Some(&mut d.rec),
                &d.g,
                ImageDesc {
                    kind,
                    d3dfmt: f,
                    width: w,
                    height: w,
                    depth: 1,
                    levels: 1,
                    usage,
                    pool: c::pool::DEFAULT,
                    samples: 1,
                    lockable: false,
                },
            )
            .unwrap(),
        )
    };
    let rt = mk(
        &mut d,
        ImageKind::RenderTarget,
        d3dfmt::A8R8G8B8,
        16,
        c::usage::RENDERTARGET,
    );
    let ds = mk(
        &mut d,
        ImageKind::DepthStencil,
        d3dfmt::D24S8,
        64,
        c::usage::DEPTHSTENCIL,
    );
    d.core.set_render_target(0, Some((rt.clone(), 0)));
    d.core.set_depth_stencil(Some((ds, 0)));
    d.core.set_render_state(d3drs::ZENABLE as u32, 1);
    d.core.set_viewport(Viewport9 {
        x: 0,
        y: 0,
        width: 16,
        height: 16,
        min_z: 0.0,
        max_z: 1.0,
    });
    d.core
        .clear(
            &mut d.rec,
            &[],
            c::clear::TARGET | c::clear::ZBUFFER,
            0xff00_ffff,
            1.0,
            0,
        )
        .unwrap();
    let v = quad(-0.5, -0.5, 7.5, 7.5, 0xffff_0000);
    d.core.draw_up(&mut d.rec, 4, 2, &v, 24).unwrap();
    d.core.set_render_target(0, Some((d.bb.clone(), 0)));
    d.core.set_depth_stencil(None);
    let bb = d.bb.clone();
    d.core
        .stretch_rect(
            &mut d.rec,
            (&rt, 0, [0, 0, 16, 16]),
            (&bb, 0, [0, 0, 16, 16]),
            false,
        )
        .unwrap();
    let img = d.frame();
    assert_eq!(px(&img, 2, 2), [255, 0, 0, 255], "drawn with depth");
    assert_eq!(px(&img, 12, 12), [0, 255, 255, 255], "cleared");
}

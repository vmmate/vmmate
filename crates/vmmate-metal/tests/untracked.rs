//! G1 GPU-UNTRACKED (docs/designs/gpu-untracked.md section 5): untracked resources ordered by
//! the dependency engine, checked on the GPU under Metal's debug layer. Each case repeats with a
//! slow producer, so a missing wait shows up as a wrong value.
//! Gate line: cargo test -p vmmate-metal -p vmmate-d3d9 -- --test-threads=1 (run alone:
//! scripts/with-lock.sh gpu-tests cargo test -p vmmate-metal --test untracked -- --test-threads=1).
#![cfg(target_os = "macos")]

use std::ffi::c_void;
use vmmate_metal::untracked::{Hazards, stores};
use vmmate_metal::*;

const ITER: u32 = 50;
const SIZE: u32 = 512;
const SPIN: u32 = 4000;

const MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; float val; };
float slow(float v, uint spin) {
    float acc = 0;
    for (uint i = 0; i < spin; i++) { acc += sin(acc + float(i)); }
    return acc > 1e30 ? acc : v;
}
vertex V vs_full(uint vid [[vertex_id]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    V o; o.pos = float4(p * 2 - 1, 0, 1); o.val = 0; return o;
}
vertex V vs_read(uint vid [[vertex_id]], device const float *src [[buffer(0)]]) {
    float2 p = float2((vid << 1) & 2, vid & 2);
    V o; o.pos = float4(p * 2 - 1, 0, 1); o.val = src[0]; return o;
}
fragment float4 fs_fill(constant float &v [[buffer(0)]], constant uint &spin [[buffer(1)]]) {
    return float4(slow(v, spin));
}
fragment float4 fs_sample(V in [[stage_in]], texture2d<float> t [[texture(0)]],
                          device float *out [[buffer(0)]], constant uint &i [[buffer(1)]],
                          constant uint &spin [[buffer(2)]]) {
    // the read's coordinate depends on the spin: it happens after it
    uint c = 7 + uint(slow(0, spin));
    float v = t.read(uint2(c, c)).x;
    if (uint(in.pos.x) == 0 && uint(in.pos.y) == 0) { out[i] = v; }
    return float4(v);
}
fragment float4 fs_store(V in [[stage_in]], device float *out [[buffer(0)]],
                         constant float &v [[buffer(1)]], constant uint &spin [[buffer(2)]]) {
    float x = slow(v, spin);
    if (uint(in.pos.x) == 0 && uint(in.pos.y) == 0) { out[0] = x; }
    return float4(x);
}
fragment float4 fs_pass(V in [[stage_in]], device float *out [[buffer(0)]],
                        constant uint &i [[buffer(1)]]) {
    if (uint(in.pos.x) == 0 && uint(in.pos.y) == 0) { out[i] = in.val; }
    return float4(in.val);
}
kernel void cs_fill(device float *dst [[buffer(0)]], constant float &v [[buffer(1)]],
                    constant uint &spin [[buffer(2)]], uint id [[thread_position_in_grid]]) {
    dst[id] = slow(v, spin);
}
kernel void cs_add(device float *dst [[buffer(0)]], device const float *src [[buffer(1)]],
                   constant uint &i [[buffer(2)]], uint id [[thread_position_in_grid]]) {
    if (id == 0) { dst[i] = src[0] + 1; }
}
kernel void cs_inc(device float *x [[buffer(0)]], uint id [[thread_position_in_grid]]) {
    if (id == 0) { x[0] = x[0] + 1; }
}
kernel void cs_tex(device float *dst [[buffer(0)]], texture2d<float> t [[texture(0)]],
                   constant uint &i [[buffer(1)]], uint id [[thread_position_in_grid]]) {
    if (id == 0) { dst[i] = t.read(uint2(SIZE_M1, SIZE_M1)).x; }
}
kernel void cs_sum(device uint *dst [[buffer(0)]], device const ulong *vis [[buffer(1)]],
                   constant uint &i [[buffer(2)]], uint id [[thread_position_in_grid]]) {
    if (id == 0) { dst[i] = uint(vis[0] + vis[1]); }
}
"#;

struct Rig {
    dev: Device,
    queue: Queue,
    lib: Library,
}

fn rig() -> Rig {
    static DEBUG: std::sync::Once = std::sync::Once::new();
    // SAFETY: set before the first Metal device of this test binary, with one test thread.
    DEBUG.call_once(|| unsafe { std::env::set_var("MTL_DEBUG_LAYER", "1") });
    let dev = Device::system_default().expect("Metal device");
    let queue = dev.new_queue().expect("queue");
    assert!(queue.enable_untracked());
    let lib = dev
        .compile(&MSL.replace("SIZE_M1", &(SIZE - 1).to_string()))
        .expect("msl");
    Rig { dev, queue, lib }
}

impl Rig {
    fn f(&self, name: &str) -> Function {
        self.lib.function(name).expect(name)
    }

    fn render(&self, vs: &str, fs: &str, stores: u8) -> RenderPipeline {
        let (v, f) = (self.f(vs), self.f(fs));
        let p = self
            .dev
            .new_render_pipeline(&PipelineDesc {
                vertex: &v,
                fragment: Some(&f),
                colors: &[Some(PixelFormat::R32Float)],
                depth: None,
                blend: &[],
                alpha_to_coverage: false,
                samples: 1,
                input_primitive: None,
                attributes: &[],
                layouts: &[],
            })
            .expect("pipeline");
        p.set_stage_stores(stores);
        p
    }

    fn kernel(&self, name: &str) -> ComputePipeline {
        self.dev.new_compute_pipeline(&self.f(name)).expect(name)
    }

    fn target(&self, size: u32) -> Texture {
        self.dev
            .new_texture_ordered(&TextureDesc {
                ty: TextureType::D2,
                format: PixelFormat::R32Float,
                width: size,
                height: size,
                depth: 1,
                levels: 1,
                slices: 1,
                samples: 1,
                usage: TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ,
                storage: StorageMode::Private,
                cpu_optimized: false,
            })
            .expect("texture")
    }

    fn buffer(&self, floats: usize) -> Buffer {
        self.dev
            .new_buffer_ordered(floats * 4, Hazards::Ordered)
            .expect("buffer")
    }
}

fn floats(b: &Buffer, n: usize) -> Vec<f32> {
    let mut out = vec![0u8; n * 4];
    b.read(0, &mut out).unwrap();
    out.chunks(4)
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn pass<'a>(t: &'a Texture, load: Load) -> [Option<ColorTarget<'a>>; 1] {
    [Some(ColorTarget {
        texture: t,
        load,
        layers: Layers::SINGLE,
    })]
}

/// A full-screen pass into `t` filling it with `v` slowly.
fn fill(cb: &mut CommandBuffer, p: &RenderPipeline, t: &Texture, v: f32, load: Load) {
    let colors = pass(t, load);
    let e = cb.render_pass(&RenderPass::colors(&colors));
    e.set_pipeline(p);
    e.set_fragment_bytes(0, &v.to_le_bytes());
    e.set_fragment_bytes(1, &SPIN.to_le_bytes());
    e.draw(Primitive::Triangle, 0, 3, 1, 0);
}

fn finish(mut cb: CommandBuffer) {
    cb.commit();
    cb.wait().expect("command buffer");
}

/// (1) RAW: a pass renders T, the next samples it at the fragment stage.
#[test]
fn raw_render_then_fragment_sample() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (fillp, sample) = (
        r.render("vs_full", "fs_fill", stores::NONE),
        r.render("vs_full", "fs_sample", stores::FRAGMENT),
    );
    let (t, dummy, out) = (r.target(SIZE), r.target(8), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        fill(&mut cb, &fillp, &t, i as f32 + 1.0, Load::DontCare);
        let colors = pass(&dummy, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&sample);
        e.set_fragment_texture(0, &t);
        e.set_fragment_buffer(0, &out, 0);
        e.set_fragment_bytes(1, &i.to_le_bytes());
        e.set_fragment_bytes(2, &0u32.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (2) RAW: a pass writes a buffer from its fragment shader, the next reads it at the vertex stage.
#[test]
fn raw_fragment_store_then_vertex_read() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let store = r.render("vs_full", "fs_store", stores::FRAGMENT);
    let read = r.render("vs_read", "fs_pass", stores::FRAGMENT);
    let (dummy, u, out) = (r.target(SIZE), r.buffer(1), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        let colors = pass(&dummy, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&store);
        e.set_fragment_buffer(0, &u, 0);
        e.set_fragment_bytes(1, &(i as f32 + 1.0).to_le_bytes());
        e.set_fragment_bytes(2, &SPIN.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&read);
        e.set_vertex_buffer(0, &u, 0);
        e.set_fragment_buffer(0, &out, 0);
        e.set_fragment_bytes(1, &i.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (3) WAR: a slow pass samples T; the next pass renders into T; the first sees the old T.
#[test]
fn war_sample_then_render() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (fillp, sample) = (
        r.render("vs_full", "fs_fill", stores::NONE),
        r.render("vs_full", "fs_sample", stores::FRAGMENT),
    );
    let (t, dummy, out) = (r.target(16), r.target(SIZE), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        fill(&mut cb, &fillp, &t, i as f32 + 1.0, Load::DontCare);
        let colors = pass(&dummy, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&sample);
        e.set_fragment_texture(0, &t);
        e.set_fragment_buffer(0, &out, 0);
        e.set_fragment_bytes(1, &i.to_le_bytes());
        e.set_fragment_bytes(2, &SPIN.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
        let colors = pass(&t, Load::Clear([-7.0; 4]));
        cb.render_pass(&RenderPass::colors(&colors));
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (4) WAW: a slow pass and a fast pass draw the same target; the last one wins.
#[test]
fn waw_last_pass_wins() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let fillp = r.render("vs_full", "fs_fill", stores::NONE);
    let tex = r.kernel("cs_tex");
    let (t, out) = (r.target(SIZE), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        fill(&mut cb, &fillp, &t, -1.0, Load::DontCare);
        let colors = pass(&t, Load::Clear([i as f64 + 1.0; 4]));
        cb.render_pass(&RenderPass::colors(&colors));
        let c = cb.compute();
        c.set_pipeline(&tex);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_texture(0, &t);
        c.set_bytes(1, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (5) A dispatch writes a buffer; a draw reads it at the vertex stage.
#[test]
fn compute_write_then_vertex_read() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (cfill, read) = (
        r.kernel("cs_fill"),
        r.render("vs_read", "fs_pass", stores::FRAGMENT),
    );
    let (vb, dummy, out) = (r.buffer(1 << 16), r.target(8), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        let c = cb.compute();
        c.set_pipeline(&cfill);
        c.set_buffer(0, &vb, 0).unwrap();
        c.set_bytes(1, &(i as f32 + 1.0).to_le_bytes()).unwrap();
        c.set_bytes(2, &(SPIN / 4).to_le_bytes()).unwrap();
        c.dispatch((1 << 10, 1, 1), (64, 1, 1));
        let colors = pass(&dummy, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&read);
        e.set_vertex_buffer(0, &vb, 0);
        e.set_fragment_buffer(0, &out, 0);
        e.set_fragment_bytes(1, &i.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (6) A blit upload feeds a vertex buffer; A -> B -> C copies in one blit encoder split.
#[test]
fn blit_upload_and_chained_copies() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let read = r.render("vs_read", "fs_pass", stores::FRAGMENT);
    let n = 4 << 20;
    let (a, b, c) = (r.buffer(n), r.buffer(n), r.buffer(n));
    let (dummy, out) = (r.target(8), r.buffer(ITER as usize));
    let staging = r.dev.new_buffer(n * 4).unwrap();
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        let byte = (i % 250 + 1) as u8;
        let e = cb.blit();
        e.fill_buffer(&a, 0, n * 4, byte).unwrap();
        e.copy_buffer(&a, 0, &b, 0, n * 4).unwrap();
        e.copy_buffer(&b, 0, &c, 0, n * 4).unwrap();
        let colors = pass(&dummy, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&read);
        e.set_vertex_buffer(0, &c, n * 4 - 4);
        e.set_fragment_buffer(0, &out, 0);
        e.set_fragment_bytes(1, &i.to_le_bytes());
        e.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER)
        .map(|i| f32::from_le_bytes([(i % 250 + 1) as u8; 4]))
        .collect();
    assert_eq!(floats(&out, ITER as usize), want);
    // the upload: CPU bytes -> staging -> vertex buffer -> draw
    staging.write(0, &5.5f32.to_le_bytes()).unwrap();
    let mut cb = r.queue.command_buffer();
    cb.blit()
        .copy_buffer(&staging, 0, &a, n * 4 - 4, 4)
        .unwrap();
    let colors = pass(&dummy, Load::DontCare);
    let e = cb.render_pass(&RenderPass::colors(&colors));
    e.set_pipeline(&read);
    e.set_vertex_buffer(0, &a, n * 4 - 4);
    e.set_fragment_buffer(0, &out, 0);
    e.set_fragment_bytes(1, &0u32.to_le_bytes());
    e.draw(Primitive::Triangle, 0, 3, 1, 0);
    finish(cb);
    assert_eq!(floats(&out, 1)[0], 5.5);
}

/// (7) Dependent dispatches in one compute encoder (memory barriers between them).
#[test]
fn dispatch_chain_in_one_encoder() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (cfill, add) = (r.kernel("cs_fill"), r.kernel("cs_add"));
    let (x, out) = (r.buffer(1 << 16), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    let c = cb.compute();
    for i in 0..ITER {
        c.set_pipeline(&cfill);
        c.set_buffer(0, &x, 0).unwrap();
        c.set_bytes(1, &(i as f32).to_le_bytes()).unwrap();
        c.set_bytes(2, &(SPIN / 4).to_le_bytes()).unwrap();
        c.dispatch((1 << 10, 1, 1), (64, 1, 1));
        c.set_pipeline(&add);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_buffer(1, &x, 0).unwrap();
        c.set_bytes(2, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (8) A disjoint-writes visibility buffer: two passes count into their own slots, a dispatch
/// sums them, a third pass reuses slot 0 after the sum, and a second sum sees it.
#[test]
fn visibility_buffer_across_passes() {
    vmmate_gpulock::gpu_test_guard!();
    let px = 64 * 64;
    let want: Vec<u32> = (0..ITER).flat_map(|_| [3 * px, 5 * px]).collect();
    assert_eq!(visibility_case(false), want, "tracked control");
    assert_eq!(visibility_case(true), want, "untracked");
}

fn visibility_case(untracked: bool) -> Vec<u32> {
    let r = rig();
    let fillp = r.render("vs_full", "fs_fill", stores::NONE);
    let sum = r.kernel("cs_sum");
    let (vis, out) = if untracked {
        (
            r.dev.new_buffer_ordered(16, Hazards::Disjoint).unwrap(),
            r.dev
                .new_buffer_ordered(ITER as usize * 8, Hazards::Ordered)
                .unwrap(),
        )
    } else {
        (
            r.dev.new_buffer(16).unwrap(),
            r.dev.new_buffer(ITER as usize * 8).unwrap(),
        )
    };
    let plain = (!untracked).then(|| r.dev.new_queue().unwrap());
    let queue = plain.as_ref().unwrap_or(&r.queue);
    let t = r.target(64);
    let mut cb = queue.command_buffer();
    cb.set_visibility_buffer(Some(&vis));
    let draw = |cb: &mut CommandBuffer, slot: usize, n: u32| {
        let colors = pass(&t, Load::DontCare);
        let e = cb.render_pass(&RenderPass::colors(&colors));
        e.set_pipeline(&fillp);
        e.set_fragment_bytes(0, &1f32.to_le_bytes());
        e.set_fragment_bytes(1, &(SPIN / 8).to_le_bytes());
        e.set_visibility_result_mode(VisibilityMode::Counting, slot * 8);
        for _ in 0..n {
            e.draw(Primitive::Triangle, 0, 3, 1, 0);
        }
    };
    let summed = |cb: &mut CommandBuffer, i: u32| {
        let c = cb.compute();
        c.set_pipeline(&sum);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_buffer(1, &vis, 0).unwrap();
        c.set_bytes(2, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
    };
    for i in 0..ITER {
        draw(&mut cb, 0, 1);
        draw(&mut cb, 1, 2);
        summed(&mut cb, 2 * i);
        draw(&mut cb, 0, 3);
        summed(&mut cb, 2 * i + 1);
    }
    finish(cb);
    let mut raw = vec![0u8; ITER as usize * 8];
    out.read(0, &mut raw).unwrap();
    raw.chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// (9) 3000 dependent encoders over the 1024-slot ring, across 40 command buffers.
#[test]
fn fence_ring_wraps() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let inc = r.kernel("cs_inc");
    let x = r.buffer(1);
    x.write(0, &0f32.to_le_bytes()).unwrap();
    let mut last = None;
    for _ in 0..40 {
        let mut cb = r.queue.command_buffer();
        for _ in 0..75 {
            let c = cb.compute();
            c.set_pipeline(&inc);
            c.set_buffer(0, &x, 0).unwrap();
            c.dispatch((1, 1, 1), (1, 1, 1));
            cb.end_encoding();
        }
        cb.commit();
        last = Some(cb);
    }
    last.unwrap().wait().unwrap();
    assert_eq!(floats(&x, 1)[0], 3000.0);
}

/// (10) A prologue stated to commit first: the main buffer's later encoder waits on it; the
/// reverse dependency is counted as misordered and does not hang.
#[test]
fn queue_order_through_precedes() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (cfill, add) = (r.kernel("cs_fill"), r.kernel("cs_add"));
    let (x, y, out) = (r.buffer(1 << 16), r.buffer(1), r.buffer(ITER as usize));
    for i in 0..ITER {
        let mut prologue = r.queue.command_buffer();
        let mut main = r.queue.command_buffer();
        prologue.precedes(&main);
        main.blit().fill_buffer(&y, 0, 4, 0).unwrap();
        let c = prologue.compute();
        c.set_pipeline(&cfill);
        c.set_buffer(0, &x, 0).unwrap();
        c.set_bytes(1, &(i as f32).to_le_bytes()).unwrap();
        c.set_bytes(2, &(SPIN / 4).to_le_bytes()).unwrap();
        c.dispatch((1 << 10, 1, 1), (64, 1, 1));
        prologue.end_encoding();
        let c = main.compute();
        c.set_pipeline(&add);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_buffer(1, &x, 0).unwrap();
        c.set_bytes(2, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
        main.end_encoding();
        let _ = untracked::take_stats();
        // the reverse: the prologue now touches y, which the main buffer wrote
        prologue.blit().fill_buffer(&y, 0, 4, 1).unwrap();
        assert!(untracked::take_stats().misorder > 0, "counted");
        prologue.commit();
        main.commit();
        assert!(
            main.wait_for(std::time::Duration::from_secs(10)).is_some(),
            "no hang"
        );
    }
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

#[link(name = "objc")]
unsafe extern "C" {
    fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
    fn objc_msgSend();
}

fn sel(s: &str) -> *const c_void {
    let c = std::ffi::CString::new(s).unwrap();
    // SAFETY: NUL-terminated selector name.
    unsafe { sel_registerName(c.as_ptr()) }
}

#[repr(C)]
struct Size3([usize; 3]);

/// A compute encoder the engine cannot see: fills `dst` slowly with `v`.
fn raw_fill(cb: &CommandBuffer, p: &ComputePipeline, dst: &Buffer, v: f32) {
    type Get = unsafe extern "C" fn(Id, *const c_void) -> Id;
    type Obj = unsafe extern "C" fn(Id, *const c_void, Id);
    type Buf = unsafe extern "C" fn(Id, *const c_void, Id, usize, usize);
    type Bytes = unsafe extern "C" fn(Id, *const c_void, *const c_void, usize, usize);
    type Disp = unsafe extern "C" fn(Id, *const c_void, Size3, Size3);
    type End = unsafe extern "C" fn(Id, *const c_void);
    let _pool = Pool::new();
    // SAFETY: objc_msgSend through each message's exact signature, on live objects; the
    // encoder is autoreleased into `_pool` and ended before it drains.
    unsafe {
        let m = objc_msgSend as unsafe extern "C" fn();
        let get: Get = std::mem::transmute(m);
        let obj: Obj = std::mem::transmute(m);
        let buf: Buf = std::mem::transmute(m);
        let bytes: Bytes = std::mem::transmute(m);
        let disp: Disp = std::mem::transmute(m);
        let end: End = std::mem::transmute(m);
        let e = get(cb.raw(), sel("computeCommandEncoder"));
        obj(e, sel("setComputePipelineState:"), p.raw());
        buf(e, sel("setBuffer:offset:atIndex:"), dst.raw(), 0, 0);
        bytes(
            e,
            sel("setBytes:length:atIndex:"),
            (&v as *const f32).cast(),
            4,
            1,
        );
        bytes(
            e,
            sel("setBytes:length:atIndex:"),
            (&(SPIN / 4) as *const u32).cast(),
            4,
            2,
        );
        disp(
            e,
            sel("dispatchThreadgroups:threadsPerThreadgroup:"),
            Size3([1 << 10, 1, 1]),
            Size3([64, 1, 1]),
        );
        end(e, sel("endEncoding"));
    }
}

/// (11) `barrier()` orders an encoder the engine cannot see before a reader.
#[test]
fn opaque_barrier() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let (cfill, add) = (r.kernel("cs_fill"), r.kernel("cs_add"));
    let (x, out) = (r.buffer(1 << 16), r.buffer(ITER as usize));
    let mut cb = r.queue.command_buffer();
    for i in 0..ITER {
        cb.barrier();
        raw_fill(&cb, &cfill, &x, i as f32);
        cb.barrier();
        let c = cb.compute();
        c.set_pipeline(&add);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_buffer(1, &x, 0).unwrap();
        c.set_bytes(2, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
    }
    finish(cb);
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&out, ITER as usize), want);
}

/// (12) Buffer N's long pass, N+1's short one: a cross-queue reader gated on N+1's signal
/// (which first waits for N's, as the executor's serial chain does) sees N's result.
#[test]
fn serial_chain_orders_cross_queue_readers() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let cfill = r.kernel("cs_fill");
    let inc = r.kernel("cs_inc");
    let other = r.dev.new_queue().unwrap();
    let ev = r.dev.new_shared_event().unwrap();
    let (x, y) = (r.buffer(ITER as usize * 1024), r.buffer(1));
    y.write(0, &0f32.to_le_bytes()).unwrap();
    let copy = r.dev.new_buffer(ITER as usize * 4).unwrap();
    let mut serial = 0u64;
    let mut readers = Vec::new();
    for i in 0..ITER {
        let mut n = r.queue.command_buffer();
        let c = n.compute();
        c.set_pipeline(&cfill);
        c.set_buffer(0, &x, i as usize * 4096).unwrap();
        c.set_bytes(1, &(i as f32 + 1.0).to_le_bytes()).unwrap();
        c.set_bytes(2, &SPIN.to_le_bytes()).unwrap();
        c.dispatch((16, 1, 1), (64, 1, 1));
        if serial > 0 {
            n.encode_wait(&ev, serial);
        }
        serial += 1;
        n.encode_signal(&ev, serial);
        n.commit();
        let mut n1 = r.queue.command_buffer();
        let c = n1.compute();
        c.set_pipeline(&inc);
        c.set_buffer(0, &y, 0).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
        n1.encode_wait(&ev, serial);
        serial += 1;
        n1.encode_signal(&ev, serial);
        n1.commit();
        let mut rd = other.command_buffer();
        rd.encode_wait(&ev, serial);
        rd.blit()
            .copy_buffer(&x, i as usize * 4096, &copy, i as usize * 4, 4)
            .unwrap();
        rd.commit();
        readers.push(rd);
    }
    for rd in &readers {
        rd.wait().unwrap();
    }
    let want: Vec<f32> = (0..ITER).map(|i| i as f32 + 1.0).collect();
    assert_eq!(floats(&copy, ITER as usize), want);
    assert_eq!(floats(&y, 1)[0], ITER as f32);
}

/// (13) The ring runs out while an earlier committed buffer still runs: the barrier frees
/// only this buffer's own slots, so a reader after it still waits on that buffer's writer.
#[test]
fn exhaustion_keeps_running_writers() {
    vmmate_gpulock::gpu_test_guard!();
    let r = rig();
    let cfill = r.kernel("cs_fill");
    let inc = r.kernel("cs_inc");
    let add = r.kernel("cs_add");
    let n = ITER / 10;
    let (x, z, out) = (r.buffer(1 << 16), r.buffer(1), r.buffer(n as usize));
    for i in 0..n {
        let mut a = r.queue.command_buffer();
        let c = a.compute();
        c.set_pipeline(&cfill);
        c.set_buffer(0, &x, 0).unwrap();
        c.set_bytes(1, &(i as f32 + 1.0).to_le_bytes()).unwrap();
        c.set_bytes(2, &(SPIN * 8).to_le_bytes()).unwrap();
        c.dispatch((1 << 10, 1, 1), (64, 1, 1));
        a.commit();
        let mut b = r.queue.command_buffer();
        for _ in 0..vmmate_metal::untracked::RING + 76 {
            let c = b.compute();
            c.set_pipeline(&inc);
            c.set_buffer(0, &z, 0).unwrap();
            c.dispatch((1, 1, 1), (1, 1, 1));
            b.end_encoding();
        }
        let c = b.compute();
        c.set_pipeline(&add);
        c.set_buffer(0, &out, 0).unwrap();
        c.set_buffer(1, &x, 0).unwrap();
        c.set_bytes(2, &i.to_le_bytes()).unwrap();
        c.dispatch((1, 1, 1), (1, 1, 1));
        finish(b);
    }
    let want: Vec<f32> = (0..n).map(|i| i as f32 + 2.0).collect();
    assert_eq!(floats(&out, n as usize), want);
}

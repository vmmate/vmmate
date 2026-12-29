//! The fixture's `--d3d11-compute` scene (crates/vmmate-fixture/src/d3d_compute.rs) on
//! the host: its embedded DXBC must be what vmmate-dxbc's assembler produces from the
//! shader programs below, and recorded through vmmate-d3d's recorder and run by this
//! executor it must produce exactly the pixels and buffer words scripts/e2e.py expects.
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
#[path = "../../vmmate-fixture/src/d3d_compute.rs"]
mod d3d_compute;
#[path = "../../vmmate-fixture/src/d3d_scene.rs"]
mod d3d_scene;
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
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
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

use d3d_compute::*;
use d3d_scene::*;
use recorder::{Recorder, Region, Target};
use shaders::probe::{RET_FLOAT, dcl_raw, dcl_thread_group, dcl_uav_raw, dcl_uav_typed, dim};
use std::sync::{Arc, Mutex};
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpu::{ExecError, Executor};
use vmmate_gpucmd::Consumer;
use vmmate_gpucmd::cmd::*;

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn cs(group: [u32; 3], body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    shaders::temps(&mut a, 2);
    dcl_thread_group(&mut a, group[0], group[1], group[2]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn fill() -> Vec<u8> {
    cs([8, 8, 1], |a| {
        dcl_uav_typed(a, 0, dim::TEX2D, RET_FLOAT);
        a.ins("ushr", &[r(0, "xy"), tid("xyxx"), Opnd::imm([4, 4, 0, 0])])
            .ins("xor", &[r(0, "x"), x(0), Opnd::sel1(reg::TEMP, &[0], "y")])
            .ins("and", &[r(0, "x"), x(0), Opnd::imm1(1)])
            .ins(
                "movc",
                &[
                    r(1, "xyzw"),
                    rs(0, "xxxx"),
                    Opnd::immf(FILL_A),
                    Opnd::immf(FILL_B),
                ],
            )
            .ins(
                "store_uav_typed",
                &[u(0, "xyzw"), tid("xyyy"), rs(1, "xyzw")],
            );
    })
}

/// u0 word i = t0 word i * `mul` + `add` (raw views).
fn words_op(mul: u32, add: u32) -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_raw(a, 0);
        dcl_uav_raw(a, 0);
        a.ins("ishl", &[r(0, "x"), tid("x"), Opnd::imm1(2)])
            .ins("ld_raw", &[r(1, "x"), x(0), t(0, "xxxx")]);
        if (mul, add) != (1, 0) {
            a.ins("imad", &[r(1, "x"), x(1), Opnd::imm1(mul), Opnd::imm1(add)]);
        }
        a.ins("store_raw", &[u(0, "x"), x(0), x(1)]);
    })
}

fn to_words(b: &[u8]) -> Vec<u32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

/// The fixture's DXBC is the assembler's output (on mismatch: the constants to paste).
#[test]
fn fixture_compute_shaders_are_the_assembled_ones() {
    vmmate_gpulock::gpu_test_guard!();
    let mut stale = String::new();
    for (name, have, want) in [
        ("CS_FILL", &CS_FILL[..], fill()),
        ("CS_COPY", &CS_COPY[..], words_op(1, 0)),
        ("CS_SUM", &CS_SUM[..], words_op(3, 1)),
    ] {
        let want = to_words(&want);
        if have != want.as_slice() {
            let list: Vec<String> = want.iter().map(|w| format!("{w:#010x}")).collect();
            stale += &format!(
                "#[rustfmt::skip]\npub const {name}: [u32; {}] = [{}];\n\n",
                want.len(),
                list.join(", ")
            );
        }
    }
    assert!(stale.is_empty(), "regenerate d3d_compute.rs:\n{stale}");
}

/// The consumer side of a kick.
struct Gpu {
    exec: Executor,
    consumer: Consumer,
    heap: *mut u8,
    heap_len: usize,
}

// SAFETY: as in tests/recorder.rs: the heap mapping outlives the hook, only the kick
// (while the producer waits) touches it.
unsafe impl Send for Gpu {}

fn recorder() -> (Recorder, Arc<Mutex<Vec<ExecError>>>) {
    let mut rec = Recorder::new_host().expect("host recorder");
    let (ring, ring_len) = rec.ring_memory();
    let (heap, heap_len) = rec.heap_memory();
    // SAFETY: the ring was initialized by the recorder and outlives the hook.
    let consumer = unsafe { Consumer::attach(ring, ring_len) }.expect("consumer");
    let mut exec = Executor::system_default().expect("Metal device");
    let errors = Arc::new(Mutex::new(Vec::new()));
    let sink = errors.clone();
    exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    let mut gpu = Gpu {
        exec,
        consumer,
        heap,
        heap_len,
    };
    rec.set_kick(Box::new(move || gpu.kick()));
    (rec, errors)
}

impl Gpu {
    fn kick(&mut self) {
        // SAFETY: see `Gpu`.
        let heap = unsafe { std::slice::from_raw_parts_mut(self.heap, self.heap_len) };
        self.exec
            .drain_mut(&mut self.consumer, heap, &mut |_| {})
            .expect("no ring error");
    }
}

fn texture(rec: &mut Recorder, w: u32, h: u32, bind_flags: u32) -> u32 {
    rec.create_texture2d(
        Texture2DDesc {
            width: w,
            height: h,
            mip_levels: 1,
            array_size: 1,
            format: 28, // R8G8B8A8_UNORM, the fixture's swap chain format
            sample_count: 1,
            bind_flags,
            ..Default::default()
        },
        &[],
    )
}

fn buffer(rec: &mut Recorder, bytes: &[u8], bind_flags: u32) -> u32 {
    rec.create_buffer(
        BufferDesc {
            size: bytes.len() as u32,
            bind_flags,
            misc_flags: 0x20 | 0x10, // ALLOW_RAW_VIEWS | DRAWINDIRECT_ARGS
            ..Default::default()
        },
        Some(bytes),
    )
}

fn raw_srv(rec: &mut Recorder, resource: u32, words: u32) -> u32 {
    rec.create_view(
        ViewKind::ShaderResource,
        ViewDesc {
            resource,
            format: 39,
            dimension: 11,
            mip: 0,
            mip_levels: words,
            ..Default::default()
        },
    )
}

fn raw_uav(rec: &mut Recorder, resource: u32, words: u32) -> u32 {
    rec.create_uav(UavDesc {
        resource,
        format: 39,
        dimension: 1,
        count: words,
        flags: 1,
        ..Default::default()
    })
}

/// Records the scene's frame and its one-off sum exactly as the fixture's d3d.rs calls
/// D3D11 (the COM layer maps each call 1:1 onto these recorder calls), then checks the
/// back buffer and the summed buffer.
#[test]
fn fixture_compute_scene_is_exact() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rec, errors) = recorder();
    let (w, h) = (100u32, 70u32); // not multiples of the 8x8 groups: edge threads dropped
    let back = texture(&mut rec, w, h, 0x20 | 0x8);
    let rtv = rec.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: back,
            format: 28,
            dimension: 4,
            slices: 1,
            ..Default::default()
        },
    );
    let fill_tex = texture(&mut rec, w, h, 0x80 | 0x8);
    let fill_uav = rec.create_uav(UavDesc {
        resource: fill_tex,
        format: 28,
        dimension: 4,
        count: 1,
        ..Default::default()
    });
    let (cs_fill, cs_copy, cs_sum) = (
        rec.create_shader(ShaderStage::Compute, &scene_bytes(&CS_FILL)),
        rec.create_shader(ShaderStage::Compute, &scene_bytes(&CS_COPY)),
        rec.create_shader(ShaderStage::Compute, &scene_bytes(&CS_SUM)),
    );
    let verts = scene_bytes(&SCENE_VERTICES);
    let src = buffer(&mut rec, &verts, 0x8);
    let vb = buffer(&mut rec, &vec![0; verts.len()], 0x1 | 0x80);
    let n = (verts.len() / 4) as u32;
    let (src_srv, vb_uav) = (raw_srv(&mut rec, src, n), raw_uav(&mut rec, vb, n));
    let vs_bytes = scene_bytes(&SCENE_VS);
    let vs = rec.create_shader(ShaderStage::Vertex, &vs_bytes);
    let ps = rec.create_shader(ShaderStage::Pixel, &scene_bytes(&SCENE_PS));
    let elements = [
        InputElement {
            semantic: b"POSITION",
            semantic_index: 0,
            format: 16,
            input_slot: 0,
            aligned_byte_offset: 0,
            per_instance: false,
            instance_step_rate: 0,
        },
        InputElement {
            semantic: b"COLOR",
            semantic_index: 0,
            format: 2,
            input_slot: 0,
            aligned_byte_offset: 8,
            per_instance: false,
            instance_step_rate: 0,
        },
    ];
    let layout = rec.create_input_layout(&elements, &vs_bytes);
    let vs_cb = buffer(&mut rec, &scene_bytes(&SCENE_VS_CB), 0x4);
    let ps_cb = buffer(&mut rec, &scene_bytes(&SCENE_PS_CB), 0x4);

    for _frame in 0..3 {
        // CS_FILL -> UAV texture -> back buffer
        rec.set_shader(ShaderStage::Compute, cs_fill);
        rec.set_uavs(ShaderStage::Compute, 0, &[fill_uav], None);
        rec.dispatch(w.div_ceil(8), h.div_ceil(8), 1);
        rec.copy_resource(back, fill_tex);
        // CS_COPY -> vertex buffer -> the triangle, drawn over the checkerboard
        rec.set_shader(ShaderStage::Compute, cs_copy);
        rec.set_shader_resources(ShaderStage::Compute, 0, &[src_srv]);
        rec.set_uavs(ShaderStage::Compute, 0, &[vb_uav], None);
        rec.dispatch(1, 1, 1);
        rec.set_uavs(ShaderStage::Compute, 0, &[0], None); // D3D: unbind before IA use
        rec.set_render_targets(
            &[Target {
                view: rtv,
                format: 28,
                samples: 1,
            }],
            None,
        );
        rec.set_input_layout(layout);
        rec.set_topology(4);
        rec.set_vertex_buffers(
            0,
            &[VertexBuffer {
                buffer: vb,
                stride: SCENE_STRIDE,
                offset: 0,
            }],
        );
        rec.set_shader(ShaderStage::Vertex, vs);
        rec.set_constant_buffers(ShaderStage::Vertex, 0, &[vs_cb]);
        rec.set_shader(ShaderStage::Pixel, ps);
        rec.set_constant_buffers(ShaderStage::Pixel, 0, &[ps_cb]);
        rec.set_viewports(&[Viewport {
            width: w as f32,
            height: h as f32,
            max_depth: 1.0,
            ..Default::default()
        }]);
        rec.draw(3, 1, 0, 0);
        rec.present(back, 0x1234, 1, 0);
    }
    let mut px = vec![0u8; (w * h * 4) as usize];
    let region = Region {
        resource: back,
        subresource: 0,
        extent: Box3 {
            right: w,
            bottom: h,
            back: 1,
            ..Default::default()
        },
        row_bytes: w as usize * 4,
        rows: h as usize,
        slices: 1,
        block: 1,
    };
    assert!(rec.readback(&region, &mut px, w as usize * 4, 0));
    let rgb = |x: u32, y: u32| -> [u8; 3] {
        let i = ((y * w + x) * 4) as usize;
        [px[i], px[i + 1], px[i + 2]]
    };
    // triangle (-0.5,-0.5) (0.5,-0.5) (0,0.5): centre inside, corners outside
    assert_eq!(rgb(w / 2, h * 3 / 5), SCENE_INSIDE_RGB, "triangle centre");
    for (x, y) in [
        (0, 0),
        (17, 3),
        (3, 17),
        (w - 1, 0),
        (0, h - 1),
        (w - 1, h - 1),
        (40, 5),
    ] {
        assert_eq!(rgb(x, y), fill_rgb(x, y), "checkerboard at {x},{y}");
    }

    // CS_SUM by DispatchIndirect, then a clear of the first words, then Map(READ).
    let input: Vec<u8> = (0..SUM_WORDS)
        .flat_map(|i| sum_input(i).to_le_bytes())
        .collect();
    let args: Vec<u8> = SUM_ARGS.iter().flat_map(|v| v.to_le_bytes()).collect();
    let src = buffer(&mut rec, &input, 0x8);
    let dst = buffer(&mut rec, &vec![0; input.len()], 0x80);
    let args = buffer(&mut rec, &args, 0);
    let (srv, uav) = (
        raw_srv(&mut rec, src, SUM_WORDS),
        raw_uav(&mut rec, dst, SUM_WORDS),
    );
    let head = raw_uav(&mut rec, dst, CLEARED);
    rec.set_shader(ShaderStage::Compute, cs_sum);
    rec.set_shader_resources(ShaderStage::Compute, 0, &[srv]);
    rec.set_uavs(ShaderStage::Compute, 0, &[uav], None);
    rec.dispatch_indirect(args, 0);
    rec.clear_uav(head, false, [CLEAR_VALUE; 4]);
    let mut out = vec![0u8; input.len()];
    assert!(rec.readback_buffer(dst, &mut out));
    let got = to_words(&out);
    for i in 0..SUM_WORDS {
        assert_eq!(got[i as usize], sum_expected(i), "word {i}");
    }
    assert_eq!(*errors.lock().unwrap(), vec![]);
}

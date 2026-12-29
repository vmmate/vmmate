//! Host tests of the recorder: exact decoded command sequences for representative D3D11
//! call sequences, read back through a real `Consumer` on the same ring.

use std::sync::{Arc, Mutex};

use vmmate_gpucmd::cmd::{
    Box3, BufferDesc, InputElement, LoadAction, Rect, ShaderStage, Texture1DDesc, Texture2DDesc,
    Texture3DDesc, VertexBuffer, ViewDesc, ViewKind, Viewport,
};
use vmmate_gpucmd::{
    Any, Cmd, Consumer, Data, Ext, decode_any_record, decode_record, encode_record,
};

use crate::format::{APPEND_ALIGNED, resolve_input_offsets};
use crate::recorder::{
    FLUSH_HINT_MIN_COMMANDS, HEAP_CHUNK, Holds, Recorder, Region, SavedState, Target, Upload,
    Volume, set_holds_lean_for_test, set_lean_calls_for_test,
};

/// One consumed command: its re-encoded record and the bytes its `Data` resolves to.
struct Rec {
    bytes: Vec<u8>,
    data: Option<Vec<u8>>,
}

impl Rec {
    /// The command, which must be a protocol 1.0 one.
    fn cmd(&self) -> Cmd<'_> {
        decode_record(&self.bytes).expect("re-decodes")
    }
    /// The command, which must be a protocol 1.1 one.
    fn ext(&self) -> Ext<'_> {
        match decode_any_record(&self.bytes).expect("re-decodes") {
            Any::Ext(e) => e,
            c => panic!("not an ext command: {c:?}"),
        }
    }
    fn any(&self) -> Any<'_> {
        decode_any_record(&self.bytes).expect("re-decodes")
    }
    fn op(&self) -> String {
        let s = match decode_any_record(&self.bytes).expect("re-decodes") {
            Any::Core(c) => format!("{c:?}"),
            Any::Ext(e) => format!("{e:?}"),
        };
        s.split(|c: char| !c.is_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_string()
    }
}

fn data_of<'a>(c: &Any<'a>) -> Option<Data<'a>> {
    match *c {
        Any::Core(Cmd::CreateBuffer { init, .. } | Cmd::CreateTexture2D { init, .. }) => Some(init),
        Any::Core(Cmd::CreateShader { dxbc, .. }) => Some(dxbc),
        Any::Core(Cmd::CreateInputLayout { signature, .. }) => Some(signature),
        Any::Core(Cmd::UpdateSubresource { data, .. }) => Some(data),
        Any::Ext(Ext::CreateTexture1D { init, .. } | Ext::CreateTexture3D { init, .. }) => {
            Some(init)
        }
        _ => None,
    }
}

/// What the fake executor's resources contain: byte `x` of row `y` of slice `z`.
fn texel_byte(z: u32, y: u32, x: u32) -> u8 {
    (x.wrapping_mul(3) ^ y.wrapping_mul(7) ^ z.wrapping_mul(31)) as u8
}

type Log = Arc<Mutex<Vec<Rec>>>;

// chunk mode (D3D12 parallel replay) against these helpers
#[path = "recorder/chunk_tests.rs"]
mod chunk_tests;
// persistent pass bindings and mid-pass unbound clears
#[path = "recorder/dyncb_tests.rs"]
mod dyncb_tests;
#[path = "recorder/persist_pass_tests.rs"]
mod persist_pass_tests;

/// A recorder whose kick drains into a log (validating every record, resolving heap data
/// and completing fences immediately). `Readback`s are executed against resources whose
/// every byte is [`texel_byte`] of its coordinates (box origin + position in the range).
fn recorder() -> (Recorder, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (drain, log) = drainer(&r);
    r.set_kick(drain);
    (r, log)
}

/// The fake executor of [`recorder`] as a function (drains everything committed).
fn drainer(r: &Recorder) -> (Box<dyn FnMut() + Send>, Log) {
    drainer_v(r, None)
}

/// [`recorder`] with a consumer that advertises protocol 1.`minor`.
fn recorder_v(minor: u16) -> (Recorder, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (drain, log) = drainer_v(&r, Some(minor));
    r.set_kick(drain);
    (r, log)
}

fn drainer_v(r: &Recorder, minor: Option<u16>) -> (Box<dyn FnMut() + Send>, Log) {
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    let heap = heap as usize;
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    if let Some(m) = minor {
        c.advertise_minor(m);
    }
    let log: Log = Arc::default();
    let l = log.clone();
    let drain: Box<dyn FnMut() + Send> = Box::new(move || {
        // SAFETY: test-only, single-threaded: the producer is not touching the heap while
        // the kick runs, and the recorder (owner of the heap) outlives the hook.
        let heap = unsafe { std::slice::from_raw_parts_mut(heap as *mut u8, heap_len) };
        loop {
            let (rec, fence) = match c.next_any() {
                None => break,
                Some(r) => {
                    let cmd = r.expect("valid command");
                    let data = data_of(&cmd).map(|d| d.resolve(heap).expect("in heap").to_vec());
                    if let Any::Ext(Ext::Readback {
                        src_box,
                        offset,
                        len,
                        row_pitch,
                        depth_pitch,
                        ..
                    }) = cmd
                    {
                        let b = src_box.unwrap_or_default();
                        let (rp, dp) = (row_pitch.max(1) as u64, depth_pitch.max(1) as u64);
                        let out = &mut heap[offset as usize..(offset + len) as usize];
                        for (i, byte) in out.iter_mut().enumerate() {
                            let i = i as u64;
                            let (z, y, x) = (i / dp, (i % dp) / rp, i % rp);
                            *byte =
                                texel_byte(b.front + z as u32, b.top + y as u32, b.left + x as u32);
                        }
                    }
                    let fence = match cmd {
                        Any::Core(Cmd::Fence { value }) => Some(value),
                        _ => None,
                    };
                    (
                        Rec {
                            bytes: encode_record(&cmd),
                            data,
                        },
                        fence,
                    )
                }
            };
            l.lock().unwrap().push(rec);
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    });
    (drain, log)
}

fn take(log: &Log) -> Vec<Rec> {
    std::mem::take(&mut *log.lock().unwrap())
}

/// Submits and discards everything recorded so far (test setup).
fn settle(r: &mut Recorder, log: &Log) {
    r.flush();
    take(log);
}

fn ops(recs: &[Rec]) -> Vec<String> {
    recs.iter().map(Rec::op).collect()
}

const BGRA: u32 = 87;

/// A 64x64 BGRA render target + its RTV.
fn target(r: &mut Recorder) -> (u32, Target) {
    let tex = r.create_texture2d(
        Texture2DDesc {
            width: 64,
            height: 64,
            mip_levels: 1,
            array_size: 1,
            format: BGRA,
            sample_count: 1,
            bind_flags: 0x20 | 0x8,
            ..Default::default()
        },
        &[],
    );
    let rtv = r.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: tex,
            format: BGRA,
            dimension: 4,
            slices: 1,
            ..Default::default()
        },
    );
    (
        tex,
        Target {
            view: rtv,
            format: BGRA,
            samples: 1,
        },
    )
}

struct Scene {
    vb: u32,
    vs: u32,
    ps: u32,
    il: u32,
}

fn triangle_objects(r: &mut Recorder) -> Scene {
    let verts: Vec<u8> = [0.0f32, 0.5, 0.0, 0.5, -0.5, 0.0, -0.5, -0.5, 0.0]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let vb = r.create_buffer(
        BufferDesc {
            size: 36,
            bind_flags: 1,
            ..Default::default()
        },
        Some(&verts),
    );
    let vs_code = vec![0xAB; 600];
    let vs = r.create_shader(ShaderStage::Vertex, &vs_code);
    let ps = r.create_shader(ShaderStage::Pixel, &[0xCD; 300]);
    let il = r.create_input_layout(
        &[InputElement {
            semantic: b"POSITION",
            semantic_index: 0,
            format: 6,
            input_slot: 0,
            aligned_byte_offset: 0,
            per_instance: false,
            instance_step_rate: 0,
        }],
        &vs_code,
    );
    Scene { vb, vs, ps, il }
}

fn bind_triangle(r: &mut Recorder, s: &Scene) {
    r.set_viewports(&[Viewport {
        width: 64.0,
        height: 64.0,
        max_depth: 1.0,
        ..Default::default()
    }]);
    r.set_input_layout(s.il);
    r.set_topology(4);
    r.set_vertex_buffers(
        0,
        &[VertexBuffer {
            buffer: s.vb,
            stride: 12,
            offset: 0,
        }],
    );
    r.set_shader(ShaderStage::Vertex, s.vs);
    r.set_shader(ShaderStage::Pixel, s.ps);
}

#[test]
fn triangle_frame() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    r.clear_render_target(t.view, [1.0, 0.5, 0.0, 1.0]);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.present(tex, 0x1234, 1, 0);
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "CreateBuffer",
            "CreateShader",
            "CreateShader",
            "CreateInputLayout",
            "CreateTexture2D",
            "CreateView",
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "Present",
            "Fence",
        ]
    );
    // vertex data inline, shader bytecode intact
    assert_eq!(recs[0].data.as_ref().unwrap().len(), 36);
    assert_eq!(recs[1].data.as_deref(), Some(&[0xAB; 600][..]));
    // the clear became the pass's load action
    match recs[6].cmd() {
        Cmd::BeginPass { colors, depth } => {
            let c: Vec<_> = colors.iter().collect();
            assert_eq!(c.len(), 1);
            assert_eq!(c[0].rtv, t.view);
            assert_eq!(c[0].load, LoadAction::Clear);
            assert_eq!(c[0].clear, [1.0, 0.5, 0.0, 1.0]);
            assert_eq!(depth.dsv, 0);
        }
        c => panic!("{c:?}"),
    }
    match recs[7].cmd() {
        Cmd::SetState { state } => {
            assert_eq!((state.vs, state.ps, state.input_layout), (s.vs, s.ps, s.il));
            assert_eq!(state.topology, 4);
            assert_eq!(state.rt_formats, [BGRA, 0, 0, 0, 0, 0, 0, 0]);
            assert_eq!((state.sample_mask, state.sample_count), (u32::MAX, 1));
        }
        c => panic!("{c:?}"),
    }
    match recs[11].cmd() {
        Cmd::Draw {
            vertex_count,
            instance_count,
            ..
        } => assert_eq!((vertex_count, instance_count), (3, 1)),
        c => panic!("{c:?}"),
    }
    match recs[13].cmd() {
        Cmd::Present { texture, hwnd, .. } => assert_eq!((texture, hwnd), (tex, 0x1234)),
        c => panic!("{c:?}"),
    }
    assert_eq!(r.stats().fence, 1);
    assert_eq!(r.completed_fence(), 1);
}

/// Asynchronous executor: submissions only wake it (the present's window rides along),
/// Presents keep at most `frames_in_flight` frames ahead (the next one blocks in the
/// fence wait until the oldest completed), and readbacks wait without kicking.
#[test]
fn async_executor_bounds_frames_in_flight() {
    let mut r = Recorder::new_host().expect("recorder");
    let (drain, log) = drainer(&r);
    let drain = Arc::new(Mutex::new(drain));
    let kicks: Arc<Mutex<Vec<u64>>> = Arc::default();
    let waits: Arc<Mutex<Vec<u64>>> = Arc::default();
    let d = drain.clone();
    r.set_kick(Box::new(move || (d.lock().unwrap())()));
    let (k, w, d) = (kicks.clone(), waits.clone(), drain.clone());
    r.set_async(crate::recorder::Async {
        // Nothing runs until someone waits: the GPU is "slow".
        kick: Box::new(move |hwnd| k.lock().unwrap().push(hwnd)),
        wait: Box::new(move |fence, _ms| {
            w.lock().unwrap().push(fence);
            (d.lock().unwrap())();
            0
        }),
    });
    assert!(r.is_async());
    r.set_frames_in_flight(2);
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    for _ in 0..5 {
        r.set_render_targets(&[t], None);
        bind_triangle(&mut r, &s);
        r.draw(3, 1, 0, 0);
        r.present(tex, 0x77, 1, 0);
    }
    assert_eq!(
        *kicks.lock().unwrap(),
        vec![0x77; 5],
        "one wake per present, window attached"
    );
    // Fences 1, 2 in flight; the 3rd present waits for fence 1 (which drains all).
    assert_eq!(
        *waits.lock().unwrap(),
        vec![1],
        "only when 2 frames were in flight"
    );
    assert_eq!(r.completed_fence(), 3);
    let presents = ops(&take(&log)).iter().filter(|o| *o == "Present").count();
    assert_eq!(presents, 3, "the rest is still queued for the executor");
    // A readback waits for its fence (blocking, no kick).
    let mut out = [0u8; 16];
    let rg = Region {
        resource: tex,
        subresource: 0,
        extent: Box3 {
            right: 4,
            bottom: 1,
            back: 1,
            ..Default::default()
        },
        row_bytes: 16,
        rows: 1,
        slices: 1,
        block: 1,
    };
    r.readback(&rg, &mut out, 16, 16);
    assert_eq!(out[1], texel_byte(0, 0, 1));
    assert_eq!(waits.lock().unwrap().len(), 2);
    assert_eq!(r.completed_fence(), r.stats().fence);
}

/// An app's Flush of a small batch waits for the next submission (one command buffer per
/// frame instead of two), a large batch is submitted at once, and every way to wait for
/// the GPU still submits first: a query's fence completes, the frame keeps its order.
#[test]
fn flush_hint_defers_small_batches_only() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    settle(&mut r, &log);
    let kicks = r.stats().kicks;
    // OBS's frame: clear the canvas, Flush, then draw and present the preview.
    r.set_render_targets(&[t], None);
    r.clear_render_target(t.view, [0.0, 0.0, 0.0, 1.0]);
    r.flush_hint();
    assert_eq!(
        r.stats().kicks,
        kicks,
        "a small batch is not submitted by Flush"
    );
    assert!(take(&log).is_empty(), "nothing reached the executor");
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.present(tex, 0x1234, 1, 0);
    assert_eq!(r.stats().kicks, kicks + 1, "one submission for the frame");
    let recs = take(&log);
    assert_eq!(
        ops(&recs).iter().filter(|o| *o == "Fence").count(),
        1,
        "{:?}",
        ops(&recs)
    );
    assert!(ops(&recs).ends_with(&["Present".to_string(), "Fence".to_string()]));

    // A query waiting on deferred work submits it (GetData's submit_through).
    r.draw(3, 1, 0, 0);
    r.flush_hint();
    let target = r.work_fence();
    assert!(r.completed_fence() < target);
    r.submit_through(target);
    assert!(
        r.completed_fence() >= target,
        "the query's work was submitted"
    );

    // A large batch is submitted by Flush itself.
    settle(&mut r, &log);
    let kicks = r.stats().kicks;
    for _ in 0..FLUSH_HINT_MIN_COMMANDS {
        r.draw(3, 1, 0, 0);
    }
    r.flush_hint();
    assert_eq!(r.stats().kicks, kicks + 1);
    assert!(!r.stats().broken);
}

#[test]
fn unchanged_state_is_not_resent() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.flush();
    take(&log);

    // same state again (re-set by the app with identical values): only draws
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    bind_triangle(&mut r, &s);
    r.draw(6, 2, 3, 0);
    // one pipeline change, one new vertex buffer slot
    r.set_shader(ShaderStage::Pixel, 999);
    r.set_vertex_buffers(
        1,
        &[VertexBuffer {
            buffer: s.vb,
            stride: 4,
            offset: 8,
        }],
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "Draw",
            "SetState",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    match recs[8].cmd() {
        Cmd::SetVertexBuffers {
            start_slot,
            buffers,
        } => {
            assert_eq!(start_slot, 1);
            assert_eq!(buffers.len(), 1);
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn render_target_switch_splits_passes() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, a) = target(&mut r);
    let (_, b) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.set_render_targets(&[b], None);
    r.clear_render_target(b.view, [0.0, 0.0, 1.0, 1.0]);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let pass = [
        "BeginPass",
        "SetState",
        "SetDynamic",
        "SetViewports",
        "SetVertexBuffers",
        "Draw",
        "EndPass",
    ];
    let mut want: Vec<&str> = pass.to_vec();
    want.extend(pass);
    want.push("Fence");
    assert_eq!(ops(&recs), want);
    let begin = |i: usize| match recs[i].cmd() {
        Cmd::BeginPass { colors, .. } => colors.iter().next().map(|c| (c.rtv, c.load)),
        c => panic!("{c:?}"),
    };
    assert_eq!(begin(0), Some((a.view, LoadAction::Load)));
    assert_eq!(begin(7), Some((b.view, LoadAction::Clear)));
    // the second pass's pipeline has the same formats: only the pass differs
    match recs[8].cmd() {
        Cmd::SetState { state } => assert_eq!(state.rt_formats[0], BGRA),
        c => panic!("{c:?}"),
    }
}

#[test]
fn clears_mid_pass_and_without_draws() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, a) = target(&mut r);
    let (_, other) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    // clearing the bound target mid-pass ends the pass; the next draw clears on load
    r.clear_render_target(a.view, [1.0; 4]);
    r.draw(3, 1, 0, 0);
    // a clear of an unbound view is an out-of-pass clear
    r.clear_render_target(other.view, [0.5; 4]);
    // a clear with no draw after it goes out at present
    r.clear_render_target(a.view, [0.25; 4]);
    r.present(tex, 1, 0, 0);
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "ClearRenderTargetView",
            "ClearRenderTargetView",
            "Present",
            "Fence",
        ]
    );
    match recs[7].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!((c.load, c.clear), (LoadAction::Clear, [1.0; 4]));
        }
        c => panic!("{c:?}"),
    }
    assert_eq!(
        recs[14].cmd(),
        Cmd::ClearRenderTargetView {
            rtv: other.view,
            color: [0.5; 4]
        }
    );
    assert_eq!(
        recs[15].cmd(),
        Cmd::ClearRenderTargetView {
            rtv: a.view,
            color: [0.25; 4]
        }
    );
}

/// ClearView's rectangle after a ClearRenderTargetView of the bound target (pending as the
/// next pass's load action): order_after_clears sends the pending clear first, so the
/// upload lands after it and the next pass loads instead of clearing over it
/// (docs/designs/d3d11-caps.md §4.2, plan-eng-review finding 1).
#[test]
fn rect_clear_after_a_pending_clear_keeps_order() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, a) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_render_target(a.view, [1.0; 4]);
    let texel = [7u8; 16];
    r.order_after_clears();
    r.update_volume(
        tex,
        0,
        Some(Box3 {
            left: 2,
            top: 2,
            front: 0,
            right: 4,
            bottom: 4,
            back: 1,
        }),
        Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &Volume {
            slice: Upload {
                src: &texel,
                src_pitch: 8,
                row_bytes: 8,
                rows: 2,
                block: 1,
            },
            slices: 1,
            depth_pitch: 16,
        },
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let at = |op: &str| names.iter().position(|n| n == op).unwrap_or(usize::MAX);
    let (clear, update) = (at("ClearRenderTargetView"), at("UpdateSubresource"));
    assert!(clear < update && update != usize::MAX, "{names:?}");
    let pass = names
        .iter()
        .rposition(|n| n == "BeginPass")
        .expect("a pass");
    assert!(pass > update, "{names:?}");
    match recs[pass].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!(
                c.load,
                LoadAction::Load,
                "the clear went out before the upload"
            );
        }
        c => panic!("{c:?}"),
    }
    // twice in a row (whole then rectangle): still one clear, before the upload
    r.clear_render_target(a.view, [0.5; 4]);
    r.order_after_clears();
    r.order_after_clears();
    r.flush();
    let names = ops(&take(&log));
    assert_eq!(
        names
            .iter()
            .filter(|n| *n == "ClearRenderTargetView")
            .count(),
        1,
        "{names:?}"
    );
}

#[test]
fn update_volume_flushes_held_clear_on_same_target() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, a) = target(&mut r);
    let color = [1.0, 0.0, 1.0, 1.0];
    let texels = vec![0x22u8; 64 * 64 * 4];
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.clear_render_target(a.view, color);
    r.update_subresource(
        tex,
        0,
        None,
        Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &Upload {
            src: &texels,
            src_pitch: 64 * 4,
            row_bytes: 64 * 4,
            rows: 64,
            block: 1,
        },
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    assert_eq!(
        names,
        [
            "ClearRenderTargetView",
            "UpdateSubresource",
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    assert_eq!(
        names
            .iter()
            .filter(|n| *n == "ClearRenderTargetView")
            .count(),
        1
    );
    assert_eq!(
        recs[0].cmd(),
        Cmd::ClearRenderTargetView { rtv: a.view, color }
    );
    match recs[2].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!((c.rtv, c.load), (a.view, LoadAction::Load));
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn update_volume_box_flushes_held_clear_without_draw() {
    let (mut r, log) = recorder();
    let (tex, a) = target(&mut r);
    let color = [1.0, 0.0, 1.0, 1.0];
    let texels = [0x33u8; 4 * 4 * 4];
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    r.clear_render_target(a.view, color);
    r.update_subresource(
        tex,
        0,
        Some(Box3 {
            left: 16,
            top: 16,
            front: 0,
            right: 20,
            bottom: 20,
            back: 1,
        }),
        Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &Upload {
            src: &texels,
            src_pitch: 16,
            row_bytes: 16,
            rows: 4,
            block: 1,
        },
    );
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        ["ClearRenderTargetView", "UpdateSubresource", "Fence"]
    );
    assert_eq!(
        recs[0].cmd(),
        Cmd::ClearRenderTargetView { rtv: a.view, color }
    );
}

#[test]
fn update_volume_on_unbound_texture_keeps_held_clear_folded() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, a) = target(&mut r);
    let (tex_b, _) = target(&mut r);
    let color = [1.0, 0.0, 1.0, 1.0];
    let texels = [0x44u8; 4 * 4 * 4];
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.clear_render_target(a.view, color);
    r.update_subresource(
        tex_b,
        0,
        Some(Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 4,
            bottom: 4,
            back: 1,
        }),
        Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &Upload {
            src: &texels,
            src_pitch: 16,
            row_bytes: 16,
            rows: 4,
            block: 1,
        },
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "UpdateSubresource",
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    match recs[1].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!((c.rtv, c.load, c.clear), (a.view, LoadAction::Clear, color));
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn update_volume_without_held_clear_stays_inside_open_pass() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, a) = target(&mut r);
    let texels = [0x55u8; 4 * 4 * 4];
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.update_subresource(
        tex,
        0,
        Some(Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 4,
            bottom: 4,
            back: 1,
        }),
        Box3 {
            right: 64,
            bottom: 64,
            back: 1,
            ..Default::default()
        },
        &Upload {
            src: &texels,
            src_pitch: 16,
            row_bytes: 16,
            rows: 4,
            block: 1,
        },
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "UpdateSubresource",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    match recs[0].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!((c.rtv, c.load), (a.view, LoadAction::Load));
        }
        c => panic!("{c:?}"),
    }
}

#[test]
fn update_volume_row_bands_flushes_held_clear_once_before_first_band() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (w, h) = (2048usize, 1025usize);
    assert!((w * 4 * h) as u64 > HEAP_CHUNK);
    let tex = r.create_texture2d(
        Texture2DDesc {
            width: w as u32,
            height: h as u32,
            mip_levels: 1,
            array_size: 1,
            format: BGRA,
            sample_count: 1,
            bind_flags: 0x20 | 0x8,
            ..Default::default()
        },
        &[],
    );
    let rtv = r.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: tex,
            format: BGRA,
            dimension: 4,
            slices: 1,
            ..Default::default()
        },
    );
    let a = Target {
        view: rtv,
        format: BGRA,
        samples: 1,
    };
    let color = [1.0, 0.0, 1.0, 1.0];
    let big = vec![0x77u8; w * 4 * h];
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.clear_render_target(a.view, color);
    r.update_subresource(
        tex,
        0,
        None,
        Box3 {
            right: w as u32,
            bottom: h as u32,
            back: 1,
            ..Default::default()
        },
        &Upload {
            src: &big,
            src_pitch: w * 4,
            row_bytes: w * 4,
            rows: h,
            block: 1,
        },
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    assert_eq!(
        names,
        [
            "ClearRenderTargetView",
            "UpdateSubresource",
            "UpdateSubresource",
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    assert_eq!(
        recs[0].cmd(),
        Cmd::ClearRenderTargetView { rtv: a.view, color }
    );
    let rows_per_band = (HEAP_CHUNK as usize / (w * 4)) as u32;
    match recs[1].cmd() {
        Cmd::UpdateSubresource {
            dst_box: Some(b), ..
        } => assert_eq!((b.top, b.bottom), (0, rows_per_band)),
        c => panic!("{c:?}"),
    }
    match recs[2].cmd() {
        Cmd::UpdateSubresource {
            dst_box: Some(b), ..
        } => assert_eq!((b.top, b.bottom), (rows_per_band, h as u32)),
        c => panic!("{c:?}"),
    }
    match recs[3].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().unwrap();
            assert_eq!((c.rtv, c.load), (a.view, LoadAction::Load));
        }
        c => panic!("{c:?}"),
    }
}

/// Discard (protocol 1.15) runs like a transfer: the pass ends and the clears pending on the
/// bound targets go out first, so a clear before the discard is overridden by it (as D3D
/// orders them); an older executor gets nothing.
#[test]
fn discard_ends_the_pass_after_pending_clears() {
    let (mut r, log) = recorder_v(15);
    let s = triangle_objects(&mut r);
    let (tex, a) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[a], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_render_target(a.view, [1.0; 4]);
    r.discard(tex);
    r.flush();
    let names = ops(&take(&log));
    let tail: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| matches!(*n, "Draw" | "EndPass" | "ClearRenderTargetView" | "Discard"))
        .collect();
    assert_eq!(
        tail,
        ["Draw", "EndPass", "ClearRenderTargetView", "Discard"]
    );

    let (mut r, log) = recorder_v(14);
    let (tex, _) = target(&mut r);
    settle(&mut r, &log);
    r.discard(tex);
    r.flush();
    assert!(!ops(&take(&log)).iter().any(|n| n == "Discard"));
}

/// The D3D11.1 constant-buffer ring on a small (inline) dynamic constant buffer: each
/// NO_OVERWRITE append (Unmap hands the recorder the whole CPU copy) and its bound range go
/// out as the draw's inline bytes: no upload command, no copy into a new buffer, no fence.
#[test]
fn inline_constant_buffer_ring_appends_without_waits() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    let cb = r.create_buffer(
        BufferDesc {
            size: 4096,
            bind_flags: 4,
            usage: 2,
            cpu_access: 0x10000,
            ..Default::default()
        },
        None,
    );
    assert!(r.is_inline(cb));
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    let mut shadow = vec![0u8; 4096];
    let mut want = Vec::new();
    for frame in 0..2u8 {
        for k in 0..4usize {
            let slot = usize::from(frame) * 4 + k;
            let fill = 1 + slot as u8;
            shadow[slot * 256..(slot + 1) * 256].fill(fill);
            r.update_buffer(cb, 0, &shadow);
            // 256 bytes = 16 constants at constant 16 * slot
            let first = [16 * slot as u32];
            r.set_constant_buffer_ranges(ShaderStage::Vertex, 0, &[cb], Some((&first, &[16])));
            r.draw(3, 1, 0, 0);
            want.push(vec![fill; 256]);
        }
    }
    r.flush();
    let recs = take(&log);
    let bytes: Vec<Vec<u8>> = recs
        .iter()
        .filter_map(|x| match decode_any_record(&x.bytes).expect("decodes") {
            Any::Core(Cmd::SetConstantBytes { bytes, .. }) => Some(bytes.to_vec()),
            _ => None,
        })
        .collect();
    assert_eq!(bytes, want);
    let names = ops(&recs);
    for op in ["UpdateSubresource", "CopyResource", "CreateBuffer"] {
        assert!(!names.iter().any(|n| n == op), "{op} in {names:?}");
    }
    // one pass, and the only fence is the flush's at the end
    assert_eq!(
        names.iter().filter(|n| *n == "BeginPass").count(),
        1,
        "{names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| *n == "Fence").count(),
        1,
        "{names:?}"
    );
    assert_eq!(names.last().map(String::as_str), Some("Fence"));
    assert_eq!(r.stats().materialized, 0);
}

#[test]
fn depth_clear_folds_into_pass() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, a) = target(&mut r);
    let d = Target {
        view: r.create_view(ViewKind::DepthStencil, ViewDesc::default()),
        format: 45,
        samples: 1,
    };
    settle(&mut r, &log);
    r.set_render_targets(&[a], Some(d));
    r.clear_depth_stencil(d.view, 1, 1.0, 0);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    match recs[0].cmd() {
        Cmd::BeginPass { depth, .. } => {
            assert_eq!(depth.dsv, d.view);
            assert_eq!(depth.depth_load, LoadAction::Clear as u32);
            assert_eq!(depth.clear_depth, 1.0);
            assert_eq!(depth.stencil_load, LoadAction::Load as u32);
        }
        c => panic!("{c:?}"),
    }
    match recs[1].cmd() {
        Cmd::SetState { state } => assert_eq!(state.depth_format, 45),
        c => panic!("{c:?}"),
    }
}

#[test]
fn map_discard_records_update() {
    let (mut r, log) = recorder();
    let cb = r.create_buffer(
        BufferDesc {
            size: 64,
            // A vertex buffer: a small dynamic constant buffer would be inline.
            bind_flags: 1,
            usage: 2,
            cpu_access: 0x10000,
            ..Default::default()
        },
        None,
    );
    let big = r.create_buffer(
        BufferDesc {
            size: 1 << 16,
            usage: 2,
            ..Default::default()
        },
        None,
    );
    settle(&mut r, &log);
    // what Unmap after Map(WRITE_DISCARD) records: the whole buffer's new contents
    let small: Vec<u8> = (0..64u8).collect();
    r.update_buffer(cb, 0, &small);
    let large: Vec<u8> = (0..1u32 << 16).map(|i| (i * 7) as u8).collect();
    r.update_buffer(big, 0, &large);
    // a second discard of the same buffer before the GPU ran: a separate copy (renamed)
    let small2 = vec![9u8; 64];
    r.update_buffer(cb, 0, &small2);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "UpdateSubresource",
            "UpdateSubresource",
            "UpdateSubresource",
            "Fence"
        ]
    );
    match recs[0].cmd() {
        Cmd::UpdateSubresource {
            id,
            dst_box,
            data: Data::Inline(_),
            ..
        } => {
            assert_eq!(id, cb);
            let b = dst_box.unwrap();
            assert_eq!((b.left, b.right), (0, 64));
        }
        c => panic!("{c:?}"),
    }
    assert!(matches!(
        recs[1].cmd(),
        Cmd::UpdateSubresource {
            data: Data::Heap { .. },
            ..
        }
    ));
    assert_eq!(recs[0].data.as_deref(), Some(&small[..]));
    assert_eq!(recs[1].data.as_deref(), Some(&large[..]));
    assert_eq!(recs[2].data.as_deref(), Some(&small2[..]));
}

#[test]
fn release_destroys() {
    let (mut r, log) = recorder();
    let (tex, t) = target(&mut r);
    r.destroy(t.view);
    r.destroy(tex);
    r.destroy(0);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "CreateTexture2D",
            "CreateView",
            "Destroy",
            "Destroy",
            "Fence"
        ]
    );
    assert_eq!(recs[2].cmd(), Cmd::Destroy { id: t.view });
    assert_eq!(recs[3].cmd(), Cmd::Destroy { id: tex });
}

#[test]
fn ids_are_unique_and_nonzero() {
    let (mut r, _log) = recorder();
    let a = r.alloc_id();
    let b = r.create_shader(ShaderStage::Pixel, &[1, 2, 3]);
    let c = r.alloc_id();
    assert!(a != 0 && a < b && b < c);
}

#[test]
fn large_texture_upload_is_split_into_bands() {
    let (mut r, log) = recorder();
    // 4096 x 1024 BGRA = 16 MiB > one heap chunk; source rows padded to 16400 bytes
    let (w, h, pitch) = (4096usize, 1024usize, 16400usize);
    let src: Vec<u8> = (0..pitch * h).map(|i| (i % 251) as u8).collect();
    let full = vmmate_gpucmd::cmd::Box3 {
        right: w as u32,
        bottom: h as u32,
        back: 1,
        ..Default::default()
    };
    let up = Upload {
        src: &src,
        src_pitch: pitch,
        row_bytes: w * 4,
        rows: h,
        block: 1,
    };
    let tex = r.create_texture2d(
        Texture2DDesc {
            width: w as u32,
            height: h as u32,
            mip_levels: 1,
            array_size: 1,
            format: BGRA,
            sample_count: 1,
            ..Default::default()
        },
        &[(up, full)],
    );
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    assert_eq!(names[0], "CreateTexture2D");
    assert!(matches!(
        recs[0].cmd(),
        Cmd::CreateTexture2D {
            init: Data::None,
            ..
        }
    ));
    let bands: Vec<&Rec> = recs
        .iter()
        .filter(|r| r.op() == "UpdateSubresource")
        .collect();
    let rows_per_band = HEAP_CHUNK as usize / (w * 4);
    assert_eq!(bands.len(), h.div_ceil(rows_per_band));
    let mut packed = Vec::new();
    let mut next_top = 0;
    for b in &bands {
        match b.cmd() {
            Cmd::UpdateSubresource {
                id,
                dst_box,
                row_pitch,
                ..
            } => {
                assert_eq!(id, tex);
                assert_eq!(row_pitch as usize, w * 4);
                let bx = dst_box.unwrap();
                assert_eq!(bx.top, next_top);
                next_top = bx.bottom;
            }
            c => panic!("{c:?}"),
        }
        packed.extend_from_slice(b.data.as_ref().unwrap());
    }
    assert_eq!(next_top as usize, h);
    let want: Vec<u8> = (0..h)
        .flat_map(|y| src[y * pitch..y * pitch + w * 4].iter().copied())
        .collect();
    assert!(packed == want, "band data differs");
}

#[test]
fn upload_heap_recycles_by_fence() {
    let (mut r, log) = recorder();
    let buf = r.create_buffer(
        BufferDesc {
            size: 4 << 20,
            ..Default::default()
        },
        None,
    );
    // 40 x 4 MiB through a 32 MiB heap with no explicit flush: the recorder must fence,
    // kick and recycle on its own, and every payload must arrive intact.
    for i in 0..40u8 {
        r.update_buffer(buf, 0, &vec![i; 4 << 20]);
    }
    r.flush();
    let recs = take(&log);
    let updates: Vec<&Rec> = recs
        .iter()
        .filter(|r| r.op() == "UpdateSubresource")
        .collect();
    assert_eq!(updates.len(), 40);
    for (i, u) in updates.iter().enumerate() {
        let d = u.data.as_ref().unwrap();
        assert!(
            d.len() == 4 << 20 && d.iter().all(|&b| b == i as u8),
            "update {i}"
        );
    }
    assert!(r.stats().fence > 1, "heap pressure produced fences");
    assert!(!r.stats().broken);
}

#[test]
fn full_ring_kicks_and_keeps_order() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    // ~24 bytes per draw: 400k draws are several ring capacities
    for i in 0..400_000u32 {
        r.draw(3, 1, i, 0);
    }
    r.flush();
    let kicks = r.stats().kicks;
    assert!(kicks > 2, "kicks {kicks}");
    let recs = take(&log);
    let starts: Vec<u32> = recs
        .iter()
        .filter_map(|r| match r.cmd() {
            Cmd::Draw { start_vertex, .. } => Some(start_vertex),
            _ => None,
        })
        .collect();
    assert_eq!(starts.len(), 400_000);
    assert!(starts.iter().enumerate().all(|(i, &s)| s == i as u32));
}

/// BET-STALL: a push that finds the ring full counts once in `ring_full` with its wait in
/// `ring_full_ns`, whichever way it waits (here the synchronous kicks of a host recorder).
#[test]
fn full_ring_waits_are_counted() {
    let (mut r, _log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    let ((), c) = crate::bstats::capture::run(|| {
        for i in 0..400_000u32 {
            r.draw(3, 1, i, 0);
        }
        r.flush();
    });
    use crate::bstats::col;
    assert!(c[col::RING_FULL] > 0, "the ring filled");
    assert!(c[col::RING_FULL_NS] > 0, "its waits were timed");
}

#[test]
fn drain_kick_keeps_recording_alive() {
    let mut r = Recorder::new_host().unwrap();
    let k = r.drain_kick().unwrap();
    r.set_kick(k);
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    for _ in 0..2000 {
        r.update_buffer(s.vb, 0, &vec![1u8; 1 << 20]);
        r.set_render_targets(&[t], None);
        r.clear_render_target(t.view, [0.0; 4]);
        bind_triangle(&mut r, &s);
        r.draw(3, 1, 0, 0);
        r.present(tex, 0, 0, 0);
    }
    let st = r.stats();
    assert!(!st.broken);
    assert_eq!(st.fence, r.completed_fence());
    assert!(st.fence >= 2000);
}

#[test]
fn clear_state_resets_bindings() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_state();
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let tail: Vec<String> = ops(&recs).into_iter().rev().take(5).collect();
    // after ClearState: a pass with no targets, default state, no bindings
    assert_eq!(tail, ["Fence", "EndPass", "Draw", "SetDynamic", "SetState"]);
    let state = recs
        .iter()
        .rev()
        .find_map(|r| match r.cmd() {
            Cmd::SetState { state } => Some(state),
            _ => None,
        })
        .unwrap();
    assert_eq!((state.vs, state.ps, state.rt_formats[0]), (0, 0, 0));
}

#[test]
fn append_aligned_offsets() {
    let mut e = [
        (0, 6, 0),               // R32G32B32_FLOAT @0
        (0, 16, APPEND_ALIGNED), // R32G32_FLOAT -> 12
        (1, 28, APPEND_ALIGNED), // slot 1 RGBA8 -> 0
        (0, 28, APPEND_ALIGNED), // -> 20
        (1, 2, 32),              // explicit
        (1, 28, APPEND_ALIGNED), // -> 48
    ];
    resolve_input_offsets(&mut e);
    let offs: Vec<u32> = e.iter().map(|x| x.2).collect();
    assert_eq!(offs, [0, 12, 0, 20, 32, 48]);
}

// ---------------------------------------------------------------- protocol 1.1

fn bx(left: u32, top: u32, front: u32, right: u32, bottom: u32, back: u32) -> Box3 {
    Box3 {
        left,
        top,
        front,
        right,
        bottom,
        back,
    }
}

#[test]
fn transfers_end_the_pass_and_flush_clears() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    let (tex2, _) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    // In a pass: the copy ends it.
    r.copy_resource(tex2, tex);
    // A clear pending on the bound target goes out before the next transfer.
    r.clear_render_target(t.view, [1.0, 0.0, 0.0, 1.0]);
    r.copy_subresource_region(tex2, 0, [8, 4, 0], tex, 0, Some(bx(0, 0, 0, 16, 16, 1)));
    // Empty boxes and null resources record nothing (D3D11: no-ops).
    r.copy_subresource_region(tex2, 0, [0, 0, 0], tex, 0, Some(bx(5, 0, 0, 5, 16, 1)));
    r.copy_resource(0, tex);
    r.resolve_subresource(tex2, 0, tex, 0, BGRA);
    r.generate_mips(77);
    r.generate_mips(0);
    // Drawing again opens a new pass with every binding resent.
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let i = names.iter().position(|n| n == "CopyResource").unwrap();
    assert_eq!(names[i - 2..i], ["Draw", "EndPass"]);
    assert_eq!(
        names[i..i + 5],
        [
            "CopyResource",
            "ClearRenderTargetView",
            "CopySubresourceRegion",
            "ResolveSubresource",
            "GenerateMips",
        ]
    );
    assert_eq!(names[i + 5], "BeginPass");
    assert_eq!(names.last().unwrap(), "Fence");
    assert_eq!(
        recs[i].ext(),
        Ext::CopyResource {
            dst: tex2,
            src: tex
        }
    );
    assert_eq!(
        recs[i + 2].ext(),
        Ext::CopySubresourceRegion {
            dst: tex2,
            dst_subresource: 0,
            dst_x: 8,
            dst_y: 4,
            dst_z: 0,
            src: tex,
            src_subresource: 0,
            src_box: Some(bx(0, 0, 0, 16, 16, 1)),
        }
    );
    assert_eq!(
        recs[i + 3].ext(),
        Ext::ResolveSubresource {
            dst: tex2,
            dst_subresource: 0,
            src: tex,
            src_subresource: 0,
            format: BGRA,
        }
    );
    assert_eq!(recs[i + 4].ext(), Ext::GenerateMips { view: 77 });
    // The new pass loads (the clear already went out) and resends the pipeline.
    match recs[i + 5].cmd() {
        Cmd::BeginPass { colors, .. } => {
            assert_eq!(colors.iter().next().unwrap().load, LoadAction::Load)
        }
        c => panic!("{c:?}"),
    }
    assert!(names[i + 6..].contains(&"SetState".to_string()));
    assert!(names[i + 6..].contains(&"SetVertexBuffers".to_string()));
}

/// Reserved-texture mappings (d3d12-tiled) leave in order with held-back clears and the open
/// pass, as transfers do: a clear recorded before UpdateTileMappings lands on the old tiles.
#[test]
fn tile_mappings_flush_clears_and_end_the_pass() {
    let (mut r, log) = recorder_v(23);
    {
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives this second view (only the hello words are written).
        let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        c.publish_hello(&vmmate_gpucmd::GpuHello {
            apple_family: 7,
            flags: vmmate_gpucmd::hello_flags::PLACEMENT_SPARSE,
            ..Default::default()
        });
    }
    assert!(r.maps_tiles());
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_render_target(t.view, [0.0, 1.0, 0.0, 1.0]);
    let run = vmmate_gpucmd::cmd::TileRun {
        level: 0,
        slice: 0,
        x: 0,
        y: 0,
        w: 1,
        heap_tile: 0,
    };
    r.tile_mappings(tex, 9, &[run]);
    r.flush();
    let names = ops(&take(&log));
    let i = names
        .iter()
        .position(|n| n == "TileMappings")
        .expect("sent");
    assert_eq!(
        names[i - 3..i],
        ["Draw", "EndPass", "ClearRenderTargetView"]
    );
}

#[test]
fn create_texture1d_records_init_and_mips() {
    let (mut r, log) = recorder();
    // 64 texels RGBA8 (256 bytes) + mip 1 (32 texels)
    let mip0: Vec<u8> = (0..256u32).map(|i| i as u8).collect();
    let mip1: Vec<u8> = (0..128u32).map(|i| (i * 5) as u8).collect();
    let desc = Texture1DDesc {
        width: 64,
        mip_levels: 2,
        array_size: 1,
        format: 28,
        bind_flags: 8,
        ..Default::default()
    };
    let id = r.create_texture1d(
        desc,
        &[
            (Upload::bytes(&mip0), bx(0, 0, 0, 64, 1, 1)),
            (Upload::bytes(&mip1), bx(0, 0, 0, 32, 1, 1)),
        ],
    );
    let empty = r.create_texture1d(desc, &[]);
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        [
            "CreateTexture1D",
            "UpdateSubresource",
            "CreateTexture1D",
            "Fence"
        ]
    );
    assert_eq!(
        recs[0].ext(),
        Ext::CreateTexture1D {
            id,
            desc,
            init: Data::Inline(&mip0),
        }
    );
    match recs[1].cmd() {
        Cmd::UpdateSubresource {
            id: i,
            subresource,
            dst_box,
            row_pitch,
            ..
        } => assert_eq!((i, subresource, dst_box, row_pitch), (id, 1, None, 128)),
        c => panic!("{c:?}"),
    }
    assert_eq!(recs[1].data.as_deref(), Some(&mip1[..]));
    assert!(matches!(
        recs[2].ext(),
        Ext::CreateTexture1D { id: e, init: Data::None, .. } if e == empty
    ));
}

#[test]
fn create_texture3d_packs_slices() {
    let (mut r, log) = recorder();
    // 8x4x3 R8: rows padded to 16 bytes, slices padded to 80 bytes in the app's memory.
    let (w, h, d, pitch, dpitch) = (8usize, 4usize, 3usize, 16usize, 80usize);
    let src: Vec<u8> = (0..dpitch * d).map(|i| (i % 253) as u8).collect();
    let mip0 = Volume {
        slice: Upload {
            src: &src,
            src_pitch: pitch,
            row_bytes: w,
            rows: h,
            block: 1,
        },
        slices: d,
        depth_pitch: dpitch,
    };
    // mip 1 (4x2x1), tight
    let src1 = [7u8; 8];
    let mip1 = Volume::flat(Upload {
        src: &src1,
        src_pitch: 4,
        row_bytes: 4,
        rows: 2,
        block: 1,
    });
    let desc = Texture3DDesc {
        width: w as u32,
        height: h as u32,
        depth: d as u32,
        mip_levels: 2,
        format: 61,
        bind_flags: 8,
        ..Default::default()
    };
    let id = r.create_texture3d(
        desc,
        &[(mip0, bx(0, 0, 0, 8, 4, 3)), (mip1, bx(0, 0, 0, 4, 2, 1))],
    );
    r.flush();
    let recs = take(&log);
    assert_eq!(
        ops(&recs),
        ["CreateTexture3D", "UpdateSubresource", "Fence"]
    );
    let want: Vec<u8> = (0..d)
        .flat_map(|z| (0..h).map(move |y| (z, y)))
        .flat_map(|(z, y)| src[z * dpitch + y * pitch..][..w].to_vec())
        .collect();
    match recs[0].ext() {
        Ext::CreateTexture3D {
            id: i,
            desc: dd,
            row_pitch,
            depth_pitch,
            init: Data::Inline(_),
        } => {
            assert_eq!((i, dd, row_pitch, depth_pitch), (id, desc, 8, 32));
        }
        c => panic!("{c:?}"),
    }
    assert_eq!(recs[0].data.as_deref(), Some(&want[..]));
    match recs[1].cmd() {
        Cmd::UpdateSubresource {
            subresource,
            row_pitch,
            depth_pitch,
            ..
        } => assert_eq!((subresource, row_pitch, depth_pitch), (1, 4, 8)),
        c => panic!("{c:?}"),
    }
}

#[test]
fn update_subresource_3d_boxes() {
    let (mut r, log) = recorder();
    let id = r.alloc_id();
    // A 2x2x2 box of RGBA8 with app pitches 12 (row) and 40 (slice).
    let src: Vec<u8> = (0..80u8).collect();
    let v = Volume {
        slice: Upload {
            src: &src,
            src_pitch: 12,
            row_bytes: 8,
            rows: 2,
            block: 1,
        },
        slices: 2,
        depth_pitch: 40,
    };
    let b = bx(1, 2, 3, 3, 4, 5);
    r.update_volume(id, 0, Some(b), bx(0, 0, 0, 16, 16, 16), &v);
    r.flush();
    let recs = take(&log);
    assert_eq!(ops(&recs), ["UpdateSubresource", "Fence"]);
    match recs[0].cmd() {
        Cmd::UpdateSubresource {
            dst_box,
            row_pitch,
            depth_pitch,
            data: Data::Inline(_),
            ..
        } => assert_eq!((dst_box, row_pitch, depth_pitch), (Some(b), 8, 16)),
        c => panic!("{c:?}"),
    }
    let want: Vec<u8> = [0usize, 12, 40, 52]
        .iter()
        .flat_map(|&o| src[o..o + 8].to_vec())
        .collect();
    assert_eq!(recs[0].data.as_deref(), Some(&want[..]));

    // 1024x1024x6 RGBA8 slices of 4 MiB: groups of whole slices per heap chunk.
    let (w, h, d) = (1024usize, 1024usize, 6usize);
    let big: Vec<u8> = (0..w * 4 * h * d).map(|i| (i % 249) as u8).collect();
    let v = Volume {
        slice: Upload {
            src: &big,
            src_pitch: w * 4,
            row_bytes: w * 4,
            rows: h,
            block: 1,
        },
        slices: d,
        depth_pitch: w * 4 * h,
    };
    let full = bx(0, 0, 0, w as u32, h as u32, d as u32);
    r.update_volume(id, 0, None, full, &v);
    r.flush();
    let recs = take(&log);
    let ups: Vec<&Rec> = recs
        .iter()
        .filter(|r| r.op() == "UpdateSubresource")
        .collect();
    let per = HEAP_CHUNK as usize / (w * 4 * h);
    assert_eq!(ups.len(), d.div_ceil(per));
    let mut next_front = 0;
    let mut packed = Vec::new();
    for u in &ups {
        match u.cmd() {
            Cmd::UpdateSubresource {
                dst_box: Some(b),
                depth_pitch,
                ..
            } => {
                assert_eq!((b.front, b.top, b.bottom), (next_front, 0, h as u32));
                assert_eq!(depth_pitch as usize, w * 4 * h);
                next_front = b.back;
            }
            c => panic!("{c:?}"),
        }
        packed.extend_from_slice(u.data.as_ref().unwrap());
    }
    assert_eq!(next_front as usize, d);
    assert!(packed == big, "slice-group data differs");

    // 2048x2048x2 RGBA8 slices of 16 MiB: row bands within each slice.
    let (w, h, d) = (2048usize, 2048usize, 2usize);
    let big: Vec<u8> = (0..w * 4 * h * d).map(|i| (i % 241) as u8).collect();
    let v = Volume {
        slice: Upload {
            src: &big,
            src_pitch: w * 4,
            row_bytes: w * 4,
            rows: h,
            block: 1,
        },
        slices: d,
        depth_pitch: w * 4 * h,
    };
    r.update_volume(id, 0, None, bx(0, 0, 0, w as u32, h as u32, d as u32), &v);
    r.flush();
    let recs = take(&log);
    let boxes: Vec<Box3> = recs
        .iter()
        .filter_map(|r| match r.cmd() {
            Cmd::UpdateSubresource { dst_box, .. } => dst_box,
            _ => None,
        })
        .collect();
    let rows_per_band = HEAP_CHUNK as usize / (w * 4);
    assert_eq!(boxes.len(), d * h.div_ceil(rows_per_band));
    assert!(boxes.iter().all(|b| b.back == b.front + 1));
    assert_eq!(
        boxes.iter().filter(|b| b.front == 1).count(),
        boxes.len() / 2
    );
}

/// Expected readback of a whole 3D/2D region from the fake executor.
fn expected(row_bytes: usize, rows: usize, slices: usize) -> Vec<u8> {
    (0..slices)
        .flat_map(|z| (0..rows).map(move |y| (z, y)))
        .flat_map(|(z, y)| (0..row_bytes).map(move |x| texel_byte(z as u32, y as u32, x as u32)))
        .collect()
}

#[test]
fn readback_round_trip() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (tex, t) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    // 64x64 BGRA into a destination with a padded pitch.
    let rg = Region {
        resource: tex,
        subresource: 0,
        extent: bx(0, 0, 0, 64, 64, 1),
        row_bytes: 256,
        rows: 64,
        slices: 1,
        block: 1,
    };
    let mut dst = vec![0xEEu8; 300 * 64];
    assert!(r.readback(&rg, &mut dst, 300, 300 * 64));
    let recs = take(&log);
    let names = ops(&recs);
    assert_eq!(
        names[names.len() - 4..],
        ["Draw", "EndPass", "Readback", "Fence"]
    );
    match recs[recs.len() - 2].ext() {
        Ext::Readback {
            resource,
            subresource,
            src_box,
            len,
            row_pitch,
            depth_pitch,
            ..
        } => assert_eq!(
            (resource, subresource, src_box, len, row_pitch, depth_pitch),
            (tex, 0, None, 256 * 64, 256, 256 * 64)
        ),
        c => panic!("{c:?}"),
    }
    let want = expected(256, 64, 1);
    for y in 0..64 {
        assert_eq!(dst[y * 300..y * 300 + 256], want[y * 256..(y + 1) * 256]);
        assert!(dst[y * 300 + 256..(y + 1) * 300].iter().all(|&b| b == 0xEE));
    }
    // The next draw opens a new pass.
    r.draw(3, 1, 0, 0);
    r.flush();
    assert!(ops(&take(&log)).contains(&"BeginPass".to_string()));

    // A 3D subresource larger than one chunk: slice groups, reassembled in order.
    let (rb, rows, slices) = (4096usize, 512usize, 6usize); // 2 MiB per slice -> 4 per chunk
    let rg = Region {
        resource: 99,
        subresource: 3,
        extent: bx(0, 0, 0, 1024, rows as u32, slices as u32),
        row_bytes: rb,
        rows,
        slices,
        block: 1,
    };
    let mut dst = vec![0u8; rb * rows * slices];
    assert!(r.readback(&rg, &mut dst, rb, rb * rows));
    let recs = take(&log);
    let rbs: Vec<Ext> = recs
        .iter()
        .filter(|r| r.op() == "Readback")
        .map(Rec::ext)
        .collect();
    assert_eq!(rbs.len(), 2);
    assert!(
        matches!(rbs[0], Ext::Readback { src_box: Some(b), .. } if (b.front, b.back) == (0, 4))
    );
    assert!(
        matches!(rbs[1], Ext::Readback { src_box: Some(b), .. } if (b.front, b.back) == (4, 6))
    );
    assert!(
        dst == expected(rb, rows, slices),
        "slice groups reassembled"
    );

    // A 2D subresource larger than one chunk: row bands, each with its own fence.
    let (rb, rows) = (16384usize, 1024usize); // 16 MiB
    let rg = Region {
        resource: 98,
        subresource: 0,
        extent: bx(0, 0, 0, 4096, rows as u32, 1),
        row_bytes: rb,
        rows,
        slices: 1,
        block: 1,
    };
    let mut dst = vec![0u8; rb * rows];
    assert!(r.readback(&rg, &mut dst, rb, rb * rows));
    let recs = take(&log);
    let names = ops(&recs);
    let per = HEAP_CHUNK as usize / rb;
    assert_eq!(
        names.iter().filter(|n| *n == "Readback").count(),
        rows.div_ceil(per)
    );
    assert_eq!(
        names.iter().filter(|n| *n == "Fence").count(),
        rows.div_ceil(per)
    );
    assert!(dst == expected(rb, rows, 1), "row bands reassembled");

    // Buffers: byte ranges.
    let mut small = vec![0u8; 100];
    assert!(r.readback_buffer(5, &mut small));
    assert_eq!(small, expected(100, 1, 1));
    let n = HEAP_CHUNK as usize + 1000;
    let mut big = vec![0u8; n];
    assert!(r.readback_buffer(6, &mut big));
    let recs = take(&log);
    let rbs: Vec<Ext> = recs
        .iter()
        .filter(|r| r.op() == "Readback")
        .map(Rec::ext)
        .collect();
    assert_eq!(rbs.len(), 3);
    assert!(matches!(
        rbs[0],
        Ext::Readback {
            src_box: None,
            len: 100,
            ..
        }
    ));
    assert!(matches!(
        rbs[2],
        Ext::Readback { src_box: Some(b), len: 1000, .. } if b.left as u64 == HEAP_CHUNK
    ));
    let want: Vec<u8> = (0..n as u32).map(|x| texel_byte(0, 0, x)).collect();
    assert!(big == want, "buffer ranges reassembled");

    // A byte range at an offset (indirect draw arguments): one Readback of exactly it.
    let mut args = [0u8; 20];
    assert!(r.readback_buffer_at(7, 8, &mut args));
    let recs = take(&log);
    let rbs: Vec<Ext> = recs
        .iter()
        .filter(|r| r.op() == "Readback")
        .map(Rec::ext)
        .collect();
    assert_eq!(rbs.len(), 1);
    assert!(matches!(
        rbs[0],
        Ext::Readback { resource: 7, src_box: Some(b), len: 20, .. } if b.left == 8 && b.right == 28
    ));
    let want: Vec<u8> = (8..28).map(|x| texel_byte(0, 0, x)).collect();
    assert_eq!(args.to_vec(), want);
    assert!(
        !r.readback_buffer_at(7, u32::MAX - 3, &mut args),
        "a wrapping range"
    );
    assert!(take(&log).iter().all(|r| r.op() != "Readback"));
    assert!(!r.stats().broken);
}

#[test]
fn readback_without_executor_is_zeros() {
    let mut r = Recorder::new_host().unwrap();
    let k = r.drain_kick().unwrap();
    r.set_kick(k);
    // Dirty the heap with upload data first: a skipped Readback must not return it.
    let buf = r.create_buffer(
        BufferDesc {
            size: 1 << 20,
            ..Default::default()
        },
        Some(&vec![0xAB; 1 << 20]),
    );
    r.flush();
    let mut dst = vec![0x55u8; 1 << 20];
    assert!(r.readback_buffer(buf, &mut dst));
    assert!(dst.iter().all(|&b| b == 0));
    let rg = Region {
        resource: buf,
        subresource: 0,
        extent: bx(0, 0, 0, 256, 256, 1),
        row_bytes: 1024,
        rows: 256,
        slices: 1,
        block: 1,
    };
    let mut dst = vec![0x55u8; 1024 * 256];
    assert!(r.readback(&rg, &mut dst, 1024, 1024 * 256));
    assert!(dst.iter().all(|&b| b == 0));
    assert_eq!(r.stats().fence, r.completed_fence());
}

#[test]
fn state_getters_round_trip() {
    let (mut r, _log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    let depth = Target {
        view: 50,
        format: 45,
        samples: 1,
    };
    r.set_render_targets(&[t], Some(depth));
    bind_triangle(&mut r, &s);
    r.set_index_buffer(s.vb, 57, 12);
    r.set_blend_state(31, [0.5, 0.25, 0.0, 1.0], 0xF0);
    r.set_depth_stencil_state(32, 7);
    r.set_rasterizer_state(33);
    r.set_constant_buffers(ShaderStage::Pixel, 2, &[40, 41]);
    r.set_shader_resources(ShaderStage::Vertex, 5, &[42]);
    r.set_samplers(ShaderStage::Pixel, 15, &[43]);
    let rects = [Rect {
        left: 1,
        top: 2,
        right: 3,
        bottom: 4,
    }];
    r.set_scissors(&rects);
    assert_eq!(r.input_layout(), s.il);
    assert_eq!(r.topology(), 4);
    assert_eq!(
        r.vertex_buffers()[0],
        VertexBuffer {
            buffer: s.vb,
            stride: 12,
            offset: 0
        }
    );
    assert_eq!(r.vertex_buffers().len(), 16);
    assert_eq!(r.index_buffer(), (s.vb, 57, 12));
    assert_eq!(r.shader(ShaderStage::Vertex), s.vs);
    assert_eq!(r.shader(ShaderStage::Pixel), s.ps);
    assert_eq!(r.shader(ShaderStage::Geometry), 0);
    assert_eq!(r.constant_buffers(ShaderStage::Pixel)[2..4], [40, 41]);
    assert_eq!(r.shader_resources(ShaderStage::Vertex)[5], 42);
    assert_eq!(r.samplers(ShaderStage::Pixel)[15], 43);
    assert_eq!(
        r.samplers(ShaderStage::Hull).len(),
        16,
        "hull stage recorded (1.20)"
    );
    assert!(r.samplers(ShaderStage::Compute).len() == 16);
    assert_eq!(
        r.samplers(ShaderStage::Geometry).len(),
        16,
        "geometry stage recorded (1.6)"
    );
    assert_eq!(r.samplers(ShaderStage::Compute).len(), 16);
    assert_eq!(r.viewports().len(), 1);
    assert_eq!(r.viewports()[0].width, 64.0);
    assert_eq!(r.scissors(), rects);
    assert_eq!(r.rasterizer_state(), 33);
    assert_eq!(r.blend_state(), (31, [0.5, 0.25, 0.0, 1.0], 0xF0));
    assert_eq!(r.depth_stencil_state(), (32, 7));
    assert_eq!(r.render_targets(), (&[t][..], depth));
    r.clear_state();
    assert_eq!(r.input_layout(), 0);
    assert_eq!(r.index_buffer(), (0, 0, 0));
    assert_eq!(r.blend_state(), (0, [1.0; 4], u32::MAX));
    assert_eq!(r.depth_stencil_state(), (0, 0));
    assert!(r.viewports().is_empty() && r.scissors().is_empty());
    assert_eq!(r.render_targets(), (&[][..], Target::default()));
    assert!(
        r.constant_buffers(ShaderStage::Pixel)
            .iter()
            .all(|&c| c == 0)
    );
}

/// D3D11.1 `*SetConstantBuffers1` (Qt RHI binds every uniform block this way):
/// first/num constants become byte offset/size of SetConstantBuffer; rebinding the same
/// buffer at another offset is resent, the same range is not; whole-buffer binds stay 0/0.
#[test]
fn constant_buffer_ranges_record_offsets() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    let cb = r.create_buffer(
        BufferDesc {
            // Larger than an inline constant buffer: bound as a buffer.
            size: 8192,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    let cbs = |recs: &[Rec]| -> Vec<(ShaderStage, u32, u32, u32, u32)> {
        recs.iter()
            .filter_map(|x| match x.cmd() {
                Cmd::SetConstantBuffer {
                    stage,
                    slot,
                    buffer,
                    offset,
                    size,
                } => Some((stage, slot, buffer, offset, size)),
                _ => None,
            })
            .collect()
    };
    r.set_constant_buffer_ranges(ShaderStage::Vertex, 0, &[cb], Some((&[16], &[16])));
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 1, &[cb, 0], Some((&[32, 7], &[4, 7])));
    r.draw(3, 1, 0, 0);
    assert_eq!(
        r.constant_buffer_ranges(ShaderStage::Pixel)[1..3],
        [(512, 64), (0, 0)]
    );
    // same range again: nothing resent; a new offset of the same buffer is
    r.set_constant_buffer_ranges(ShaderStage::Vertex, 0, &[cb], Some((&[16], &[16])));
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 1, &[cb], Some((&[48], &[4])));
    r.draw(3, 1, 0, 0);
    // a whole-buffer bind (D3D11.0 API, or null ranges) resets to 0/0
    r.set_constant_buffers(ShaderStage::Vertex, 0, &[cb]);
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 1, &[cb], None);
    r.draw(3, 1, 0, 0);
    r.flush();
    assert_eq!(
        cbs(&take(&log)),
        [
            (ShaderStage::Vertex, 0, cb, 256, 256),
            (ShaderStage::Pixel, 1, cb, 512, 64),
            (ShaderStage::Pixel, 1, cb, 768, 64),
            (ShaderStage::Vertex, 0, cb, 0, 0),
            (ShaderStage::Pixel, 1, cb, 0, 0),
        ]
    );
}

/// Event queries complete with the fence that covers the work recorded before them: the
/// last submitted one when nothing came after it, else the next, which `submit_through`
/// submits (once).
#[test]
fn work_fence_covers_recorded_work() {
    let (mut r, log) = recorder();
    assert_eq!(r.work_fence(), 0, "nothing recorded: nothing to wait for");
    let s = triangle_objects(&mut r);
    let f = r.work_fence();
    assert_eq!(f, 1, "creations are not fenced yet");
    r.submit_through(f);
    assert_eq!((r.stats().fence, r.completed_fence()), (1, 1));
    assert_eq!(r.work_fence(), 1, "nothing new since the flush");
    r.submit_through(1);
    assert_eq!(r.stats().fence, 1, "already submitted: no extra flush");
    settle(&mut r, &log);
    // A pending clear (not yet in the ring) and an open pass are unfenced work too.
    let (_, t) = target(&mut r);
    r.flush();
    let base = r.stats().fence;
    r.set_render_targets(&[t], None);
    r.clear_render_target(t.view, [1.0; 4]);
    assert_eq!(r.work_fence(), base + 1, "pending clear");
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    assert_eq!(r.work_fence(), base + 1, "open pass");
    r.submit_through(base + 1);
    assert_eq!(r.completed_fence(), base + 1);
    assert_eq!(r.work_fence(), base + 1);
    let recs = take(&log);
    assert_eq!(ops(&recs).last().map(String::as_str), Some("Fence"));
}

/// Present1 dirty rectangles: their bounding box inside the buffer, or None (= all).
#[test]
fn dirty_bounds_of_present1_rects() {
    use crate::recorder::dirty_bounds;
    assert_eq!(dirty_bounds(&[], 64, 32), None);
    assert_eq!(dirty_bounds(&[[2, 3, 10, 7]], 64, 32), Some([2, 3, 10, 7]));
    // Union of several, clipped to the buffer.
    assert_eq!(
        dirty_bounds(&[[2, 3, 10, 7], [-5, 20, 4, 40], [60, 0, 99, 1]], 64, 32),
        Some([0, 0, 64, 32])
    );
    assert_eq!(
        dirty_bounds(&[[8, 8, 9, 9], [1, 30, 2, 31]], 64, 32),
        Some([1, 8, 9, 31])
    );
    // Empty, inverted or entirely outside rectangles add nothing.
    assert_eq!(
        dirty_bounds(&[[5, 5, 5, 9], [9, 9, 3, 3], [70, 0, 80, 5]], 64, 32),
        None
    );
    assert_eq!(
        dirty_bounds(&[[5, 5, 5, 9], [4, 4, 6, 6]], 64, 32),
        Some([4, 4, 6, 6])
    );
    assert_eq!(
        dirty_bounds(&[[i32::MIN, i32::MIN, i32::MAX, i32::MAX]], 64, 32),
        Some([0, 0, 64, 32])
    );
}

/// The region travels as `PresentRegion` right before its Present (after the frame's work);
/// a plain Present sends none.
#[test]
fn present_region_precedes_its_present() {
    let (mut r, log) = recorder();
    let (tex, t) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    r.clear_render_target(t.view, [1.0; 4]);
    r.present_region(tex, 0x1234, 0, 0, Some([1, 2, 3, 4]));
    let recs = take(&log);
    let names = ops(&recs);
    let at = names
        .iter()
        .position(|o| o == "PresentRegion")
        .expect("region sent");
    assert_eq!(names[at + 1], "Present");
    assert!(at > 0, "after the frame's own commands");
    assert_eq!(
        recs[at].ext(),
        Ext::PresentRegion {
            left: 1,
            top: 2,
            right: 3,
            bottom: 4
        }
    );
    r.present(tex, 0x1234, 0, 0);
    assert!(!ops(&take(&log)).contains(&"PresentRegion".to_string()));
}

/// Protocol 1.3: compute state is sent right before a dispatch, only what changed since
/// the previous one (the consumer keeps it across passes); dispatches and UAV clears end
/// the pass after pending clears, like transfers; pixel UAVs are pass state; initial
/// counts go out with their binding; zero-group dispatches record nothing.
#[test]
fn compute_state_is_sent_lazily_and_dispatches_end_passes() {
    use vmmate_gpucmd::List;
    use vmmate_gpucmd::cmd::UavDesc;
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    let cs = r.create_shader(ShaderStage::Compute, &[0xEF; 200]);
    let buf = r.create_buffer(
        BufferDesc {
            size: 64,
            bind_flags: 0x80,
            ..Default::default()
        },
        None,
    );
    let uav = r.create_uav(UavDesc {
        resource: buf,
        format: 39,
        dimension: 1,
        count: 16,
        flags: 1,
        ..Default::default()
    });
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_render_target(t.view, [0.0, 1.0, 0.0, 1.0]);
    r.set_shader(ShaderStage::Compute, cs);
    r.set_constant_buffers(ShaderStage::Compute, 1, &[buf]);
    r.set_shader_resources(ShaderStage::Compute, 3, &[77]);
    r.set_samplers(ShaderStage::Compute, 0, &[78]);
    r.set_uavs(ShaderStage::Compute, 2, &[uav], None);
    r.dispatch(4, 2, 1);
    r.dispatch(0, 1, 1); // nothing
    r.dispatch(1, 1, 65536); // over D3D's limit: nothing
    r.dispatch_indirect(buf, 16);
    r.set_uavs(ShaderStage::Compute, 2, &[0], None);
    r.dispatch(1, 1, 1);
    r.clear_uav(uav, true, [1.0f32.to_bits(); 4]);
    r.copy_structure_count(buf, 4, uav);
    r.set_uavs(ShaderStage::Compute, 0, &[uav], Some(&[5]));
    r.set_uavs(ShaderStage::Pixel, 1, &[uav], None);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let at = names.iter().position(|n| n == "SetComputeShader").unwrap();
    assert_eq!(
        names[at - 3..at + 13],
        [
            "Draw",
            "EndPass",
            "ClearRenderTargetView", // the pending clear, before the dispatch
            "SetComputeShader",
            "SetConstantBuffer",
            "SetShaderResources",
            "SetSamplers",
            "SetUnorderedAccessViews",
            "Dispatch",
            "DispatchIndirect", // nothing changed in between
            "SetUnorderedAccessViews",
            "Dispatch",
            "ClearUnorderedAccessView",
            "CopyStructureCount",
            "SetUnorderedAccessViews", // with its initial count, at once
            "BeginPass",
        ]
    );
    assert_eq!(recs[at].ext(), Ext::SetComputeShader { shader: cs });
    assert_eq!(
        recs[at + 1].cmd(),
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Compute,
            slot: 1,
            buffer: buf,
            offset: 0,
            size: 0,
        }
    );
    assert_eq!(
        recs[at + 4].ext(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 2,
            views: List::Slice(&[uav]),
            counts: List::Slice(&[]),
        }
    );
    assert_eq!(recs[at + 5].ext(), Ext::Dispatch { x: 4, y: 2, z: 1 });
    assert_eq!(
        recs[at + 6].ext(),
        Ext::DispatchIndirect {
            buffer: buf,
            offset: 16
        }
    );
    assert_eq!(
        recs[at + 7].ext(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 2,
            views: List::Slice(&[0]),
            counts: List::Slice(&[]),
        }
    );
    assert_eq!(
        recs[at + 11].ext(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&[uav]),
            counts: List::Slice(&[5]),
        }
    );
    // The new pass resends the draw state and the pixel UAV (pass state).
    let pass = &names[at + 12..];
    let ps_uav = pass
        .iter()
        .position(|n| n == "SetUnorderedAccessViews")
        .expect("pixel UAV sent in the pass");
    assert!(pass[..ps_uav].contains(&"SetState".to_string()));
    assert_eq!(
        recs[at + 12 + ps_uav].ext(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Pixel,
            start_slot: 1,
            views: List::Slice(&[uav]),
            counts: List::Slice(&[]),
        }
    );
    assert_eq!(pass[ps_uav + 1], "Draw");
    // the compute slot 0 binding (sent with its count) is not resent at the next dispatch
    r.dispatch(1, 1, 1);
    r.flush();
    assert_eq!(ops(&take(&log)), ["Dispatch", "Fence"]);
    // ClearState unbinds compute state: the next dispatch sends the changes
    r.clear_state();
    r.dispatch(1, 1, 1);
    r.flush();
    let names = ops(&take(&log));
    assert_eq!(names[0], "SetComputeShader");
    assert!(names.contains(&"Dispatch".to_string()));
}

// ---------------------------------------------------------------- indirect draws (1.24)

/// The same frame recorded with direct draws and with indirect draws (protocol 1.24):
/// identical state commands, the draws replaced one for one, no readback.
#[test]
fn indirect_draws_are_one_command_the_gpu_reads() {
    let frame = |indirect: bool| {
        let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
        let s = triangle_objects(&mut r);
        let (_, t) = target(&mut r);
        settle(&mut r, &log);
        r.set_render_targets(&[t], None);
        bind_triangle(&mut r, &s);
        if indirect {
            r.draw_indirect(s.vb, 16, false).expect("GPU path");
        } else {
            r.draw(3, 1, 0, 0);
        }
        r.set_index_buffer(s.vb, 57, 4);
        if indirect {
            r.draw_indirect(s.vb, 0, true).expect("GPU path");
        } else {
            r.draw_indexed(3, 1, 0, 0, 0);
        }
        r.flush();
        let recs = take(&log);
        assert_eq!(r.stats().buffer_readbacks, 0);
        (ops(&recs), recs, r.indirect_counts(), s.vb)
    };
    let (direct, ..) = frame(false);
    let (ind, recs, counts, vb) = frame(true);
    let mapped: Vec<String> = direct
        .iter()
        .map(|o| match o.as_str() {
            "Draw" => "DrawIndirect".to_string(),
            "DrawIndexed" => "DrawIndexedIndirect".to_string(),
            o => o.to_string(),
        })
        .collect();
    assert_eq!(ind, mapped);
    let draws: Vec<Ext<'_>> = recs
        .iter()
        .filter(|r| r.op().contains("Indirect"))
        .map(Rec::ext)
        .collect();
    assert_eq!(
        draws,
        [
            Ext::DrawIndirect {
                buffer: vb,
                offset: 16
            },
            Ext::DrawIndexedIndirect {
                buffer: vb,
                offset: 0
            }
        ]
    );
    assert_eq!(counts, (2, [0; crate::indirect::Fallback::COUNT]));
}

/// An older executor keeps the readback (counted by cause, nothing recorded); state the
/// executor routes itself (geometry shader, tessellation, a 2-aligned index offset, an odd
/// stride) still records the GPU command, with no readback.
#[test]
fn indirect_draws_fall_back_per_cause() {
    use crate::indirect::Fallback;
    let (mut old, old_log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT - 1);
    let s = triangle_objects(&mut old);
    bind_triangle(&mut old, &s);
    settle(&mut old, &old_log);
    assert_eq!(old.draw_indirect(s.vb, 0, false), Err(Fallback::Consumer));
    assert_eq!(old.indirect_counts().1[Fallback::Consumer as usize], 1);

    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    r.set_shader(ShaderStage::Geometry, 77);
    assert_eq!(r.draw_indirect(s.vb, 0, false), Ok(()));
    r.set_shader(ShaderStage::Geometry, 0);
    r.set_shader(ShaderStage::Hull, 5);
    r.set_shader(ShaderStage::Domain, 6);
    assert_eq!(r.draw_indirect(s.vb, 0, false), Ok(()));
    r.set_shader(ShaderStage::Hull, 0);
    r.set_shader(ShaderStage::Domain, 0);
    // 16-bit indices at a 2-aligned offset
    r.set_index_buffer(s.vb, 57, 2);
    assert_eq!(r.draw_indirect(s.vb, 0, true), Ok(()));
    r.set_vertex_buffers(
        1,
        &[VertexBuffer {
            buffer: s.vb,
            stride: 6,
            offset: 0,
        }],
    );
    assert_eq!(r.draw_indirect(s.vb, 0, false), Ok(()));
    r.set_vertex_buffers(
        1,
        &[VertexBuffer {
            buffer: 0,
            stride: 6,
            offset: 0,
        }],
    );
    assert_eq!(r.indirect_counts(), (4, [0; Fallback::COUNT]));
    // a stage the executor cannot run drops the draw, as a direct draw
    let skipped = r.stats().skipped_draws;
    r.set_unexecuted_stage(ShaderStage::Geometry, true);
    assert_eq!(r.draw_indirect(s.vb, 0, false), Ok(()));
    assert_eq!(r.stats().skipped_draws, skipped + 1);
    r.flush();
    let n = take(&log)
        .iter()
        .filter(|c| c.op().contains("Indirect"))
        .count();
    assert_eq!(n, 4);
    assert_eq!(r.indirect_counts().0, 4);
}

/// D3D12 ExecuteIndirect's call header (protocol 1.34) goes out once, right before the call's
/// first gate (after that command's state), and its end after the last command; a call none of
/// whose commands reached the ring sends neither. Buffer ranges go out only to a 1.34 consumer.
#[test]
fn indirect_call_header_brackets_its_gated_commands() {
    use crate::recorder::CountGate;
    let gate = |index| {
        Some(CountGate {
            buffer: 0,
            offset: 0,
            index,
            work: 64,
        })
    };
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_CALL);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    assert!(r.supports_indirect_call());
    r.buffer_va(s.vb, 1 << 32, 4096);
    use vmmate_gpucmd::roots::{Kind, NO_SLOT, Op, encode};
    let words = encode(&[Op {
        kind: Kind::Cbv,
        at: 0,
        slots: [0, 1, NO_SLOT, NO_SLOT, NO_SLOT, NO_SLOT],
    }]);
    r.begin_indirect_call(s.vb, 8, 24, 2, 8, words.clone());
    assert_eq!(r.draw_indirect_gated(s.vb, 16, false, gate(0)), Ok(()));
    assert_eq!(r.draw_indirect_gated(s.vb, 40, false, gate(1)), Ok(()));
    r.end_indirect_call();
    // nothing reached the ring: no header, no end
    r.begin_indirect_call(s.vb, 0, 24, 0, 8, Vec::new());
    r.end_indirect_call();
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let at = |n: &str| {
        names
            .iter()
            .position(|x| x == n)
            .unwrap_or_else(|| panic!("{n}: {names:?}"))
    };
    assert_eq!(
        recs[at("BufferVa")].ext(),
        Ext::BufferVa {
            buffer: s.vb,
            va: 1 << 32,
            len: 4096
        }
    );
    let call = at("IndirectCall");
    assert_eq!(
        names[call..call + 6],
        [
            "IndirectCall",
            "IndirectCount",
            "DrawIndirect",
            "IndirectCount",
            "DrawIndirect",
            "IndirectCallEnd"
        ],
        "{names:?}"
    );
    assert_eq!(
        recs[call].ext(),
        Ext::IndirectCall {
            args: s.vb,
            first: 8,
            stride: 24,
            n: 2,
            at: 8,
            ops: vmmate_gpucmd::List::Slice(&words),
        }
    );
    // an older consumer gets no ranges
    let (mut old, old_log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_CALL - 1);
    let s = triangle_objects(&mut old);
    settle(&mut old, &old_log);
    assert!(!old.supports_indirect_call());
    old.buffer_va(s.vb, 1 << 32, 4096);
    old.flush();
    assert!(!ops(&take(&old_log)).iter().any(|n| n == "BufferVa"));
}

/// D3D12 ExecuteIndirect's GPU route (protocol 1.33): a counted command's gate goes out right
/// before it (after the state it syncs), for draws, indexed draws and dispatches; an older
/// consumer refuses a gate before anything is sent, and `indirect12_ready` answers the same.
#[test]
fn counted_indirect_commands_carry_their_gate_right_before() {
    use crate::indirect::Fallback;
    use crate::recorder::CountGate;
    let gate = |buffer, index| {
        Some(CountGate {
            buffer,
            offset: if buffer == 0 { 0 } else { 4 },
            index,
            work: 64,
        })
    };
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_COUNT);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    assert_eq!(r.indirect12_ready(true, true), Ok(()));
    assert_eq!(
        r.draw_indirect_gated(s.vb, 16, false, gate(s.vb, 0)),
        Ok(())
    );
    r.set_index_buffer(s.vb, 57, 4);
    assert_eq!(r.draw_indirect_gated(s.vb, 36, true, gate(s.vb, 1)), Ok(()));
    assert_eq!(r.dispatch_indirect_gated(s.vb, 8, gate(s.vb, 2)), Ok(()));
    // a gate without a count buffer still goes out (it carries the work cap)
    assert_eq!(r.draw_indirect_gated(s.vb, 0, false, gate(0, 3)), Ok(()));
    // an unaligned count runs nothing
    assert_eq!(
        r.dispatch_indirect_gated(
            s.vb,
            0,
            Some(CountGate {
                buffer: s.vb,
                offset: 2,
                index: 0,
                work: 0,
            })
        ),
        Ok(())
    );
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let gates: Vec<usize> = (0..names.len())
        .filter(|&i| names[i] == "IndirectCount")
        .collect();
    assert_eq!(gates.len(), 4, "{names:?}");
    let next: Vec<Ext<'_>> = gates.iter().map(|&i| recs[i + 1].ext()).collect();
    assert_eq!(
        next,
        [
            Ext::DrawIndirect {
                buffer: s.vb,
                offset: 16
            },
            Ext::DrawIndexedIndirect {
                buffer: s.vb,
                offset: 36
            },
            Ext::DispatchIndirect {
                buffer: s.vb,
                offset: 8
            },
            Ext::DrawIndirect {
                buffer: s.vb,
                offset: 0
            },
        ]
    );
    for (k, &i) in gates.iter().enumerate() {
        let buffer = if k == 3 { 0 } else { s.vb };
        assert_eq!(
            recs[i].ext(),
            Ext::IndirectCount {
                buffer,
                offset: if k == 3 { 0 } else { 4 },
                index: k as u32,
                work: 64,
            }
        );
    }
    assert_eq!(
        names.iter().filter(|n| n.contains("Indirect")).count(),
        8,
        "the refused gates sent no command: {names:?}"
    );
    assert_eq!(r.stats().buffer_readbacks, 0);

    // a consumer without count gates: refused before anything goes out; ungated still runs
    let (mut old, old_log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_COUNT - 1);
    let s = triangle_objects(&mut old);
    let (_, t) = target(&mut old);
    old.set_render_targets(&[t], None);
    bind_triangle(&mut old, &s);
    settle(&mut old, &old_log);
    assert_eq!(old.indirect12_ready(true, true), Err(Fallback::Consumer));
    assert_eq!(old.indirect12_ready(true, false), Err(Fallback::Consumer));
    assert_eq!(old.indirect12_ready(false, true), Ok(()));
    assert_eq!(
        old.draw_indirect_gated(s.vb, 0, false, gate(s.vb, 0)),
        Err(Fallback::Consumer)
    );
    assert_eq!(
        old.dispatch_indirect_gated(s.vb, 0, gate(s.vb, 0)),
        Err(Fallback::Consumer)
    );
    assert_eq!(old.draw_indirect_gated(s.vb, 0, false, None), Ok(()));
    assert_eq!(old.dispatch_indirect_gated(s.vb, 0, None), Ok(()));
    old.flush();
    let names = ops(&take(&old_log));
    assert!(!names.iter().any(|n| n == "IndirectCount"), "{names:?}");
    assert_eq!(
        names.iter().filter(|n| n.contains("Indirect")).count(),
        2,
        "{names:?}"
    );
    // before indirect draws (1.24) only dispatches take the route
    let (pre, _) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT - 1);
    assert_eq!(pre.indirect12_ready(false, false), Ok(()));
    assert_eq!(pre.indirect12_ready(false, true), Err(Fallback::Consumer));
}

/// Small DEFAULT-usage constant buffers updated with UpdateSubresource stay on the
/// producer side: no UpdateSubresource goes out, each draw that sees new contents sends
/// the bound range as SetConstantBytes; a copy turns the buffer back into a normal one
/// (its contents first written to the executor's buffer).
#[test]
fn small_constant_buffers_travel_inline() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    let init = [1u8; 64];
    let cb = r.create_buffer(
        BufferDesc {
            size: 64,
            bind_flags: 4,
            ..Default::default()
        },
        Some(&init),
    );
    let other = r.create_buffer(
        BufferDesc {
            size: 64,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    let sent = |recs: &[Rec]| -> Vec<(String, Vec<u8>)> {
        recs.iter()
            .filter_map(|x| match decode_any_record(&x.bytes).expect("decodes") {
                Any::Core(Cmd::SetConstantBytes { slot, bytes, .. }) => {
                    Some((format!("bytes{slot}"), bytes.to_vec()))
                }
                Any::Core(Cmd::SetConstantBuffer { slot, buffer, .. }) => {
                    Some((format!("buffer{slot}:{buffer}"), Vec::new()))
                }
                Any::Core(Cmd::UpdateSubresource { id, .. }) => {
                    Some((format!("update{id}"), Vec::new()))
                }
                _ => None,
            })
            .collect()
    };
    r.set_constant_buffers(ShaderStage::Pixel, 2, &[cb]);
    r.draw(3, 1, 0, 0);
    r.draw(3, 1, 0, 0); // unchanged: nothing resent
    r.update_buffer(cb, 16, &[9u8; 16]);
    r.update_buffer(cb, 0, &[5u8; 4]);
    r.draw(3, 1, 0, 0);
    // a D3D11.1 range: the bound 16 bytes only
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 2, &[cb], Some((&[1], &[1])));
    r.draw(3, 1, 0, 0);
    r.flush();
    let mut second = init.to_vec();
    second[16..32].fill(9);
    second[..4].fill(5);
    assert_eq!(
        sent(&take(&log)),
        vec![
            ("bytes2".into(), init.to_vec()),
            ("bytes2".into(), second),
            ("bytes2".into(), vec![9u8; 16]),
        ]
    );
    let st = r.stats();
    assert_eq!(
        (st.inline_updates, st.inline_sends, st.materialized),
        (2, 3, 0)
    );

    // A copy out of it: its contents reach the executor's buffer first, then it is an
    // ordinary buffer (updates go out, the slot is bound as a buffer).
    r.copy_resource(other, cb);
    r.update_buffer(cb, 0, &[7u8; 4]);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let got = sent(&recs);
    let names: Vec<&str> = got.iter().map(|g| g.0.as_str()).collect();
    assert_eq!(
        names,
        [
            format!("update{other}"),
            format!("update{cb}"),
            format!("update{cb}"),
            format!("buffer2:{cb}")
        ]
    );
    assert_eq!(recs.iter().filter(|x| x.op() == "CopyResource").count(), 1);
    assert_eq!(r.stats().materialized, 2, "both sides of the copy");

    // DYNAMIC constant buffers (Map/Unmap: whole contents at Unmap) are inline too;
    // other bind flags or sizes past 4 KiB are not.
    let desc = |size, bind_flags, usage| BufferDesc {
        size,
        bind_flags,
        usage,
        cpu_access: 0x10000,
        ..Default::default()
    };
    let dynamic = r.create_buffer(desc(256, 4, 2), None);
    let big = r.create_buffer(desc(8192, 4, 2), None);
    let vb = r.create_buffer(desc(256, 1, 2), None);
    assert!(r.is_inline(dynamic));
    assert!(!r.is_inline(big) && !r.is_inline(vb));
}

/// Protocol 1.6: a bound geometry shader and its stage's bindings are sent with the
/// draw (once per pass, the consumer starts each pass without one) instead of the draw
/// being skipped; unbinding it is sent too.
#[test]
fn geometry_shader_draws_are_sent() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    assert!(r.executes_geometry());
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.set_shader(ShaderStage::Geometry, 77);
    r.set_unexecuted_stage(ShaderStage::Geometry, false);
    r.set_constant_buffers(ShaderStage::Geometry, 1, &[s.vb]);
    r.draw(3, 1, 0, 0);
    r.draw(3, 1, 0, 0);
    r.set_shader(ShaderStage::Geometry, 0);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    assert_eq!(r.stats().skipped_draws, 0);
    assert_eq!(
        ops(&recs),
        [
            "BeginPass",
            "SetState",
            "SetDynamic",
            "SetViewports",
            "SetVertexBuffers",
            "SetGeometryShader",
            "SetConstantBuffer",
            "Draw",
            "Draw",
            "SetGeometryShader",
            "Draw",
            "EndPass",
            "Fence",
        ]
    );
    assert!(matches!(
        recs[5].ext(),
        Ext::SetGeometryShader { shader: 77 }
    ));
    assert!(matches!(
        recs[6].cmd(),
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Geometry,
            slot: 1,
            ..
        }
    ));
    assert!(matches!(
        recs[9].ext(),
        Ext::SetGeometryShader { shader: 0 }
    ));
}

/// Protocol 1.20: a hull + domain pair goes with the draw as `SetTessShaders` (once per pass;
/// half a pair goes as none), with the stages' bindings; heap tables of those stages too. An
/// older consumer gets neither the pair nor the stages' bindings or heap tables.
#[test]
fn tessellation_shaders_and_bindings_are_sent() {
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    assert!(r.executes_tessellation());
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.set_topology(35); // 3-control-point patch list
    r.set_shader(ShaderStage::Hull, 70);
    r.set_shader(ShaderStage::Domain, 71);
    r.set_constant_buffers(ShaderStage::Hull, 0, &[s.vb]);
    r.set_samplers(ShaderStage::Domain, 2, &[44]);
    r.heap_tables(ShaderStage::Domain, 5, 0, &[0]);
    r.draw(3, 1, 0, 0);
    r.draw(3, 1, 0, 0);
    // half a pair: none
    r.set_shader(ShaderStage::Domain, 0);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let tess: Vec<_> = recs
        .iter()
        .filter_map(|x| match x.any() {
            Any::Ext(Ext::SetTessShaders { hs, ds }) => Some((hs, ds)),
            _ => None,
        })
        .collect();
    assert_eq!(tess, [(70, 71), (0, 0)], "{names:?}");
    assert!(recs.iter().any(|x| matches!(
        x.any(),
        Any::Core(Cmd::SetConstantBuffer {
            stage: ShaderStage::Hull,
            slot: 0,
            ..
        })
    )));
    assert!(recs.iter().any(|x| matches!(
        x.any(),
        Any::Core(Cmd::SetSamplers {
            stage: ShaderStage::Domain,
            start_slot: 2,
            ..
        })
    )));
    assert!(names.iter().any(|n| n == "HeapTables"), "{names:?}");
    assert_eq!(names.iter().filter(|n| *n == "Draw").count(), 3);

    // a 1.19 consumer: no pair, no hull / domain bindings or heap tables
    let (mut r, log) = recorder_v(19);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    assert!(!r.executes_tessellation());
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.set_shader(ShaderStage::Hull, 70);
    r.set_shader(ShaderStage::Domain, 71);
    r.set_constant_buffers(ShaderStage::Hull, 0, &[s.vb]);
    r.heap_tables(ShaderStage::Hull, 5, 0, &[0]);
    r.heap_tables(ShaderStage::Pixel, 5, 0, &[0]);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    assert!(!names.iter().any(|n| n == "SetTessShaders"), "{names:?}");
    assert_eq!(names.iter().filter(|n| *n == "HeapTables").count(), 1);
    assert!(!recs.iter().any(|x| matches!(
        x.any(),
        Any::Core(Cmd::SetConstantBuffer {
            stage: ShaderStage::Hull,
            ..
        })
    )));
}

/// D3D12 DispatchMesh (d3d12-mesh.md): grids D3D12 does not run and indirect arguments
/// without a buffer or unaligned send nothing; a consumer older than `MINOR_MESH` gets no
/// DispatchMesh (its mesh pipelines are refused at creation too); one at it gets each command
/// after the draw state.
#[test]
fn dispatch_mesh_is_sent_only_to_a_mesh_consumer() {
    use crate::recorder::mesh_grid;
    assert_eq!(mesh_grid([2, 3, 4], None), Some([2, 3, 4, 0, 0]));
    assert_eq!(mesh_grid([65535, 64, 1], None), Some([65535, 64, 1, 0, 0]));
    for g in [
        [0, 1, 1],
        [1, 0, 1],
        [1, 1, 0],
        [65536, 1, 1],
        [4096, 1025, 1],
        [u32::MAX; 3],
    ] {
        assert_eq!(mesh_grid(g, None), None, "{g:?}");
    }
    assert_eq!(mesh_grid([9, 9, 9], Some((5, 12))), Some([0, 0, 0, 5, 12]));
    assert_eq!(mesh_grid([1, 1, 1], Some((0, 0))), None);
    assert_eq!(mesh_grid([1, 1, 1], Some((5, 6))), None);

    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.dispatch_mesh(0, [1, 1, 1], None);
    r.dispatch_mesh(7, [2, 1, 1], None);
    r.dispatch_mesh(0, [3, 3, 3], Some((s.vb, 16)));
    r.dispatch_mesh(0, [0, 1, 1], None);
    r.dispatch_mesh(0, [1, 1, 1], Some((s.vb, 2)));
    r.flush();
    let recs = take(&log);
    let sent: Vec<[u32; 6]> = recs
        .iter()
        .filter_map(|x| match x.any() {
            Any::Ext(Ext::DispatchMesh {
                amplification,
                x,
                y,
                z,
                buffer,
                offset,
            }) => Some([amplification, x, y, z, buffer, offset]),
            _ => None,
        })
        .collect();
    assert_eq!(sent, r.test_mesh);
    if !r.executes_mesh() {
        // (a consumer below MINOR_MESH: nothing is sent)
        assert!(sent.is_empty());
        return;
    }
    assert_eq!(
        sent,
        [
            [0, 1, 1, 1, 0, 0],
            [7, 2, 1, 1, 0, 0],
            [0, 0, 0, 0, s.vb, 16]
        ]
    );
    let names = ops(&recs);
    let first = names
        .iter()
        .position(|n| n == "DispatchMesh")
        .expect("sent");
    assert!(names[..first].iter().any(|n| n == "SetState"), "{names:?}");
}

/// The dirty windows of `sync` (only slots set since the last draw are compared) record exactly
/// what comparing every slot at every draw records: two recorders, one with `full_sync`, get the
/// same random binding/update/draw sequences (inline and plain constant buffers, constant bytes,
/// shader resources, samplers, pixel UAVs, vertex buffers, target changes that end passes,
/// ClearState) and must produce byte-identical streams.
#[test]
fn dirty_windows_record_what_full_compare_records() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as u32
    };
    let (mut a, la) = recorder();
    let (mut b, lb) = recorder();
    b.set_full_sync(true);
    type Op = Box<dyn Fn(&mut Recorder)>;
    let mut script: Vec<Op> = Vec::new();
    // objects: targets, inline and plain constant buffers, vertex buffers
    let mk = |r: &mut Recorder| -> (Vec<Target>, Vec<u32>, Vec<u32>) {
        let t = (0..2).map(|_| target(r).1).collect();
        let cbs = (0..4)
            .map(|i| {
                r.create_buffer(
                    BufferDesc {
                        size: 64,
                        bind_flags: if i % 2 == 0 { 4 } else { 1 },
                        ..Default::default()
                    },
                    Some(&[i as u8; 64]),
                )
            })
            .collect();
        let vbs = (0..3)
            .map(|_| {
                r.create_buffer(
                    BufferDesc {
                        size: 256,
                        bind_flags: 1,
                        ..Default::default()
                    },
                    None,
                )
            })
            .collect();
        (t, cbs, vbs)
    };
    let (ta, ca, va) = mk(&mut a);
    let (tb, cb, vb) = mk(&mut b);
    assert_eq!(
        (ca.clone(), va.clone()),
        (cb, vb),
        "same object ids on both sides"
    );
    assert_eq!(ta, tb);
    let (targets, cbs, vbufs) = (ta, ca, va);
    for _ in 0..4000 {
        let stage = [ShaderStage::Vertex, ShaderStage::Pixel][rnd(2) as usize];
        let op: Op = match rnd(11) {
            0 => {
                let t = targets[rnd(2) as usize];
                Box::new(move |r| r.set_render_targets(&[t], None))
            }
            1 => {
                let (start, n) = (rnd(16), 1 + rnd(4));
                let v: Vec<VertexBuffer> = (0..n)
                    .map(|_| VertexBuffer {
                        buffer: vbufs[rnd(3) as usize] * rnd(2),
                        offset: rnd(4) * 16,
                        stride: 16,
                    })
                    .collect();
                Box::new(move |r| r.set_vertex_buffers(start, &v))
            }
            2 => {
                let (start, n) = (rnd(14), 1 + rnd(3));
                let v: Vec<u32> = (0..n).map(|_| cbs[rnd(4) as usize] * rnd(2)).collect();
                Box::new(move |r| r.set_constant_buffers(stage, start, &v))
            }
            3 => {
                let id = cbs[rnd(4) as usize];
                let (off, val) = (rnd(4) * 16, rnd(256) as u8);
                Box::new(move |r| r.update_buffer(id, off, &[val; 16]))
            }
            4 => {
                let (slot, val) = (rnd(14), rnd(3) as u8);
                let n = rnd(3) as usize * 16;
                Box::new(move |r| r.set_constant_bytes(stage, slot, &vec![val; n]))
            }
            5 => {
                let (start, n) = (rnd(128), 1 + rnd(8));
                let v: Vec<u32> = (0..n).map(|_| rnd(5)).collect();
                Box::new(move |r| r.set_shader_resources(stage, start, &v))
            }
            6 => {
                let (start, n) = (rnd(16), 1 + rnd(4));
                let v: Vec<u32> = (0..n).map(|_| rnd(4)).collect();
                Box::new(move |r| r.set_samplers(stage, start, &v))
            }
            7 => {
                let v: Vec<u32> = (0..1 + rnd(3)).map(|_| rnd(3)).collect();
                Box::new(move |r| r.set_uavs(ShaderStage::Pixel, 0, &v, None))
            }
            8 if rnd(40) == 0 => Box::new(|r: &mut Recorder| r.clear_state()),
            8 if rnd(20) == 0 => Box::new(|r: &mut Recorder| r.flush()),
            _ => {
                let indexed = rnd(2) == 0;
                Box::new(move |r| {
                    if indexed {
                        r.draw_indexed(3, 1, 0, 0, 0)
                    } else {
                        r.draw(3, 1, 0, 0)
                    }
                })
            }
        };
        script.push(op);
    }
    for op in &script {
        op(&mut a);
        op(&mut b);
    }
    a.flush();
    b.flush();
    let (ra, rb) = (take(&la), take(&lb));
    assert!(
        ra.len() > 2000,
        "the script records a real stream ({} records)",
        ra.len()
    );
    assert_eq!(ra.len(), rb.len(), "record counts");
    for (i, (x, y)) in ra.iter().zip(&rb).enumerate() {
        assert_eq!(
            (&x.bytes, &x.data),
            (&y.bytes, &y.data),
            "record {i}: {} vs {}",
            x.op(),
            y.op()
        );
    }
}

#[test]
fn import_surface_needs_protocol_1_9() {
    let (mut r, log) = recorder();
    let (a, b) = r
        .import_surface(103, 64, 32, 0x55)
        .expect("a 1.9 consumer imports");
    assert_ne!(a, b);
    r.flush();
    let recs = take(&log);
    let imp: Vec<Ext<'_>> = recs
        .iter()
        .filter(|x| x.op() == "ImportSurface")
        .map(|x| x.ext())
        .collect();
    assert_eq!(
        imp,
        vec![Ext::ImportSurface {
            luma: a,
            chroma: b,
            format: 103,
            width: 64,
            height: 32,
            surface: 0x55,
        }]
    );
    // an older consumer: nothing recorded, no ids taken
    let mut old = Recorder::new_host().expect("recorder");
    let (base, len) = old.ring_memory();
    // SAFETY: the ring outlives the consumer (both dropped at the end of the test).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(8);
    assert_eq!(old.import_surface(103, 64, 32, 0x55), None);
}

/// A D3D9 render-target texture written with D3DRS_SRGBWRITEENABLE (subresource 0's sRGB
/// render target view) and then sampled with D3DSAMP_SRGBTEXTURE gets a shader resource
/// view, not the render target view cached under the same key (CS:S: the executor's
/// "WrongKind op 40", 2026-10-20).
#[test]
fn d3d9_srgb_srv_is_not_the_srgb_render_target_view() {
    use crate::d3d9::core::{Graveyard, ImageDesc, ImageKind, create_image};
    use vmmate_d3d9::format::d3dfmt;
    use vmmate_d3d9::resource::{pool, usage};
    let (mut r, log) = recorder();
    let g = Arc::new(Graveyard::default());
    let tex = create_image(
        Some(&mut r),
        &g,
        ImageDesc {
            kind: ImageKind::Texture,
            d3dfmt: d3dfmt::A8R8G8B8,
            width: 32,
            height: 32,
            depth: 1,
            levels: 1,
            usage: usage::RENDERTARGET,
            pool: pool::DEFAULT,
            samples: 0,
            lockable: false,
        },
    )
    .expect("render-target texture");
    let rtv = tex.srgb_target(&mut r, 0).view;
    let srv = tex.srgb_srv(&mut r);
    assert_ne!(rtv, 0);
    assert_ne!(srv, 0);
    assert_ne!(srv, rtv, "the sRGB SRV is the sRGB render target view");
    assert_eq!(tex.srgb_srv(&mut r), srv, "cached");
    assert_eq!(tex.srgb_target(&mut r, 0).view, rtv, "cached");
    r.flush();
    let kinds: Vec<(u32, ViewKind)> = take(&log)
        .iter()
        .filter_map(|x| match decode_any_record(&x.bytes) {
            Ok(Any::Core(Cmd::CreateView { id, kind, .. })) => Some((id, kind)),
            _ => None,
        })
        .collect();
    assert!(kinds.contains(&(rtv, ViewKind::RenderTarget)), "{kinds:?}");
    assert!(
        kinds.contains(&(srv, ViewKind::ShaderResource)),
        "{kinds:?}"
    );
}

/// A D3D9 stream with stride 0 (every vertex reads the same element; Metal has no stride 0:
/// CS:S's "vertex stride not a nonzero multiple of 4", 2026-10-20) is fetched as
/// per-instance data that never advances (step rate u32::MAX) through a nonzero
/// multiple-of-4 placeholder stride covering its elements; stream 0 keeps its stride.
#[test]
fn d3d9_stride_zero_stream_is_constant_per_instance_data() {
    use crate::d3d9::core::{
        Core, Decl9, Graveyard, ImageDesc, ImageKind, Stream, create_buffer, create_image,
    };
    use vmmate_d3d9::format::d3dfmt;
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    use vmmate_d3d9::resource::{pool, usage};
    let (mut r, log) = recorder();
    let g = Arc::new(Graveyard::default());
    let rt = create_image(
        Some(&mut r),
        &g,
        ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt: d3dfmt::A8R8G8B8,
            width: 16,
            height: 16,
            depth: 1,
            levels: 1,
            usage: usage::RENDERTARGET,
            pool: pool::DEFAULT,
            samples: 0,
            lockable: false,
        },
    )
    .expect("render target");
    let vb0 =
        Arc::new(create_buffer(Some(&mut r), &g, 12 * 3, 0, pool::DEFAULT, 0, 0).expect("vb0"));
    let vb1 = Arc::new(create_buffer(Some(&mut r), &g, 4, 0, pool::DEFAULT, 0, 0).expect("vb1"));
    let el = |stream, offset, ty, usage| VertexElement {
        stream,
        offset,
        ty,
        method: 0,
        usage,
        usage_index: 0,
    };
    let decl = Decl9::new(
        vec![
            // POSITION
            el(0, 0, decltype::FLOAT3, 0),
            // COLOR from a stride-0 stream
            el(1, 0, decltype::D3DCOLOR, 10),
        ],
        0,
    );
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_render_target(0, Some((Arc::new(rt), 0)));
    core.set_decl(Some(Arc::new(decl)));
    core.streams[0] = Stream {
        buffer: Some(vb0.clone()),
        offset: 0,
        stride: 12,
    };
    core.streams[1] = Stream {
        buffer: Some(vb1.clone()),
        offset: 0,
        stride: 0,
    };
    // D3DPT_TRIANGLELIST, one triangle
    core.draw(&mut r, 4, 0, 1).expect("draw");
    r.flush();
    let recs = take(&log);
    let mut layout = None;
    let mut strides = None;
    for x in &recs {
        match decode_any_record(&x.bytes) {
            Ok(Any::Core(Cmd::CreateInputLayout { elements, .. })) => {
                layout = Some(
                    elements
                        .iter()
                        .map(|e| (e.input_slot, e.per_instance, e.instance_step_rate))
                        .collect::<Vec<_>>(),
                );
            }
            Ok(Any::Core(Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers,
            })) => {
                let b: Vec<VertexBuffer> = buffers.iter().collect();
                strides = Some((b[0].stride, b[1].stride, b[1].buffer == vb1.id));
            }
            _ => {}
        }
    }
    let layout = layout.expect("an input layout");
    assert!(layout.contains(&(0, false, 0)), "{layout:?}");
    assert!(layout.contains(&(1, true, u32::MAX)), "{layout:?}");
    let (s0, s1, bound) = strides.expect("vertex buffers");
    assert_eq!(s0, 12);
    assert!(bound, "stream 1 is the app's buffer");
    assert!(s1 >= 4 && s1.is_multiple_of(4), "placeholder stride {s1}");
}

/// docs/specs/d3d9-tables.md K-14: a draw from a vertex buffer in D3DPOOL_SYSTEMMEM (which has
/// no executor buffer) draws like one from a pointer: the buffer's bytes from the stream offset
/// go up with the draw, stream 0 is bound to them, and the draw is recorded.
#[test]
fn d3d9_system_memory_vertex_buffer_draws() {
    use crate::d3d9::core::{
        Core, Decl9, Graveyard, ImageDesc, ImageKind, Stream, create_buffer, create_image,
    };
    use vmmate_d3d9::format::d3dfmt;
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    use vmmate_d3d9::resource::{pool, usage};
    let (mut r, log) = recorder();
    let g = Arc::new(Graveyard::default());
    let rt = create_image(
        Some(&mut r),
        &g,
        ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt: d3dfmt::A8R8G8B8,
            width: 16,
            height: 16,
            depth: 1,
            levels: 1,
            usage: usage::RENDERTARGET,
            pool: pool::DEFAULT,
            samples: 0,
            lockable: false,
        },
    )
    .expect("render target");
    let vb = Arc::new(
        create_buffer(Some(&mut r), &g, 4 + 12 * 3, 0, pool::SYSTEMMEM, 0, 0).expect("vb"),
    );
    assert_eq!(vb.id, 0, "no executor buffer");
    let decl = Decl9::new(
        vec![VertexElement {
            stream: 0,
            offset: 0,
            ty: decltype::FLOAT3,
            method: 0,
            usage: 0,
            usage_index: 0,
        }],
        0,
    );
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_render_target(0, Some((Arc::new(rt), 0)));
    core.set_decl(Some(Arc::new(decl)));
    core.streams[0] = Stream {
        buffer: Some(vb.clone()),
        offset: 4,
        stride: 12,
    };
    // D3DPT_TRIANGLELIST, one triangle
    core.draw(&mut r, 4, 0, 1).expect("draw");
    r.flush();
    let recs = take(&log);
    let mut slot0 = None;
    let mut draws = 0;
    for x in &recs {
        match decode_any_record(&x.bytes) {
            Ok(Any::Core(Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers,
            })) => {
                let b: Vec<VertexBuffer> = buffers.iter().collect();
                slot0 = Some((b[0].buffer, b[0].stride));
            }
            Ok(Any::Core(Cmd::Draw { .. })) => draws += 1,
            _ => {}
        }
    }
    let (buffer, stride) = slot0.expect("vertex buffers");
    assert_ne!(buffer, 0, "stream 0 bound to the uploaded bytes");
    assert_eq!(stride, 12);
    assert_eq!(draws, 1);
}

/// K-14 with system-memory streams, as the executor sees them (each buffer's latest
/// BufferMemory when the draw runs): two streams of 720,000 bytes in one draw (more than the
/// 1 MB streaming buffer together) each read their own bytes; a few vertices drawn from an
/// 8 MB stream go up alone, rebased to vertex 0, without growing the streaming buffer; an
/// indexed draw uploads the vertices its indices name and lowers its base vertex to match.
#[test]
fn d3d9_system_memory_streams_upload_what_the_draw_reads() {
    use crate::d3d9::core::{
        Buffer9, Core, Decl9, Graveyard, ImageDesc, ImageKind, Stream, create_buffer, create_image,
    };
    use vmmate_d3d9::format::d3dfmt;
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    use vmmate_d3d9::resource::{pool, usage};
    let (mut r, log) = recorder();
    let g = Arc::new(Graveyard::default());
    let rt = create_image(
        Some(&mut r),
        &g,
        ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt: d3dfmt::A8R8G8B8,
            width: 16,
            height: 16,
            depth: 1,
            levels: 1,
            usage: usage::RENDERTARGET,
            pool: pool::DEFAULT,
            samples: 0,
            lockable: false,
        },
    )
    .expect("render target");
    let buffer =
        |r: &mut Recorder, size: u32, pool_: u32, format: u32, bytes: &dyn Fn(usize) -> u8| {
            let b =
                Arc::new(create_buffer(Some(r), &g, size, 0, pool_, 0, format).expect("buffer"));
            let p = b.lock(r, 0, 0, 0).expect("lock");
            for i in 0..size as usize {
                // SAFETY: the lock covers the buffer's `size` bytes.
                unsafe { *p.add(i) = bytes(i) };
            }
            b.unlock(r).expect("unlock");
            b
        };
    let word = |seed: u32| move |i: usize| ((i as u32 / 4) ^ seed).to_le_bytes()[i % 4];
    let element = |stream: u16, usage: u8| VertexElement {
        stream,
        offset: 0,
        ty: decltype::FLOAT3,
        method: 0,
        usage,
        usage_index: 0,
    };
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_render_target(0, Some((Arc::new(rt), 0)));
    core.set_decl(Some(Arc::new(Decl9::new(
        vec![element(0, 0), element(1, 3)],
        0,
    ))));
    let stream = |b: &Arc<Buffer9>, offset: u32| Stream {
        buffer: Some(b.clone()),
        offset,
        stride: 12,
    };
    // (draw's start or base vertex, the bytes slots 0 and 1 read, `want` long from their offsets)
    let mut memory: Vec<(u32, u64, u64)> = Vec::new();
    let mut draws = |r: &mut Recorder, want: [usize; 2]| {
        r.flush();
        let mut bound = [(0, 0); 2];
        let mut seen = Vec::new();
        for x in take(&log) {
            let start = match decode_any_record(&x.bytes) {
                Ok(Any::Ext(Ext::BufferMemory { buffer, addr, len })) => {
                    assert!(len <= 2 << 20, "streaming buffer grown to {len} bytes");
                    memory.push((buffer, addr, len));
                    continue;
                }
                Ok(Any::Core(Cmd::SetVertexBuffers {
                    start_slot: 0,
                    buffers,
                })) => {
                    let b: Vec<VertexBuffer> = buffers.iter().collect();
                    bound = [(b[0].buffer, b[0].offset), (b[1].buffer, b[1].offset)];
                    continue;
                }
                Ok(Any::Core(Cmd::Draw { start_vertex, .. })) => i64::from(start_vertex),
                Ok(Any::Core(Cmd::DrawIndexed { base_vertex, .. })) => i64::from(base_vertex),
                _ => continue,
            };
            let read: Vec<Vec<u8>> = (0..2)
                .map(|s| {
                    if want[s] == 0 {
                        return Vec::new();
                    }
                    let (id, off) = bound[s];
                    let &(_, addr, len) = memory
                        .iter()
                        .rev()
                        .find(|m| m.0 == id)
                        .expect("slot bound to streaming memory");
                    assert!(u64::from(off) + want[s] as u64 <= len);
                    // SAFETY: in the streaming buffer's region, which `core` keeps alive.
                    unsafe {
                        std::slice::from_raw_parts((addr + u64::from(off)) as *const u8, want[s])
                    }
                    .to_vec()
                })
                .collect();
            seen.push((start, read));
        }
        seen
    };
    let a = buffer(&mut r, 720_000, pool::SYSTEMMEM, 0, &word(0xa000_0000));
    let b = buffer(&mut r, 720_000, pool::SCRATCH, 0, &word(0xb000_0000));
    core.streams[0] = stream(&a, 0);
    core.streams[1] = stream(&b, 0);
    // D3DPT_TRIANGLELIST, all 60,000 vertices
    core.draw(&mut r, 4, 0, 20_000).expect("draw");
    let seen = draws(&mut r, [720_000, 720_000]);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, 0);
    let contents = |b: &Arc<Buffer9>| b.data.lock().expect("data").contents().to_vec();
    assert!(seen[0].1[0] == contents(&a), "stream 0 reads its own bytes");
    assert!(seen[0].1[1] == contents(&b), "stream 1 reads its own bytes");
    // vertices 150,000..150,006 of an 8 MB stream at offset 4
    let big = buffer(&mut r, 8 << 20, pool::SYSTEMMEM, 0, &word(0xc000_0000));
    core.streams[0] = stream(&big, 4);
    core.streams[1] = Stream::default();
    core.draw(&mut r, 4, 150_000, 2).expect("draw");
    let seen = draws(&mut r, [72, 0]);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, 0, "rebased to vertex 0");
    let at = 4 + 150_000 * 12;
    assert!(seen[0].1[0] == contents(&big)[at..at + 72]);
    // indices 7, 3, 5 with base vertex 100,000: vertices 100,003..100,008 go up
    let ib = buffer(&mut r, 6, pool::DEFAULT, d3dfmt::INDEX16, &|i| {
        [7, 0, 3, 0, 5, 0][i]
    });
    core.indices = Some(ib);
    core.draw_indexed(&mut r, 4, 100_000, 0, 1).expect("draw");
    let seen = draws(&mut r, [60, 0]);
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].0, -3,
        "indices 7, 3, 5 read vertices 4, 0, 2 of the upload"
    );
    let at = 4 + 100_003 * 12;
    assert!(seen[0].1[0] == contents(&big)[at..at + 60]);
}

/// K-14a: an indexed draw from a D3DPOOL_SYSTEMMEM index buffer reads the indices its start
/// index and count name from the buffer's contents at the draw, for INDEX16 and INDEX32 with a
/// vertex buffer in the default, managed and system-memory pools: they go up to the streaming
/// index buffer; a Lock and Unlock before the next draw changes what it reads, with no new
/// SetIndices. A range past the buffer's end draws the primitives whose indices it holds and
/// none of the others, and returns D3D_OK.
#[test]
fn d3d9_system_memory_index_buffers_upload_the_indices_the_draw_reads() {
    use crate::d3d9::core::{
        Buffer9, Core, Decl9, Graveyard, ImageDesc, ImageKind, Stream, create_buffer, create_image,
    };
    use vmmate_d3d9::format::{d3dfmt, dxgi};
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    use vmmate_d3d9::resource::{pool, usage};
    let (mut r, log) = recorder();
    let g = Arc::new(Graveyard::default());
    let rt = create_image(
        Some(&mut r),
        &g,
        ImageDesc {
            kind: ImageKind::RenderTarget,
            d3dfmt: d3dfmt::A8R8G8B8,
            width: 16,
            height: 16,
            depth: 1,
            levels: 1,
            usage: usage::RENDERTARGET,
            pool: pool::DEFAULT,
            samples: 0,
            lockable: false,
        },
    )
    .expect("render target");
    let fill = |r: &mut Recorder, b: &Buffer9, bytes: &[u8]| {
        let p = b.lock(r, 0, 0, 0).expect("lock");
        for (i, x) in bytes.iter().enumerate() {
            // SAFETY: the lock covers the whole buffer, at least `bytes.len()` bytes.
            unsafe { *p.add(i) = *x };
        }
        b.unlock(r).expect("unlock");
    };
    let buffer = |r: &mut Recorder, pool_: u32, format: u32, bytes: &[u8]| {
        let size = bytes.len() as u32;
        let b = Arc::new(create_buffer(Some(r), &g, size, 0, pool_, 0, format).expect("buffer"));
        fill(r, &b, bytes);
        b
    };
    let mut core = Core::new(g.clone(), 16, 16, false);
    core.set_render_target(0, Some((Arc::new(rt), 0)));
    core.set_decl(Some(Arc::new(Decl9::new(
        vec![VertexElement {
            stream: 0,
            offset: 0,
            ty: decltype::FLOAT3,
            method: 0,
            usage: 0,
            usage_index: 0,
        }],
        0,
    ))));
    let vb = |r: &mut Recorder, pool_: u32| Stream {
        buffer: Some(buffer(r, pool_, 0, &[0; 12 * 16])),
        offset: 0,
        stride: 12,
    };
    core.streams[0] = vb(&mut r, pool::DEFAULT);
    // (DXGI format, the indices read) per indexed draw
    let mut memory: Vec<(u32, u64, u64)> = Vec::new();
    let mut draws = |r: &mut Recorder| {
        r.flush();
        let mut ib = (0, 0, 0);
        let mut seen = Vec::new();
        for x in take(&log) {
            match decode_any_record(&x.bytes) {
                Ok(Any::Ext(Ext::BufferMemory { buffer, addr, len })) => {
                    memory.push((buffer, addr, len))
                }
                Ok(Any::Core(Cmd::SetIndexBuffer {
                    buffer,
                    format,
                    offset,
                })) => ib = (buffer, format, offset),
                Ok(Any::Core(Cmd::DrawIndexed {
                    index_count,
                    start_index,
                    ..
                })) => {
                    let size = if ib.1 == dxgi::R32_UINT { 4 } else { 2 };
                    let &(_, addr, len) = memory
                        .iter()
                        .rev()
                        .find(|m| m.0 == ib.0)
                        .expect("indices in streaming memory");
                    let at = u64::from(ib.2) + u64::from(start_index) * size;
                    let n = u64::from(index_count) * size;
                    assert!(at + n <= len);
                    // SAFETY: in the streaming buffer's region, which `core` keeps alive.
                    let read =
                        unsafe { std::slice::from_raw_parts((addr + at) as *const u8, n as usize) };
                    let indices: Vec<u32> = read
                        .chunks_exact(size as usize)
                        .map(|c| {
                            let mut w = [0; 4];
                            w[..c.len()].copy_from_slice(c);
                            u32::from_le_bytes(w)
                        })
                        .collect();
                    seen.push((ib.1, indices));
                }
                _ => {}
            }
        }
        seen
    };
    let words = |v: &[u16]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let ib = buffer(
        &mut r,
        pool::SYSTEMMEM,
        d3dfmt::INDEX16,
        &words(&[5, 1, 4, 2, 0, 3]),
    );
    core.indices = Some(ib.clone());
    // D3DPT_TRIANGLELIST, one triangle from index 1
    core.draw_indexed(&mut r, 4, 0, 1, 1).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![1, 4, 2])]);
    fill(&mut r, &ib, &words(&[5, 9, 8, 7, 0, 3]));
    core.draw_indexed(&mut r, 4, 0, 1, 1).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![9, 8, 7])]);
    // past the buffer: one triangle from index 4 needs 6, which the buffer does not hold
    core.draw_indexed(&mut r, 4, 0, 4, 1).expect("draw");
    assert_eq!(draws(&mut r), vec![]);
    // two triangles from index 1: the first only
    core.draw_indexed(&mut r, 4, 0, 1, 2).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![9, 8, 7])]);
    // a strip of three triangles from index 2: two
    core.draw_indexed(&mut r, 5, 0, 2, 3).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![8, 7, 0, 3])]);
    // lines: a list of two from index 3 (one), a strip of three from index 4 (one)
    core.draw_indexed(&mut r, 2, 0, 3, 2).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![7, 0])]);
    core.draw_indexed(&mut r, 3, 0, 4, 3).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![0, 3])]);
    // the record's case: two points from index 1 of a two-index buffer, one drawn
    let two = buffer(&mut r, pool::SYSTEMMEM, d3dfmt::INDEX16, &words(&[4, 6]));
    core.indices = Some(two);
    core.draw_indexed(&mut r, 1, 0, 1, 2).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R16_UINT, vec![6])]);
    for pool_ in [pool::MANAGED, pool::SYSTEMMEM] {
        core.streams[0] = vb(&mut r, pool_);
        core.indices = Some(ib.clone());
        core.draw_indexed(&mut r, 4, 0, 1, 1).expect("draw");
        assert_eq!(
            draws(&mut r),
            vec![(dxgi::R16_UINT, vec![9, 8, 7])],
            "{pool_}"
        );
    }
    core.streams[0] = vb(&mut r, pool::DEFAULT);
    let dwords: Vec<u8> = [11u32, 10, 9, 8]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    core.indices = Some(buffer(&mut r, pool::SYSTEMMEM, d3dfmt::INDEX32, &dwords));
    core.draw_indexed(&mut r, 4, 0, 1, 1).expect("draw");
    assert_eq!(draws(&mut r), vec![(dxgi::R32_UINT, vec![10, 9, 8])]);
}

/// K-12d: an FVF's D3DCOLOR blend indices are `BlendIndices::Color`, a created declaration's
/// D3DCOLOR element `BlendIndices::Zero`.
#[test]
fn d3d9_d3dcolor_blend_indices_by_declaration_kind() {
    use crate::d3d9::core::{Decl9, ff_vertex_inputs};
    use vmmate_d3d9::ff::BlendIndices;
    use vmmate_d3d9::fvf::{VertexElement, decltype};
    let e = |usage: u8, ty: u8, offset: u16| VertexElement {
        stream: 0,
        offset,
        ty,
        method: 0,
        usage,
        usage_index: 0,
    };
    let elems = vec![
        e(0, decltype::FLOAT3, 0),
        e(1, decltype::FLOAT1, 12),
        e(2, decltype::D3DCOLOR, 16),
    ];
    let created = Decl9::new(elems.clone(), 0);
    assert_eq!(ff_vertex_inputs(&created).blend_indices, BlendIndices::Zero);
    let fvf = Decl9 {
        from_fvf: true,
        ..Decl9::new(elems, 0)
    };
    assert_eq!(ff_vertex_inputs(&fvf).blend_indices, BlendIndices::Color);
}

/// docs/specs/d3d9-tables.md section Q at the device (core.rs `set_fvf`, `set_decl`, `Decl9`):
/// FV-3a, SetFVF(0) makes a declaration with no elements current and GetFVF answers 0, with no
/// declaration and with one; FV-6, a non-zero code makes FV-2's (or FV-3's) declaration current
/// and GetFVF's answer (`Decl9::fvf`) is the code as given, also for FV-3's codes, whose 0x4004
/// to 0x400E alone give an empty declaration; a created declaration answers FV-4 of its elements,
/// also after SetFVF of a code other than XYZ. K-12d: SetFVF marks `Decl9::from_fvf` and a
/// created declaration leaves it false.
#[test]
fn d3d9_fvf_and_declaration_at_the_device() {
    use crate::d3d9::core::{Core, Decl9, Graveyard};
    use vmmate_d3d9::fvf::{self, d3dfvf::*};
    let mut core = Core::new(Arc::new(Graveyard::default()), 16, 16, false);
    let empty = |core: &Core| {
        let d = core.decl.as_ref().expect("a declaration");
        (d.fvf, d.elements.len())
    };
    assert!(core.decl.is_none());
    core.set_fvf(0);
    assert_eq!(empty(&core), (0, 0), "SetFVF(0) with no declaration");
    let code = XYZ | DIFFUSE | (1 << TEXCOUNT_SHIFT);
    core.set_fvf(code);
    let d = core.decl.clone().expect("a declaration");
    assert_eq!((d.fvf, d.from_fvf), (code, true));
    assert_eq!(d.elements, fvf::from_fvf(code));
    core.set_fvf(0x042);
    core.set_fvf(0);
    assert_eq!(empty(&core), (0, 0), "SetFVF(0) after 0x042");
    for code in [
        0x4000,
        0x4004,
        0x400e | DIFFUSE,
        DIFFUSE,
        0x4040,
        XYZ | 1,
        XYZ | 0x2000,
        XYZRHW | NORMAL,
        XYZ | TEXCOUNT_MASK,
        XYZ | 0x8000_0000,
        XYZB5,
    ] {
        core.set_fvf(code);
        let d = core.decl.clone().expect("a declaration");
        assert_eq!((d.fvf, d.from_fvf), (code, true), "{code:#x}");
        assert_eq!(d.elements, fvf::from_fvf(code), "{code:#x}");
    }
    let d = core.decl.clone().unwrap();
    assert_eq!((d.fvf, d.elements.len()), (XYZB5, 3));
    core.set_fvf(0x4004);
    assert!(core.decl.as_ref().unwrap().elements.is_empty());
    let created = Arc::new(Decl9::new(fvf::from_fvf(code), 0));
    assert_eq!((created.fvf, created.from_fvf), (code, false));
    core.set_decl(Some(created.clone()));
    core.set_fvf(0);
    assert_eq!(
        empty(&core),
        (0, 0),
        "SetFVF(0) after a created declaration"
    );
    let blend = Decl9::new(fvf::from_fvf(XYZB1), 0);
    assert_eq!((blend.fvf, blend.from_fvf), (XYZB1, false));
    // FV-4 item 4 after SetFVF(XYZRHW): POSITION 1, NORMAL 1 and set 1 without set 0 are left out
    let pos = fvf::from_fvf(XYZ)[0];
    for usage in [
        vmmate_d3d9::abi::usage::POSITION,
        vmmate_d3d9::abi::usage::NORMAL,
    ] {
        let one = fvf::VertexElement {
            offset: 12,
            usage,
            usage_index: 1,
            ..pos
        };
        core.set_fvf(XYZRHW);
        core.set_decl(Some(Arc::new(Decl9::new(vec![pos, one], 0))));
        assert_eq!(empty(&core), (XYZ, 2), "usage {usage} 1");
    }
    let set1 = fvf::VertexElement {
        offset: 12,
        ty: fvf::decltype::FLOAT2,
        usage: vmmate_d3d9::abi::usage::TEXCOORD,
        usage_index: 1,
        ..pos
    };
    core.set_fvf(XYZRHW);
    core.set_decl(Some(Arc::new(Decl9::new(vec![pos, set1], 0))));
    assert_eq!(empty(&core), (XYZ, 2), "set 1 without set 0");
    core.set_decl(None);
    assert!(
        core.decl.is_none(),
        "GetFVF after SetVertexDeclaration(NULL) is 0"
    );
}

/// The device's cache of FVF declarations is bounded: codes an application no longer uses are
/// dropped once it has named many more, the current declaration stays, and a dropped code
/// gets its declaration again (FV-6).
#[test]
fn d3d9_fvf_declarations_are_bounded() {
    use crate::d3d9::core::{Core, Graveyard};
    use vmmate_d3d9::fvf::{self, d3dfvf::*};
    let mut core = Core::new(Arc::new(Graveyard::default()), 16, 16, false);
    let first = XYZ | DIFFUSE;
    core.set_fvf(first);
    let weak = Arc::downgrade(core.decl.as_ref().unwrap());
    core.set_fvf(first);
    assert!(Arc::ptr_eq(
        &weak.upgrade().expect("cached"),
        core.decl.as_ref().unwrap()
    ));
    // the size bits of sets beyond the count are ignored (FV-3): 1000 codes, one declaration
    for n in 1..=1000u32 {
        let code = XYZ | (n << 16);
        core.set_fvf(code);
        let d = core.decl.as_ref().expect("a declaration");
        assert_eq!((d.fvf, d.elements.len()), (code, 1), "{code:#x}");
    }
    assert!(
        weak.upgrade().is_none(),
        "the first code's declaration is kept"
    );
    core.set_fvf(first);
    let d = core.decl.as_ref().unwrap();
    assert_eq!((d.fvf, d.from_fvf), (first, true));
    assert_eq!(d.elements, fvf::from_fvf(first));
}

/// docs/specs/d3d9-tables.md section M at the device (core.rs `fog`, `fog_depth`, `ps_vmm`):
/// FG-2, no fog with FOGENABLE off whatever the modes; FG-5, FOGTABLEMODE's formula wins over
/// vertex fog; FG-6, vertex fog without a table mode; FG-8, none after ps_3_0; FG-7b, z-based
/// table fog reads FOG0's clip z and w after the fixed function and vs_1/2 and the pixel's z
/// after vs_3_0; FG-7a, a perspective projection makes it w-fog; FG-4 and FG-1, FOGCOLOR and the
/// fog registers in the pixel constants.
#[test]
fn d3d9_fog_choice_and_constants() {
    use crate::d3d9::core::{Core, Graveyard};
    use vmmate_d3d9::abi::{Fog, ps_vmm};
    use vmmate_d3d9::ff::IDENTITY;
    use vmmate_d3d9::ff::d3d::{fog, rs};
    let mut core = Core::new(Arc::new(Graveyard::default()), 16, 16, false);
    let set = |core: &mut Core, s: usize, v: u32| core.set_render_state(s as u32, v);
    set(&mut core, rs::FOGTABLEMODE, fog::EXP);
    set(&mut core, rs::FOGVERTEXMODE, fog::LINEAR);
    assert_eq!(core.fog(false), Fog::None);
    set(&mut core, rs::FOGENABLE, 1);
    assert_eq!(core.fog(false), Fog::Exp);
    assert_eq!(core.fog(true), Fog::None);
    for (mode, f) in [
        (fog::LINEAR, Fog::Linear),
        (fog::EXP2, Fog::Exp2),
        (fog::NONE, Fog::Vertex),
    ] {
        set(&mut core, rs::FOGTABLEMODE, mode);
        assert_eq!(core.fog(false), f);
    }
    assert_eq!(core.fog_depth(Fog::Linear, true), (false, true));
    assert_eq!(core.fog_depth(Fog::Exp2, true), (false, true));
    assert_eq!(core.fog_depth(Fog::Linear, false), (false, false));
    assert_eq!(core.fog_depth(Fog::Vertex, true), (false, false));
    let mut p = IDENTITY;
    p[2][3] = 1.0;
    p[3][3] = 0.0;
    core.set_transform(3, p);
    assert_eq!(core.fog_depth(Fog::Linear, true), (true, false));
    assert_eq!(core.fog_depth(Fog::Exp, false), (true, false));
    assert_eq!(core.fog_depth(Fog::Vertex, true), (false, false));
    set(&mut core, rs::FOGCOLOR, 0x8033_6699);
    set(&mut core, rs::FOGSTART, 0.25f32.to_bits());
    set(&mut core, rs::FOGEND, 0.75f32.to_bits());
    set(&mut core, rs::FOGDENSITY, 3.0f32.to_bits());
    let c = core.ps_vmm();
    let fc = c[ps_vmm::FOG_COLOR as usize];
    assert_eq!(
        [fc[0], fc[1], fc[2]],
        [
            0x33 as f32 / 255.0,
            0x66 as f32 / 255.0,
            0x99 as f32 / 255.0
        ]
    );
    assert_eq!(c[ps_vmm::FOG_PARAMS as usize], [0.25, 0.75, 3.0, 2.0]);
    // FG-6d: vertex fog beside a vs_3_0 shader without a fog output adds FOG0 to its outputs
    use vmmate_d3d9::abi::{Semantic, ShaderInfo, usage};
    let fog0 = Semantic::new(usage::FOG, 0);
    let vs = |major: u8, varyings: Vec<Semantic>| ShaderInfo {
        vertex: true,
        major,
        varyings,
        ..Default::default()
    };
    let added = |core: &Core, ps_sm3: bool, info: &ShaderInfo| {
        let mut extra = Vec::new();
        core.fg6d_fog_output(ps_sm3, info, &mut extra);
        extra
    };
    set(&mut core, rs::FOGTABLEMODE, fog::NONE);
    assert_eq!(added(&core, false, &vs(3, vec![])), vec![fog0]);
    assert_eq!(added(&core, false, &vs(3, vec![fog0])), vec![]);
    assert_eq!(added(&core, false, &vs(2, vec![])), vec![]);
    assert_eq!(added(&core, true, &vs(3, vec![])), vec![]);
    set(&mut core, rs::FOGTABLEMODE, fog::LINEAR);
    assert_eq!(added(&core, false, &vs(3, vec![])), vec![]);
    // FG-7c: the depth bias and the viewport's depth range do not change the depth fog reads
    core.set_transform(3, IDENTITY);
    set(
        &mut core,
        vmmate_d3d9::rs::d3drs::DEPTHBIAS,
        0.25f32.to_bits(),
    );
    core.set_viewport(crate::d3d9::core::Viewport9 {
        min_z: 0.25,
        max_z: 0.5,
        ..core.viewport
    });
    assert_eq!(core.fog_depth(Fog::Linear, true), (false, true));
    assert_eq!(
        core.ps_vmm()[ps_vmm::FOG_PARAMS as usize],
        [0.25, 0.75, 3.0, 2.0]
    );
}

/// Inline constant buffers bound to the compute stage travel as SetConstantBytes too (a
/// Direct3D 12 root-constants buffer read by compute shaders): no UpdateSubresource, no
/// materialize; a dispatch resends only after an update; a copy materializes the buffer
/// and the next dispatch binds the buffer itself.
#[test]
fn compute_stage_inline_constant_buffers_stay_inline() {
    let (mut r, log) = recorder();
    let cb = r.create_buffer(
        BufferDesc {
            size: 32,
            bind_flags: 4,
            ..Default::default()
        },
        Some(&[3u8; 32]),
    );
    let other = r.create_buffer(
        BufferDesc {
            size: 32,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    let cs = r.create_shader(ShaderStage::Compute, &[0u8; 4]);
    r.set_shader(ShaderStage::Compute, cs);
    r.set_constant_buffers(ShaderStage::Compute, 1, &[cb]);
    settle(&mut r, &log);
    let compute_cbs = |recs: &[Rec]| -> Vec<String> {
        recs.iter()
            .filter_map(|x| match decode_any_record(&x.bytes).expect("decodes") {
                Any::Core(Cmd::SetConstantBytes {
                    stage: ShaderStage::Compute,
                    slot,
                    bytes,
                }) => Some(format!("bytes{slot}:{}", bytes[0])),
                Any::Core(Cmd::SetConstantBuffer {
                    stage: ShaderStage::Compute,
                    slot,
                    buffer,
                    ..
                }) => Some(format!("buffer{slot}:{buffer}")),
                Any::Core(Cmd::UpdateSubresource { id, .. }) => Some(format!("update{id}")),
                _ => None,
            })
            .collect()
    };
    r.dispatch(1, 1, 1);
    r.dispatch(1, 1, 1); // unchanged: nothing resent
    r.update_buffer(cb, 0, &[8u8; 4]);
    r.dispatch(1, 1, 1);
    r.flush();
    assert_eq!(compute_cbs(&take(&log)), ["bytes1:3", "bytes1:8"]);
    assert_eq!(r.stats().materialized, 0);
    r.copy_resource(other, cb);
    r.dispatch(1, 1, 1);
    r.flush();
    assert_eq!(
        compute_cbs(&take(&log)),
        [
            format!("update{other}"),
            format!("update{cb}"),
            format!("buffer1:{cb}")
        ]
    );
}

// ---------------------------------------------------------------- state exchange
// (SwapDeviceContextState: `Recorder::exchange_state`)

/// The records after the stream's first draw (the draw that opened the pass and sent
/// every binding).
fn after_first_draw(recs: Vec<Rec>) -> Vec<Rec> {
    let i = recs
        .iter()
        .position(|x| x.op().starts_with("Draw"))
        .expect("a draw");
    recs.into_iter().skip(i + 1).collect()
}

/// The binding and pass commands of a stream (what a state change makes the next draw send).
fn binding_ops(recs: &[Rec]) -> Vec<String> {
    ops(recs)
        .into_iter()
        .filter(|o| o.starts_with("Set") || o == "BeginPass" || o == "EndPass")
        .collect()
}

/// Exchanging in a state equal to the current one, and back, makes the next draw send
/// nothing: Direct2D's swap pair around a draw whose state matches the app's.
#[test]
fn an_exchange_with_an_equal_state_sends_nothing() {
    let (mut r, log) = recorder();
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    r.set_shader_resources(ShaderStage::Pixel, 0, &[7; 128]);
    r.set_samplers(ShaderStage::Pixel, 0, &[3; 16]);
    // a parked state with the same bindings (made once: a fresh state has no targets, so
    // its first activation ends the pass)
    let mut s = SavedState::cleared();
    r.exchange_state(&mut s);
    r.set_render_targets(&[t], None);
    r.set_shader_resources(ShaderStage::Pixel, 0, &[7; 128]);
    r.set_samplers(ShaderStage::Pixel, 0, &[3; 16]);
    r.exchange_state(&mut s);
    settle(&mut r, &log);
    r.draw(3, 1, 0, 0);
    for _ in 0..3 {
        r.exchange_state(&mut s);
        r.draw(3, 1, 0, 0);
        r.exchange_state(&mut s);
        r.draw(3, 1, 0, 0);
    }
    r.flush();
    let recs = after_first_draw(take(&log));
    assert!(
        binding_ops(&recs).iter().all(|o| o == "EndPass"),
        "nothing re-sent: {:?}",
        binding_ops(&recs)
    );
}

/// Only the slots where the incoming state differs are sent again; the targets' pass stays
/// open when they agree and ends when they differ.
#[test]
fn an_exchange_resends_only_the_slots_that_differ() {
    let (mut r, log) = recorder();
    let (_, t) = target(&mut r);
    let (_, t2) = target(&mut r);
    r.set_render_targets(&[t], None);
    r.set_shader_resources(ShaderStage::Pixel, 0, &[7; 128]);
    let mut s = SavedState::cleared();
    r.exchange_state(&mut s);
    let mut views = [7u32; 128];
    views[40] = 9;
    r.set_render_targets(&[t], None);
    r.set_shader_resources(ShaderStage::Pixel, 0, &views);
    r.exchange_state(&mut s);
    settle(&mut r, &log);
    r.draw(3, 1, 0, 0);
    // into the other state: slot 40 differs; and back: slot 40 again
    r.exchange_state(&mut s);
    r.draw(3, 1, 0, 0);
    r.exchange_state(&mut s);
    r.draw(3, 1, 0, 0);
    let recs = {
        r.flush();
        after_first_draw(take(&log))
    };
    let srvs: Vec<(u32, usize)> = recs
        .iter()
        .filter_map(|x| match x.any() {
            Any::Core(Cmd::SetShaderResources {
                start_slot, views, ..
            }) => Some((start_slot, views.len())),
            _ => None,
        })
        .collect();
    assert_eq!(srvs, [(40, 1), (40, 1)], "one slot per exchange");
    assert!(
        !ops(&recs).iter().any(|o| o == "BeginPass"),
        "same targets: one pass"
    );
    // a state with other targets ends the pass
    r.draw(3, 1, 0, 0);
    let mut s2 = SavedState::cleared();
    r.exchange_state(&mut s2);
    r.set_render_targets(&[t2], None);
    r.exchange_state(&mut s2);
    r.draw(3, 1, 0, 0);
    r.flush();
    let o = ops(&after_first_draw(take(&log)));
    assert!(
        o.iter().any(|x| x == "EndPass") && o.iter().any(|x| x == "BeginPass"),
        "{o:?}"
    );
}

/// A state that was never active is the cleared one; the outgoing state comes back whole,
/// targets and pipeline formats included.
#[test]
fn an_exchange_round_trip_restores_the_state() {
    let (mut r, _log) = recorder();
    let (_, t) = target(&mut r);
    let vp = Viewport {
        width: 64.0,
        height: 64.0,
        max_depth: 1.0,
        ..Default::default()
    };
    r.set_render_targets(&[t], None);
    r.set_viewports(&[vp]);
    r.set_shader_resources(ShaderStage::Vertex, 127, &[5]);
    r.set_samplers(ShaderStage::Compute, 15, &[6]);
    r.set_blend_state(0, [0.5; 4], 0xf0);
    r.set_shader(ShaderStage::Geometry, 11);
    let before = (
        r.render_targets().0.to_vec(),
        r.render_targets().1,
        r.viewports().to_vec(),
        r.shader_resources(ShaderStage::Vertex).to_vec(),
        r.samplers(ShaderStage::Compute).to_vec(),
        r.blend_state(),
        r.shader(ShaderStage::Geometry),
    );
    let mut s = SavedState::cleared();
    r.exchange_state(&mut s);
    assert!(r.render_targets().0.iter().all(|x| x.view == 0));
    assert!(r.viewports().is_empty());
    assert!(
        r.shader_resources(ShaderStage::Vertex)
            .iter()
            .all(|&v| v == 0)
    );
    assert_eq!(r.shader(ShaderStage::Geometry), 0);
    r.exchange_state(&mut s);
    let after = (
        r.render_targets().0.to_vec(),
        r.render_targets().1,
        r.viewports().to_vec(),
        r.shader_resources(ShaderStage::Vertex).to_vec(),
        r.samplers(ShaderStage::Compute).to_vec(),
        r.blend_state(),
        r.shader(ShaderStage::Geometry),
    );
    assert_eq!(before, after);
}

/// Exchanges keep the dirty windows exact: random bindings, draws and exchanges among three
/// states record byte-identical streams with and without `full_sync` (every slot compared).
#[test]
fn exchanges_record_what_full_compare_records() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as u32
    };
    let (mut a, la) = recorder();
    let (mut b, lb) = recorder();
    b.set_full_sync(true);
    let ta: Vec<Target> = (0..2).map(|_| target(&mut a).1).collect();
    let tb: Vec<Target> = (0..2).map(|_| target(&mut b).1).collect();
    assert_eq!(ta, tb);
    // constant buffers, inline (DEFAULT, constant-buffer bind) and plain (vertex bind)
    let mkcb = |r: &mut Recorder| -> Vec<u32> {
        (0..4)
            .map(|i| {
                r.create_buffer(
                    BufferDesc {
                        size: 64,
                        bind_flags: if i % 2 == 0 { 4 } else { 1 },
                        ..Default::default()
                    },
                    Some(&[i as u8; 64]),
                )
            })
            .collect()
    };
    let cbs = mkcb(&mut a);
    assert_eq!(cbs, mkcb(&mut b));
    let mut sa: Vec<SavedState> = (0..2).map(|_| SavedState::cleared()).collect();
    let mut sb: Vec<SavedState> = (0..2).map(|_| SavedState::cleared()).collect();
    let mut n_exchanges = 0;
    for _ in 0..4000 {
        let stage = [ShaderStage::Vertex, ShaderStage::Pixel][rnd(2) as usize];
        match rnd(12) {
            10 => {
                let (start, n) = (rnd(14), 1 + rnd(3));
                let v: Vec<u32> = (0..n).map(|_| cbs[rnd(4) as usize] * rnd(2)).collect();
                a.set_constant_buffers(stage, start, &v);
                b.set_constant_buffers(stage, start, &v);
            }
            11 => {
                let id = cbs[rnd(4) as usize];
                let (off, val) = (rnd(4) * 16, rnd(256) as u8);
                a.update_buffer(id, off, &[val; 16]);
                b.update_buffer(id, off, &[val; 16]);
            }
            0 => {
                let t = ta[rnd(2) as usize];
                a.set_render_targets(&[t], None);
                b.set_render_targets(&[t], None);
            }
            1 => {
                let (start, n) = (rnd(128), 1 + rnd(8));
                let v: Vec<u32> = (0..n).map(|_| rnd(5)).collect();
                a.set_shader_resources(stage, start, &v);
                b.set_shader_resources(stage, start, &v);
            }
            2 => {
                let (start, n) = (rnd(16), 1 + rnd(4));
                let v: Vec<u32> = (0..n).map(|_| rnd(4)).collect();
                a.set_samplers(stage, start, &v);
                b.set_samplers(stage, start, &v);
            }
            3 => {
                let (slot, val, n) = (rnd(14), rnd(3) as u8, rnd(3) as usize * 16);
                a.set_constant_bytes(stage, slot, &vec![val; n]);
                b.set_constant_bytes(stage, slot, &vec![val; n]);
            }
            4 => {
                let v: Vec<VertexBuffer> = (0..1 + rnd(3))
                    .map(|_| VertexBuffer {
                        buffer: rnd(3),
                        offset: rnd(4) * 16,
                        stride: 16,
                    })
                    .collect();
                let start = rnd(16);
                a.set_vertex_buffers(start, &v);
                b.set_vertex_buffers(start, &v);
            }
            5 => {
                let vp = [Viewport {
                    width: 1.0 + rnd(3) as f32,
                    height: 8.0,
                    max_depth: 1.0,
                    ..Default::default()
                }];
                a.set_viewports(&vp);
                b.set_viewports(&vp);
            }
            6 => {
                let v: Vec<u32> = (0..1 + rnd(3)).map(|_| rnd(3)).collect();
                a.set_uavs(ShaderStage::Pixel, 0, &v, None);
                b.set_uavs(ShaderStage::Pixel, 0, &v, None);
            }
            7 => {
                let k = rnd(2) as usize;
                a.exchange_state(&mut sa[k]);
                b.exchange_state(&mut sb[k]);
                n_exchanges += 1;
            }
            _ => {
                a.draw(3, 1, 0, 0);
                b.draw(3, 1, 0, 0);
            }
        }
    }
    a.flush();
    b.flush();
    let (ra, rb) = (take(&la), take(&lb));
    assert!(
        n_exchanges > 200 && ra.len() > 1000,
        "{n_exchanges} exchanges, {} records",
        ra.len()
    );
    assert_eq!(ra.len(), rb.len(), "record counts");
    for (i, (x, y)) in ra.iter().zip(&rb).enumerate() {
        assert_eq!(
            (&x.bytes, &x.data),
            (&y.bytes, &y.data),
            "record {i}: {} vs {}",
            x.op(),
            y.op()
        );
    }
}

/// Recorder-side cost of SwapDeviceContextState's exchange with every SRV slot of every
/// stage bound (Direct2D's pair: its state in, the app's back). Prints ns per exchange.
#[test]
fn exchange_bench_128_srvs_bound() {
    let (mut r, log) = recorder();
    let (_, t) = target(&mut r);
    for st in [
        ShaderStage::Vertex,
        ShaderStage::Hull,
        ShaderStage::Domain,
        ShaderStage::Geometry,
        ShaderStage::Pixel,
        ShaderStage::Compute,
    ] {
        r.set_shader_resources(st, 0, &[7; 128]);
        r.set_samplers(st, 0, &[2; 16]);
        r.set_constant_buffers(st, 0, &[1; 14]);
    }
    r.set_render_targets(&[t], None);
    let mut d2d = SavedState::cleared();
    r.exchange_state(&mut d2d);
    r.set_render_targets(&[t], None);
    r.set_shader_resources(ShaderStage::Pixel, 0, &[8, 9]);
    r.exchange_state(&mut d2d);
    r.draw(3, 1, 0, 0);
    settle(&mut r, &log);
    let n = 20_000u32;
    let start = std::time::Instant::now();
    for _ in 0..n {
        r.exchange_state(&mut d2d);
        r.exchange_state(&mut d2d);
    }
    let ns = start.elapsed().as_nanos() as f64 / f64::from(2 * n);
    println!("recorder exchange bench: {ns:.0} ns/exchange (6 stages x 128 SRVs bound)");
    assert_eq!(r.shader_resources(ShaderStage::Pixel)[100], 7);
}

/// Protocol 1.22 `Ext::Upscale`: sent to a 1.22 consumer; nothing to an
/// older one (the FFX / NGX front ends then report no upscaler), nor without color or output.
#[test]
fn upscale_needs_a_1_22_consumer() {
    use vmmate_gpucmd::cmd::UpscaleParams;
    let params = UpscaleParams {
        kind: 1,
        render_width: 640,
        render_height: 360,
        jitter: [0.25, -0.25],
        motion_scale: [1.0, 1.0],
        pre_exposure: 1.0,
        flags: 1,
    };
    let (mut r, log) = recorder();
    assert!(r.upscales());
    settle(&mut r, &log);
    let ctx = r.alloc_id();
    assert!(r.upscale(ctx, (11, 12, 13), (0, 0, 14), params));
    assert!(!r.upscale(ctx, (0, 12, 13), (0, 0, 14), params), "no color");
    assert!(
        !r.upscale(0, (11, 12, 13), (0, 0, 14), params),
        "no context"
    );
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    assert_eq!(
        names.iter().filter(|n| *n == "Upscale").count(),
        1,
        "{names:?}"
    );
    assert!(recs.iter().any(|x| x.any()
        == Any::Ext(Ext::Upscale {
            context: ctx,
            color: 11,
            depth: 12,
            motion: 13,
            exposure: 0,
            reactive: 0,
            output: 14,
            params,
        })));

    let (mut r, log) = recorder_v(21);
    assert!(!r.upscales());
    settle(&mut r, &log);
    let ctx = r.alloc_id();
    assert!(!r.upscale(ctx, (11, 12, 13), (0, 0, 14), params));
    r.flush();
    assert!(!ops(&take(&log)).iter().any(|n| n == "Upscale"));
}
/// GR1 `Ext::GammaRamp`: sent when a window's ramp changes (set, replaced, cleared), never
/// for a window that has none, and not to a consumer older than the current protocol.
#[test]
fn gamma_ramp_only_on_change() {
    let gamma_recs = |log: &Log| -> Vec<(u64, usize)> {
        take(log)
            .iter()
            .filter_map(|x| match x.any() {
                Any::Ext(Ext::GammaRamp { hwnd, ramp }) => Some((hwnd, ramp.len())),
                _ => None,
            })
            .collect()
    };
    let (mut r, log) = recorder();
    settle(&mut r, &log);
    let mut inv = crate::gamma::identity();
    inv.reverse();
    r.set_gamma(5, None);
    r.flush();
    assert!(gamma_recs(&log).is_empty(), "no ramp, nothing sent");
    r.set_gamma(5, Some(&inv));
    r.set_gamma(5, Some(&inv));
    r.set_gamma(6, None);
    r.flush();
    assert_eq!(gamma_recs(&log), [(5, 384)]);
    let id = crate::gamma::identity();
    r.set_gamma(5, Some(&id));
    r.set_gamma(9, Some(&inv));
    r.set_gamma(5, None);
    r.set_gamma(5, None);
    r.flush();
    assert_eq!(gamma_recs(&log), [(5, 384), (9, 384), (5, 0)]);

    let (mut r, log) = recorder_v(vmmate_gpucmd::cmd::MINOR_GAMMA - 1);
    settle(&mut r, &log);
    r.set_gamma(5, Some(&inv));
    r.flush();
    assert!(gamma_recs(&log).is_empty(), "older consumer");

    // Past gamma::WINDOWS windows the oldest is forgotten, as the executor drops
    // it, so a later ramp for it is sent again
    let (mut r, log) = recorder();
    settle(&mut r, &log);
    let n = vmmate_gpucmd::cmd::gamma::WINDOWS as u64;
    for h in 1..=n + 1 {
        r.set_gamma(h, Some(&inv));
    }
    r.set_gamma(n + 1, Some(&inv));
    r.set_gamma(1, Some(&inv));
    r.flush();
    let sent = gamma_recs(&log);
    assert_eq!(sent.len() as u64, n + 2);
    assert_eq!(sent.last(), Some(&(1, 384)));
}

/// HDR1 `Ext::HdrOutput`: sent when a window's output state changes (space or metadata), never
/// for a window that stays SDR, again for a window forgotten past the table's size, and not to
/// a consumer older than `hdr::MINOR`.
#[test]
fn hdr_output_only_on_change() {
    use vmmate_gpucmd::hdr::{Hdr10, Output, Space};
    let recs = |log: &Log| -> Vec<(u64, u32, usize)> {
        take(log)
            .iter()
            .filter_map(|x| match x.any() {
                Any::Ext(Ext::HdrOutput { hwnd, space, meta }) => Some((hwnd, space, meta.len())),
                _ => None,
            })
            .collect()
    };
    let pq = Output {
        space: Space::Pq,
        meta: None,
    };
    let pq_meta = Output {
        space: Space::Pq,
        meta: Some(Hdr10 {
            max_mastering: 1000,
            ..Hdr10::default()
        }),
    };
    let (mut r, log) = recorder();
    settle(&mut r, &log);
    r.set_hdr(5, Output::default());
    r.flush();
    assert!(recs(&log).is_empty(), "SDR window, nothing sent");
    r.set_hdr(5, pq);
    r.set_hdr(5, pq);
    r.set_hdr(6, Output::default());
    r.flush();
    assert_eq!(recs(&log), [(5, 1, 0)]);
    r.set_hdr(5, pq_meta);
    r.set_hdr(5, pq_meta);
    r.set_hdr(
        9,
        Output {
            space: Space::ScRgb,
            meta: None,
        },
    );
    r.set_hdr(5, Output::default());
    r.set_hdr(5, Output::default());
    r.flush();
    assert_eq!(recs(&log), [(5, 1, 7), (9, 2, 0), (5, 0, 0)]);

    let (mut r, log) = recorder_v(vmmate_gpucmd::hdr::MINOR - 1);
    settle(&mut r, &log);
    r.set_hdr(5, pq);
    r.flush();
    assert!(recs(&log).is_empty(), "older consumer");

    // past hdr::WINDOWS windows the oldest is forgotten, as the executor drops it, so its
    // state is sent again (a swap chain recreated on the window resends too)
    let (mut r, log) = recorder();
    settle(&mut r, &log);
    let n = vmmate_gpucmd::hdr::WINDOWS as u64;
    for h in 1..=n + 1 {
        r.set_hdr(h, pq);
    }
    r.set_hdr(n + 1, pq);
    r.set_hdr(1, pq);
    r.flush();
    let sent = recs(&log);
    assert_eq!(sent.len() as u64, n + 2);
    assert_eq!(sent.last(), Some(&(1, 1, 0)));
}

// ---------------------------------------------------------------- A8_UNORM as R8 targets

/// A blend state that blends colour with SRC_ALPHA / INV_SRC_ALPHA and alpha with
/// ONE / INV_DEST_ALPHA, writing everything.
fn a8_test_blend() -> vmmate_gpucmd::cmd::BlendDesc {
    use vmmate_gpucmd::cmd::{BlendDesc, RtBlend};
    BlendDesc {
        targets: [RtBlend {
            enable: true,
            src: 5,
            dst: 6,
            op: 1,
            src_alpha: 2,
            dst_alpha: 8,
            op_alpha: 1,
            write_mask: 0xf,
        }; 8],
        ..Default::default()
    }
}

/// Draws a triangle into an A8 target with `blend` set; returns the commands after setup.
fn a8_draw(r: &mut Recorder, log: &Log, blend: u32, a8: bool) -> Vec<Rec> {
    let s = triangle_objects(r);
    let (_, mut t) = target(r);
    if a8 {
        t.format = crate::format::A8_UNORM;
    }
    settle(r, log);
    r.set_render_targets(&[t], None);
    bind_triangle(r, &s);
    r.set_blend_state(blend, [1.0; 4], u32::MAX);
    r.draw(3, 1, 0, 0);
    r.draw(3, 1, 0, 0);
    r.flush();
    take(log)
}

fn created_blends(recs: &[Rec]) -> Vec<(u32, vmmate_gpucmd::cmd::BlendDesc)> {
    recs.iter()
        .filter_map(|c| match c.any() {
            Any::Core(Cmd::CreateBlendState { id, desc }) => Some((id, desc)),
            _ => None,
        })
        .collect()
}

fn sent_blends(recs: &[Rec]) -> Vec<u32> {
    recs.iter()
        .filter_map(|c| match c.any() {
            Any::Core(Cmd::SetState { state }) => Some(state.blend),
            _ => None,
        })
        .collect()
}

#[test]
fn a8_target_switch_off_sends_the_apps_blend_state_unchanged() {
    for a8 in [false, true] {
        let (mut r, log) = recorder();
        let id = r.create_blend_state(a8_test_blend());
        let recs = a8_draw(&mut r, &log, id, a8);
        assert!(created_blends(&recs).is_empty());
        assert_eq!(sent_blends(&recs), [id]);
        assert_eq!(recs.iter().filter(|c| c.op() == "Draw").count(), 2);
    }
}

#[test]
fn a8_target_gets_a_derived_blend_state_once() {
    use vmmate_gpucmd::cmd::blend_ext::ALPHA_TO_RED;
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_BLEND_EXT);
    r.set_a8_r8(true);
    let id = r.create_blend_state(a8_test_blend());
    let recs = a8_draw(&mut r, &log, id, true);
    let created = created_blends(&recs);
    assert_eq!(created.len(), 1, "one derived state for two draws");
    let (derived, desc) = created[0];
    assert_ne!(derived, id);
    assert_eq!(sent_blends(&recs), [derived]);
    let t = desc.targets[0];
    // colour takes the alpha blend: ONE, INV_DEST_ALPHA read from red (INV_DEST_COLOR)
    assert_eq!((t.src, t.dst, t.op), (2, 10, 1));
    assert_eq!(t.write_mask, 1 | ALPHA_TO_RED);
    // a non-A8 target in slot 1 keeps the app's state
    assert_eq!(desc.targets[1], a8_test_blend().targets[1]);
    assert!(desc.independent_blend);

    // the default state (id 0) too: no blending, alpha written as red
    let recs = a8_draw(&mut r, &log, 0, true);
    let created = created_blends(&recs);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].1.targets[0].write_mask, 1 | ALPHA_TO_RED);
    assert!(!created[0].1.targets[0].enable);

    // destroying the app's state destroys the derived one
    r.destroy(id);
    r.flush();
    let gone: Vec<u32> = take(&log)
        .iter()
        .filter_map(|c| match c.any() {
            Any::Core(Cmd::Destroy { id }) => Some(id),
            _ => None,
        })
        .collect();
    assert_eq!(gone, [derived, id]);
}

#[test]
fn a8_target_with_an_older_consumer_keeps_red_output_and_the_constant() {
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_BLEND_EXT - 1);
    r.set_a8_r8(true);
    let mut d = a8_test_blend();
    d.targets[0].src_alpha = 14; // BLEND_FACTOR
    let id = r.create_blend_state(d);
    let recs = a8_draw(&mut r, &log, id, true);
    let t = created_blends(&recs)[0].1.targets[0];
    assert_eq!((t.src, t.write_mask), (14, 1));
}

#[test]
fn a8_target_refuses_logic_ops_and_dual_source() {
    let (mut r, log) = recorder();
    r.set_a8_r8(true);
    let lo = r.create_blend_state(a8_test_blend());
    r.blend_has_logic_op(lo);
    let recs = a8_draw(&mut r, &log, lo, true);
    assert!(recs.iter().all(|c| c.op() != "Draw"), "{:?}", ops(&recs));
    assert_eq!(r.a8_refused_draws, 2);
    let mut d = a8_test_blend();
    d.targets[0].dst = 19; // INV_SRC1_ALPHA
    let dual = r.create_blend_state(d);
    let recs = a8_draw(&mut r, &log, dual, true);
    assert!(recs.iter().all(|c| c.op() != "Draw"));
    assert_eq!(r.a8_refused_draws, 4);
    // the same states draw on a non-A8 target
    let recs = a8_draw(&mut r, &log, dual, false);
    assert_eq!(recs.iter().filter(|c| c.op() == "Draw").count(), 2);
}

fn a8_rt(enable: bool, src_alpha: u8, dst_alpha: u8, mask: u8) -> vmmate_gpucmd::cmd::RtBlend {
    vmmate_gpucmd::cmd::RtBlend {
        enable,
        src: 3,
        dst: 4,
        op: 2,
        src_alpha,
        dst_alpha,
        op_alpha: 5,
        write_mask: mask,
    }
}

#[test]
fn a8_blend_moves_mask_and_alpha_blend_to_red() {
    use vmmate_gpucmd::cmd::BlendDesc;
    use vmmate_gpucmd::cmd::blend_ext::{ALPHA_TO_RED, BLEND_FACTOR_ALPHA, INV_BLEND_FACTOR_ALPHA};
    let one = |t, ext| {
        let d = BlendDesc {
            targets: [t; 8],
            ..Default::default()
        };
        crate::recorder::a8_blend(&d, 1, false, ext)
            .unwrap()
            .unwrap()
            .targets[0]
    };
    // write masks: alpha -> red; R, G, B write nothing
    for (mask, red) in [(0xf, 1), (0x8, 1), (0x7, 0), (0x1, 0), (0, 0), (0x9, 1)] {
        assert_eq!(
            one(a8_rt(false, 2, 1, mask), false).write_mask,
            red,
            "{mask:#x}"
        );
        assert_eq!(
            one(a8_rt(false, 2, 1, mask), true).write_mask,
            red | ALPHA_TO_RED
        );
    }
    // factors (alpha factor -> colour factor on red), with and without the extension
    for (alpha, red, red_ext) in [
        (1, 1, 1),   // ZERO
        (2, 2, 2),   // ONE
        (3, 5, 5),   // SRC_COLOR on alpha = SRC_ALPHA
        (4, 6, 6),   // INV_SRC_COLOR
        (5, 5, 5),   // SRC_ALPHA (the pixel function keeps .w)
        (6, 6, 6),   // INV_SRC_ALPHA
        (7, 9, 9),   // DEST_ALPHA -> DEST_COLOR
        (8, 10, 10), // INV_DEST_ALPHA -> INV_DEST_COLOR
        (9, 9, 9),   // DEST_COLOR on alpha = dest alpha, in red
        (10, 10, 10),
        (11, 2, 2), // SRC_ALPHA_SAT: 1 for alpha
        (14, 14, BLEND_FACTOR_ALPHA),
        (15, 15, INV_BLEND_FACTOR_ALPHA),
    ] {
        for (ext, want) in [(false, red), (true, red_ext)] {
            let t = one(a8_rt(true, alpha, alpha, 0xf), ext);
            assert_eq!(
                (t.src, t.dst, t.op),
                (want, want, 5),
                "alpha {alpha} ext {ext}"
            );
            assert_eq!((t.src_alpha, t.dst_alpha, t.op_alpha), (alpha, alpha, 5));
        }
    }
    // blending off: factors untouched
    let t = one(a8_rt(false, 7, 8, 0xf), true);
    assert_eq!((t.src, t.dst, t.op, t.enable), (3, 4, 2, false));
}

#[test]
fn a8_blend_touches_only_a8_targets_and_refuses_logic_ops_and_dual_source() {
    use vmmate_gpucmd::cmd::BlendDesc;
    let rgba = a8_rt(true, 7, 8, 0xf);
    let mut d = BlendDesc {
        targets: [rgba; 8],
        ..Default::default()
    };
    assert_eq!(crate::recorder::a8_blend(&d, 0, false, true), Ok(None));
    assert_eq!(
        crate::recorder::a8_blend(&d, 0, true, true),
        Ok(None),
        "no A8 target: as is"
    );
    // independent blending off: target 0 applies to all; the result spells it out
    d.targets[1] = a8_rt(false, 1, 1, 0);
    let out = crate::recorder::a8_blend(&d, 0b100, false, false)
        .unwrap()
        .unwrap();
    assert!(out.independent_blend);
    assert_eq!(out.targets[1], rgba);
    assert_eq!(out.targets[0], rgba);
    assert_eq!((out.targets[2].src, out.targets[2].write_mask), (9, 1));
    d.independent_blend = true;
    let out = crate::recorder::a8_blend(&d, 0b100, false, false)
        .unwrap()
        .unwrap();
    assert_eq!(out.targets[1], a8_rt(false, 1, 1, 0));
    assert_eq!(
        crate::recorder::a8_blend(&d, 1, true, true),
        Err("a logic op")
    );
    for f in 16..=19 {
        let mut dual = d;
        dual.targets[0].dst = f;
        assert_eq!(
            crate::recorder::a8_blend(&dual, 0b10, false, true),
            Err("dual-source blending")
        );
        dual.targets[0].enable = false;
        assert!(crate::recorder::a8_blend(&dual, 0b10, false, true).is_ok());
    }
}

#[test]
fn a8_buffer_render_target_keeps_the_apps_blend_and_counts_nothing() {
    let (mut r, log) = recorder();
    r.set_a8_r8(true);
    let id = r.create_blend_state(a8_test_blend());
    let s = triangle_objects(&mut r);
    let (tex, _) = target(&mut r);
    let rtv = r.create_view(
        ViewKind::RenderTarget,
        ViewDesc {
            resource: tex,
            format: crate::format::A8_UNORM,
            dimension: 1,
            slices: 1,
            ..Default::default()
        },
    );
    settle(&mut r, &log);
    let t = Target {
        view: rtv,
        format: crate::format::A8_UNORM,
        samples: 1,
    };
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.set_blend_state(id, [1.0; 4], u32::MAX);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    assert!(created_blends(&recs).is_empty());
    assert_eq!(sent_blends(&recs), [id]);
    assert_eq!((r.a8_derived_blends, r.a8_refused_draws), (0, 0));
    // a texture target of A8 (stored as R8) still takes the remap, counted once
    let recs = a8_draw(&mut r, &log, id, true);
    assert_eq!(created_blends(&recs).len(), 1);
    assert_eq!(r.a8_derived_blends, 1);
    // the buffer view's id is forgotten when it is destroyed
    r.destroy(rtv);
    assert!(!r.a8_buffer_rtvs.contains_key(&rtv));
}

#[test]
fn a8_exposure_counts_textures_by_bind_flag_and_summarises_once_touched() {
    let (mut r, _log) = recorder();
    assert_eq!(r.a8_summary(), None, "nothing touched A8: no line");
    assert!(
        r.note_a8_texture(0x20 | 0x80 | 0x8),
        "the first texture logs"
    );
    assert!(!r.note_a8_texture(0x8));
    assert!(!r.note_a8_texture(0));
    r.a8_exposure.device = 7;
    r.a8_derived_blends = 2;
    assert_eq!(
        r.a8_summary().as_deref(),
        Some("a8-r8 summary device=7 textures=3 rt=1 uav=1 srv=2 derived_blends=2 refused_draws=0")
    );
    let (mut r, _log) = recorder();
    r.a8_refused_draws = 1;
    assert!(r.a8_summary().is_some(), "a refused draw alone is exposure");
}

/// The summary is taken once (release or process detach, whichever first), and only once
/// something touched A8-as-R8; the taken line is the summary line.
#[test]
fn a8_summary_is_taken_once() {
    let (mut r, _log) = recorder();
    assert_eq!(r.take_a8_summary(), None, "nothing touched A8");
    r.note_a8_texture(0x80);
    r.a8_exposure.device = 3;
    let line = r.a8_summary();
    let taken = r.take_a8_summary().expect("first take");
    assert_eq!(Some(taken.to_string()), line);
    assert_eq!(r.take_a8_summary(), None, "taken once");
}

/// One line per A8 texture with the UAV flag up to the cap, one "not logged" line, then none;
/// textures without the flag log nothing.
#[test]
fn a8_uav_lines_name_each_uav_texture_up_to_the_cap() {
    use crate::recorder::{A8_UAV_LINES, A8Texture, a8_uav_line};
    let t = A8Texture {
        bind: 0x8 | 0x20 | 0x80,
        width: 512,
        height: 512,
        depth: 0,
        mips: 1,
        array: 1,
        misc: 0,
    };
    assert_eq!(
        a8_uav_line(2, 1, &t).as_deref(),
        Some(
            "a8-r8 device=2 A8_UNORM texture with UAV binding: bind 0xa8, 512x512, mips 1, array 1, misc 0x0"
        )
    );
    let vol = A8Texture {
        depth: 4,
        misc: 0x20,
        ..t
    };
    assert_eq!(
        a8_uav_line(2, 2, &vol).as_deref(),
        Some(
            "a8-r8 device=2 A8_UNORM texture with UAV binding: bind 0xa8, 512x512x4, mips 1, array 1, misc 0x20"
        )
    );
    assert!(a8_uav_line(2, A8_UAV_LINES, &t).is_some());
    assert_eq!(
        a8_uav_line(2, A8_UAV_LINES + 1, &t).as_deref(),
        Some("a8-r8 device=2 more A8_UNORM textures with UAV binding: not logged (first 16 shown)")
    );
    assert_eq!(a8_uav_line(2, A8_UAV_LINES + 2, &t), None);
    let srv_only = A8Texture { bind: 0x8, ..t };
    assert_eq!(a8_uav_line(2, 1, &srv_only), None);
}

// ---------------------------------------------------------------- occlusion

/// The consumer minor these tests count from: the one that adds `Ext::Occlusion`.
const OCCL_MINOR: u16 = vmmate_gpucmd::MINOR_OCCLUSION;

/// Zeroed memory aligned like ¤BUFFER_MEMORY_ALIGN¤ (the cell region's contract).
fn occl_region(len: usize) -> Option<crate::recorder::Mapping> {
    const ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;
    unsafe fn free(p: *mut u8, len: usize) {
        // SAFETY: allocated below with exactly this size and alignment.
        unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN)) }
    }
    let layout = std::alloc::Layout::from_size_align(len, ALIGN).ok()?;
    // SAFETY: nonzero size (the callers pass MAX_CELL_BYTES).
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    // SAFETY: `len` zeroed bytes, released by `free` with the same layout.
    (!p.is_null()).then(|| unsafe { crate::recorder::Mapping::from_raw(p, len, free) })
}

fn occl_ops(recs: &[Rec]) -> Vec<String> {
    recs.iter()
        .filter_map(|r| match r.any() {
            Any::Ext(Ext::Occlusion(o)) => Some(format!("{o:?}")),
            Any::Core(Cmd::Fence { .. }) => Some("Fence".into()),
            _ => None,
        })
        .collect()
}

#[test]
fn occlusion_off_by_default_and_on_older_executors() {
    // the switch off: nothing counted, nothing sent (queries keep answering "visible")
    let (mut r, log) = recorder_v(OCCL_MINOR);
    r.set_occlusion(false, OCCL_MINOR);
    assert!(!r.occlusion_counts());
    assert_eq!(r.occlusion_alloc(4, occl_region), None);
    // the switch on, but the executor predates Ext::Occlusion
    let (mut old, old_log) = recorder_v(OCCL_MINOR - 1);
    old.set_occlusion(true, OCCL_MINOR);
    assert!(!old.occlusion_counts());
    assert_eq!(old.occlusion_alloc(4, occl_region), None);
    r.flush();
    old.flush();
    assert!(occl_ops(&take(&log)).iter().all(|o| o == "Fence"));
    assert!(occl_ops(&take(&old_log)).iter().all(|o| o == "Fence"));
}

#[test]
fn occlusion_records_cells_once_and_end_before_its_fence() {
    use vmmate_gpucmd::occlusion::MAX_CELL_BYTES;
    let (mut r, log) = recorder_v(OCCL_MINOR);
    r.set_occlusion(true, OCCL_MINOR);
    assert!(r.occlusion_counts());
    let a = r.occlusion_alloc(1, occl_region).expect("a cell");
    let b = r
        .occlusion_alloc(3, |_| panic!("the region is registered once"))
        .expect("cells");
    assert_ne!(a, b);
    assert!(a < b || b + 3 <= a, "runs overlap: {a} {b}");
    // a cell's address lies in the region, 8-aligned; past the region: none
    let addr = r.occlusion_cell_addr(a).expect("addr");
    assert_eq!(addr % 8, 0);
    assert_eq!(r.occlusion_cell_addr((MAX_CELL_BYTES / 8) as u32), None);
    let b_addr = r.occlusion_cell_addr(b).expect("addr");
    let cell = |addr: usize| {
        // SAFETY: a cell's address in the recorder's region (no executor writes it here).
        unsafe { std::ptr::read_volatile(addr as *const u64) }
    };
    assert_eq!(
        (cell(addr), cell(b_addr)),
        (1, 1),
        "allocated cells read visible"
    );
    // D3D12: Begin leaves the cell alone (an earlier frame's sum may still be landing)
    // SAFETY: as above.
    unsafe { std::ptr::write_volatile(b_addr as *mut u64, 42) };
    r.occlusion_begin(b, false);
    assert_eq!(cell(b_addr), 42, "a D3D12 Begin writes no cell");
    // D3D11/D3D9: a re-Begin reads visible again until its sum
    r.occlusion_mark_visible(a, true);
    r.occlusion_begin(a, true);
    r.occlusion_mark_visible(b, false);
    assert_eq!(cell(addr), 1, "binary: visible until summed");
    assert_eq!(cell(b_addr), vmmate_gpucmd::occlusion::VISIBLE);
    r.occlusion_end(b);
    r.occlusion_end(a);
    let f = r.work_fence();
    assert!(f > 0, "the End is work: a fresh fence covers it");
    r.flush();
    let ops = occl_ops(&take(&log));
    let cells = ops
        .iter()
        .position(|o| o.starts_with("Cells"))
        .expect("Cells sent");
    let begin = ops
        .iter()
        .position(|o| o.starts_with("Begin"))
        .expect("Begin");
    let end = ops.iter().position(|o| o.starts_with("End")).expect("End");
    let fence = ops.iter().rposition(|o| o == "Fence").expect("Fence");
    assert_eq!(
        ops.iter().filter(|o| o.starts_with("Cells")).count(),
        1,
        "{ops:?}"
    );
    assert!(cells < begin && begin < end && end < fence, "{ops:?}");
}

#[test]
fn occlusion_alloc_misses_count_and_freed_cells_return_after_their_fence() {
    use vmmate_gpucmd::occlusion::MAX_CELL_BYTES;
    let (mut r, log) = recorder_v(OCCL_MINOR);
    r.set_occlusion(true, OCCL_MINOR);
    let all = (MAX_CELL_BYTES / 8) as u32;
    let first = r
        .occlusion_alloc(all, occl_region)
        .expect("the whole region");
    assert_eq!(r.occlusion_alloc(1, occl_region), None, "full");
    assert_eq!(r.occl_alloc_misses, 1);
    r.occlusion_free(first, all);
    settle(&mut r, &log);
    assert!(
        r.occlusion_alloc(1, occl_region).is_some(),
        "free once its fence completed"
    );
}

#[test]
fn occlusion_copy_records_the_destination() {
    use vmmate_gpucmd::occlusion::Dst;
    let (mut r, log) = recorder_v(OCCL_MINOR);
    r.set_occlusion(true, OCCL_MINOR);
    let c = r.occlusion_alloc(2, occl_region).expect("cells");
    r.occlusion_copy(c, 2, Dst::Buffer { id: 7, offset: 16 });
    r.flush();
    let ops = occl_ops(&take(&log));
    assert!(
        ops.iter()
            .any(|o| o.starts_with("Copy") && o.contains("id: 7") && o.contains("offset: 16")),
        "{ops:?}"
    );
}

/// The zero-copy executor (`VMMATE_EXEC_UPLOAD_ZC`) blits an UpdateSubresource's bytes from
/// the heap when the GPU gets there, not when it consumes the command. A consumer whose GPU
/// lags (fences signalled two kicks late, every referenced range re-checked when its fence
/// completes, as a blit would read it) must still see every byte intact: the recorder may
/// reuse heap space only after the fence that follows the command, across wrap-around.
#[test]
fn heap_ranges_stay_intact_until_the_fence_after_them() {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    let heap = heap as usize;
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let seen: Arc<Mutex<(u64, u64, u64)>> = Arc::default();
    let s = seen.clone();
    // (fence, ranges consumed before it with the bytes they held then)
    type Reads = Vec<(usize, Vec<u8>)>;
    let mut lagging: std::collections::VecDeque<(u64, Reads)> = Default::default();
    let mut open: Reads = Vec::new();
    r.set_kick(Box::new(move || {
        // SAFETY: test-only, single-threaded: the producer is blocked in the kick, and the
        // recorder (owner of the heap) outlives the hook.
        let heap = unsafe { std::slice::from_raw_parts(heap as *const u8, heap_len) };
        let mut s = s.lock().unwrap();
        // the GPU completes what was two kicks ago: each range must hold what it held
        while lagging.len() > 2 {
            let (v, reads) = lagging.pop_front().unwrap();
            for (off, want) in reads {
                s.1 += 1;
                if heap[off..off + want.len()] != want[..] {
                    s.2 += 1;
                }
            }
            c.signal_fence(v);
            s.0 = v;
        }
        while let Some(rec) = c.next_any() {
            let cmd = rec.expect("valid command");
            if let Some(d) = data_of(&cmd)
                && let Some(h) = d.heap_ref(heap.len())
            {
                open.push((h.start, heap[h.range()].to_vec()));
            }
            if let Any::Core(Cmd::Fence { value }) = cmd {
                lagging.push_back((value, std::mem::take(&mut open)));
            }
        }
    }));
    let buf = r.create_buffer(
        BufferDesc {
            size: 4 << 20,
            ..Default::default()
        },
        None,
    );
    // ~5 heaps' worth of updates of varied sizes: the heap wraps several times
    for i in 0..1200u32 {
        let n = (64 << 10) | ((i as usize * 4093) % (192 << 10));
        let data: Vec<u8> = (0..n)
            .map(|j| (j as u32 ^ i.wrapping_mul(2_654_435_761)) as u8)
            .collect();
        r.update_buffer(buf, 0, &data);
        if i % 90 == 0 {
            r.flush();
        }
    }
    r.flush();
    let (completed, checked, bad) = *seen.lock().unwrap();
    assert!(completed > 10, "fences completed late: {completed}");
    assert!(checked > 100, "ranges re-checked at their fence: {checked}");
    assert_eq!(
        bad, 0,
        "a heap range was rewritten before the fence after it completed"
    );
    let st = r.stats();
    assert!(
        st.heap_full_waits > 0,
        "the lagging GPU filled the heap (backpressure)"
    );
    assert!(st.update_bytes > 3 * (32 << 20), "{}", st.update_bytes);
    assert!(!st.broken);
}

// ---------------------------------------------------------------- failed indirect readbacks (GI1)

/// An indirect draw whose argument readback failed is never dropped silently
/// (`Recorder::indirect_readback_failed`): an executor that reads indirect arguments takes the
/// draw on the GPU route; an older one or bound stream output can only drop it; a broken
/// stream draws nothing. Each outcome is distinct, so the caller counts and logs it by cause.
#[test]
fn failed_indirect_readbacks_are_rescued_or_named() {
    use crate::recorder::IndirectReadbackFailure as Failure;
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    r.test_draws.clear();
    assert_eq!(
        r.indirect_readback_failed(s.vb, 16, false, true),
        Failure::Rescued
    );
    r.set_index_buffer(s.vb, 57, 4);
    assert_eq!(
        r.indirect_readback_failed(s.vb, 0, true, true),
        Failure::Rescued
    );
    assert_eq!(
        r.test_draws,
        [
            crate::recorder::TestDraw::DrawIndirect(s.vb, 16, false),
            crate::recorder::TestDraw::DrawIndirect(s.vb, 0, true)
        ]
    );
    r.flush();
    let n = take(&log)
        .iter()
        .filter(|c| c.op().contains("Indirect"))
        .count();
    assert_eq!(n, 2, "both rescued draws reach the executor");
    assert_eq!(
        r.indirect_counts(),
        (2, [0; crate::indirect::Fallback::COUNT])
    );

    // bound stream output needs the counts on this side: no GPU route
    let so = r.create_stream_output(
        77,
        true,
        [16, 0, 0, 0],
        &[],
        crate::recorder::SoInfo::default(),
    );
    r.set_shader(ShaderStage::Geometry, so);
    assert_eq!(
        r.indirect_readback_failed(s.vb, 0, false, true),
        Failure::Lost(crate::indirect::Fallback::StreamOutput)
    );
    r.set_shader(ShaderStage::Geometry, 0);

    // VMMATE_D3D11_INDIRECT_RESCUE=0: dropped as before the rescue, nothing recorded
    let gpu = r.indirect_counts().0;
    assert_eq!(
        r.indirect_readback_failed(s.vb, 0, false, false),
        Failure::RescueOff
    );
    assert_eq!(r.indirect_counts().0, gpu);

    r.break_stream();
    assert_eq!(
        r.indirect_readback_failed(s.vb, 0, false, true),
        Failure::Broken
    );

    // an executor older than protocol 1.24 cannot read the arguments itself
    let (mut old, old_log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT - 1);
    let s = triangle_objects(&mut old);
    bind_triangle(&mut old, &s);
    settle(&mut old, &old_log);
    old.test_draws.clear();
    assert_eq!(
        old.indirect_readback_failed(s.vb, 0, false, true),
        Failure::Lost(crate::indirect::Fallback::Consumer)
    );
    assert!(old.test_draws.is_empty());
    assert_eq!(
        old.indirect_counts(),
        (0, [0; crate::indirect::Fallback::COUNT]),
        "a lost draw is not counted as a producer fallback again"
    );
}

/// Fault-injected argument readback (flip checklist item 6, docs/designs/d3d11-indirect.md): from
/// the moment the executor turns asynchronous here, no fence completes, so the readback of an
/// indirect draw's arguments waits `FENCE_WAITS` times (recorder.rs) and gives up, as a hung GPU makes it.
/// That is the path COM takes with `VMMATE_D3D11_GPU_INDIRECT=0` or after a `Fallback`
/// (`Recorder::read_indirect_args`). With `VMMATE_D3D11_INDIRECT_RESCUE` at its default the draw
/// goes to the GPU route and reaches the executor (`fail_rescued`, never `fail_dropped`); with
/// `=0` it is dropped and counted as `fail_dropped`, nothing recorded.
#[test]
fn a_timed_out_argument_readback_is_rescued_unless_the_rescue_is_off() {
    use crate::indirect::{ReadbackFailure as Failure, Route, rescue_on};
    let mut r = Recorder::new_host().expect("recorder");
    let (drain, log) = drainer_v(&r, Some(vmmate_gpucmd::MINOR_DRAW_INDIRECT));
    let drain = Arc::new(Mutex::new(drain));
    let d = drain.clone();
    r.set_kick(Box::new(move || (d.lock().unwrap())()));
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    let waits: Arc<Mutex<u32>> = Arc::default();
    let w = waits.clone();
    r.set_async(crate::recorder::Async {
        kick: Box::new(|_| {}),
        // the GPU never completes the fence: every wait times out
        wait: Box::new(move |_, _| {
            *w.lock().unwrap() += 1;
            0
        }),
    });
    r.test_draws.clear();
    let mut args = [0u8; 16];

    let rescued = r.read_indirect_args(s.vb, 0, false, rescue_on(None), &mut args);
    assert_eq!(rescued, Some(Failure::Rescued));
    assert!(
        *waits.lock().unwrap() > 1,
        "the readback waited and gave up"
    );
    assert_eq!(Route::failed(Failure::Rescued), Route::FailRescued);
    assert_eq!(
        r.test_draws,
        [crate::recorder::TestDraw::DrawIndirect(s.vb, 0, false)],
        "drawn on the GPU route"
    );
    assert_eq!(r.indirect_counts().0, 1);

    let dropped = r.read_indirect_args(s.vb, 0, false, rescue_on(Some("0")), &mut args);
    assert_eq!(dropped, Some(Failure::RescueOff));
    assert_eq!(Route::failed(Failure::RescueOff), Route::FailDropped);
    assert_eq!(
        r.test_draws.len(),
        1,
        "nothing recorded for the dropped draw"
    );
    assert_eq!(r.indirect_counts().0, 1);

    r.flush();
    (drain.lock().unwrap())();
    let n = take(&log)
        .iter()
        .filter(|c| c.op().contains("Indirect"))
        .count();
    assert_eq!(n, 1, "the rescued draw reaches the executor");
}

/// The `VMMATE_D3D11_GPU_INDIRECT=0` route (COM `Route::ReadbackOff`), pinned at the recorder now
/// that the default takes the GPU route: with an executor that reads indirect arguments itself
/// (protocol 1.24), `read_indirect_args` still reads the argument bytes back after the work
/// recorded before, records no indirect draw and counts none on the GPU route; the executor
/// sees a Readback and no indirect command.
#[test]
fn the_kill_switch_route_reads_the_arguments_back() {
    let mut r = Recorder::new_host().expect("recorder");
    let (drain, log) = drainer_v(&r, Some(vmmate_gpucmd::MINOR_DRAW_INDIRECT));
    r.set_kick(drain);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    r.test_draws.clear();
    let mut args = [0u8; 16];
    assert_eq!(r.read_indirect_args(s.vb, 8, false, true, &mut args), None);
    let want: Vec<u8> = (8..24).map(|x| texel_byte(0, 0, x)).collect();
    assert_eq!(args.to_vec(), want, "the arguments read back");
    assert!(r.test_draws.is_empty(), "{:?}", r.test_draws);
    assert_eq!(r.indirect_counts().0, 0);
    r.flush();
    let recs = take(&log);
    assert!(recs.iter().any(|c| c.op() == "Readback"));
    assert!(recs.iter().all(|c| !c.op().contains("Indirect")));
}

/// Why COM reads indirect arguments back while a PIPELINE_STATISTICS query is open:
/// the readback route's direct draw is counted, the GPU route's indirect draw is
/// not (its counts are in GPU memory). The recorder counts open queries per Begin and End,
/// never below zero.
#[test]
fn open_statistics_queries_and_what_they_count() {
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    assert!(!r.stats_queries_open());
    r.stats_query_opened();
    r.stats_query_opened();
    r.stats_query_closed();
    assert!(r.stats_queries_open(), "one of two still open");
    r.stats_query_closed();
    r.stats_query_closed();
    assert!(!r.stats_queries_open(), "an extra close stays at zero");
    r.stats_query_opened();
    assert!(r.stats_queries_open());

    let begin = r.pipe_stats();
    r.draw_indirect(s.vb, 0, false).expect("GPU route");
    assert_eq!(r.pipe_stats().since(&begin).ia_vertices, 0);
    r.draw(3, 2, 0, 0);
    assert_eq!(r.pipe_stats().since(&begin).ia_vertices, 6);
    r.stats_query_closed();
    assert!(!r.stats_queries_open());
}

/// CopyStructureCount followed by indirect calls on the count it wrote (VFX Graph's append,
/// count, dispatch/draw), with protocol 1.24: every command goes out in call order and
/// nothing is read back, so the app thread never waits on the arguments the GPU writes.
#[test]
fn structure_count_then_indirect_calls_stay_on_the_gpu() {
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_DRAW_INDIRECT);
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    settle(&mut r, &log);
    let (args, uav) = (s.vb, 4242);
    for _ in 0..3 {
        r.copy_structure_count(args, 4, uav);
        r.dispatch_indirect(args, 0);
        r.copy_structure_count(args, 0, uav);
        r.draw_indirect(args, 0, false).expect("GPU route");
    }
    r.flush();
    let order: Vec<String> = ops(&take(&log))
        .into_iter()
        .filter(|o| o.contains("Indirect") || o.contains("StructureCount"))
        .collect();
    let one = [
        "CopyStructureCount",
        "DispatchIndirect",
        "CopyStructureCount",
        "DrawIndirect",
    ];
    assert_eq!(order, one.repeat(3));
    assert_eq!(r.stats().buffer_readbacks, 0);
}

/// Root arguments go to the GPU route only when the executor says it built its root fill
/// kernel (GPU hello `INDIRECT_ROOTS`): the minor alone is not enough, so
/// a kernel that failed to build sends the calls to the CPU route instead of drawing nothing.
#[test]
fn root_fill_needs_the_executors_hello_bit() {
    let (r, _log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_CALL);
    assert!(r.supports_indirect_call());
    assert!(!r.supports_root_fill(), "no hello: the CPU route");
    let publish = |flags| {
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives this second view (only the hello and minor words are
        // written).
        let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        c.advertise_minor(vmmate_gpucmd::MINOR_INDIRECT_CALL);
        c.publish_hello(&vmmate_gpucmd::GpuHello {
            apple_family: 7,
            flags,
            ..Default::default()
        });
    };
    publish(vmmate_gpucmd::hello_flags::PLACEMENT_SPARSE);
    assert!(!r.supports_root_fill(), "the kernel did not build");
    publish(vmmate_gpucmd::hello_flags::INDIRECT_ROOTS);
    assert!(r.supports_root_fill());
    let (old, _log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_CALL - 1);
    let (base, len) = old.ring_memory();
    // SAFETY: as above.
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(vmmate_gpucmd::MINOR_INDIRECT_CALL - 1);
    c.publish_hello(&vmmate_gpucmd::GpuHello {
        flags: vmmate_gpucmd::hello_flags::INDIRECT_ROOTS,
        ..Default::default()
    });
    assert!(
        !old.supports_root_fill(),
        "an older executor never gets the call header"
    );
}

/// The recorder mirrors the executor's address table: a resource that drops
/// while a descriptor keeps its buffer alive unregisters its range (`BufferVa` length 0), so a
/// create/release loop far past `MAX_ENTRIES` never fills the table and a new buffer still
/// registers; registrations past the cap are refused here (the caller takes the CPU route),
/// never sent for the executor to refuse.
#[test]
fn root_va_ranges_unregister_and_the_cap_is_kept_here() {
    use vmmate_gpucmd::roots::MAX_ENTRIES;
    let (mut r, log) = recorder_v(vmmate_gpucmd::MINOR_INDIRECT_CALL);
    let s = triangle_objects(&mut r);
    settle(&mut r, &log);
    // streamed buffers: registered, then their D3D12 resource released while a stale
    // descriptor keeps the buffer (no Destroy)
    let va = |i: usize| (1u64 << 32) + (i as u64) * (64 << 10);
    for i in 0..MAX_ENTRIES + 500 {
        assert!(r.buffer_va(s.vb, va(i), 256), "registration {i}");
        assert!(r.buffer_va(s.vb, va(i), 0));
        assert_eq!(r.root_va_count(), 0);
    }
    assert!(
        r.buffer_va(s.vb, va(0), 256),
        "a new buffer after the loop registers"
    );
    assert!(r.buffer_va(s.vb, va(0), 0));
    r.flush();
    let recs = take(&log);
    let names = ops(&recs);
    let n = names.iter().filter(|n| n.as_str() == "BufferVa").count();
    assert_eq!(
        n,
        2 * (MAX_ENTRIES + 501),
        "every registration and unregistration went out"
    );
    // ranges that stay: the cap is refused here, nothing more is sent
    for i in 0..MAX_ENTRIES as u32 {
        assert!(r.buffer_va(1_000_000 + i, va(i as usize), 256));
    }
    assert_eq!(r.root_va_count(), MAX_ENTRIES);
    assert!(
        !r.buffer_va(2_000_000, va(9_999), 256),
        "past the cap: the CPU route"
    );
    assert!(
        r.buffer_va(1_000_000, va(0), 256),
        "moving a registered range is not a new one"
    );
    r.destroy(1_000_001);
    assert_eq!(
        r.root_va_count(),
        MAX_ENTRIES - 1,
        "Destroy leaves the table too"
    );
    assert!(r.buffer_va(2_000_000, va(9_999), 256));
    assert!(
        r.buffer_va(7, va(1), 0),
        "unregistering what is not registered sends nothing"
    );
    r.flush();
    let names = ops(&take(&log));
    assert_eq!(
        names.iter().filter(|n| n.as_str() == "BufferVa").count(),
        MAX_ENTRIES + 2
    );
}

/// CNT1: a dynamic buffer's DISCARD that waits for a region counts as unsubmitted (the wait
/// flushed mid-frame first) or submitted; only the first submits, under `submit_dyn`.
#[test]
fn dyn_waits_split_by_submission() {
    use crate::bstats::{capture, col};
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    settle(&mut r, &log);
    let (_, t) = target(&mut r);
    let ((), c) = capture::run(|| {
        r.set_render_targets(&[t], None);
        bind_triangle(&mut r, &s);
        r.draw(3, 1, 0, 0);
        let f = r.work_fence();
        assert!(f > r.submitted_fence(), "the draw is not submitted yet");
        assert!(r.wait_dyn_for(f, col::FW_MAPDYN_NS));
        assert!(r.wait_dyn_for(f, col::FW_MAPDYN_NS), "submitted now");
    });
    assert_eq!((c[col::DYN_WAIT_UNSUB], c[col::DYN_WAIT_SUB]), (1, 1));
    assert_eq!(c[col::SUBMIT_DYN], 1, "only the unsubmitted wait flushed");
}

/// A compute shader declaring u0 as dcl_uav_typed_texture2d (float x4) and storing `r0.<swizzle>`
/// into it.
fn a8_store_cs(swizzle: &str) -> Vec<u8> {
    use vmmate_dxbc::asm::{Asm, Opnd, rs, shader, u};
    use vmmate_dxbc::opcodes::reg;
    let mut a = Asm::new(vmmate_dxbc::ShaderKind::Compute, 5, 0);
    a.full(
        "dcl_unordered_access_view_typed",
        3,
        &[],
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[0])],
        &[0x5555],
    );
    a.ins(
        "store_uav_typed",
        &[u(0, "xyzw"), rs(1, "xyzw"), rs(0, swizzle)],
    );
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

/// The `a8-r8 dispatch` line names the compute shader by its dump hash, the slot, the texture,
/// the slot's declaration and how it stores; a dispatch logs it once per (shader, texture), the
/// first A8_UAV_LINES per device, then one "not logged" line; without an A8 UAV bound nothing.
#[test]
fn a8_dispatch_lines_name_shader_slot_and_store_once_per_pair() {
    use crate::recorder::{A8_UAV_LINES, A8Texture, a8_dispatch_line, dump_hash};
    let scalar = a8_store_cs("xxxx");
    let float4 = a8_store_cs("xyzw");
    let t = A8Texture {
        bind: 0x88,
        width: 256,
        height: 128,
        depth: 0,
        mips: 1,
        array: 1,
        misc: 0,
    };
    assert_eq!(
        a8_dispatch_line(3, 0x4be5_db46_8425_c377, 0, &t, &scalar),
        "a8-r8 device=3 dispatch cs-4be5db468425c377 u0: 256x128, mips 1, array 1; \
         dcl_uav_typed_texture2d (float,float,float,float); stores scalar"
    );
    assert!(a8_dispatch_line(3, 1, 0, &t, &float4).ends_with("; stores float4"));
    assert!(
        a8_dispatch_line(3, 1, 2, &A8Texture { depth: 4, ..t }, &float4)
            .ends_with(" u2: 256x128x4, mips 1, array 1; dcl_uav_typed none; stores none")
    );
    let (mut r, _log) = recorder();
    r.set_a8_r8(true);
    let cs = r.create_shader(ShaderStage::Compute, &scalar);
    let cs2 = r.create_shader(ShaderStage::Compute, &float4);
    r.note_a8_uav(900, 77, t);
    r.set_shader(ShaderStage::Compute, cs);
    r.dispatch(1, 1, 1);
    assert!(r.take_a8_lines().is_empty(), "no A8 UAV bound");
    r.set_uavs(ShaderStage::Compute, 0, &[900], None);
    r.dispatch(1, 1, 1);
    r.dispatch(2, 1, 1);
    let l = r.take_a8_lines();
    assert_eq!(l.len(), 1, "once per pair: {l:?}");
    assert!(
        l[0].starts_with(&format!(
            "a8-r8 device=0 dispatch cs-{:016x} u0: ",
            dump_hash(&scalar)
        )),
        "{l:?}"
    );
    r.set_shader(ShaderStage::Compute, cs2);
    r.dispatch(1, 1, 1);
    assert_eq!(
        r.take_a8_lines().len(),
        1,
        "another shader, the same texture"
    );
    r.set_uavs(ShaderStage::Compute, 0, &[0], None);
    r.dispatch(1, 1, 1);
    assert!(r.take_a8_lines().is_empty(), "unbound");
    for n in 0..A8_UAV_LINES as u32 + 4 {
        r.note_a8_uav(1000 + n, 2000 + n, t);
        r.set_uavs(ShaderStage::Compute, 0, &[1000 + n], None);
        r.dispatch(1, 1, 1);
    }
    let l = r.take_a8_lines();
    assert_eq!(l.len() as u64, A8_UAV_LINES - 2 + 1, "{l:?}");
    assert_eq!(
        l.last().map(String::as_str),
        Some("a8-r8 device=0 more A8 UAV dispatches: not logged (first 16 shown)")
    );
}

/// Async compute lanes: with the switch off the consumer's hello has no
/// `ASYNC_COMPUTE` bit, and the lane calls the D3D12 queues make send nothing.
#[test]
fn lane_records_go_only_to_a_consumer_that_runs_lanes() {
    let (mut r, log) = recorder_v(vmmate_gpucmd::asyncq::MINOR);
    assert!(!r.runs_lanes());
    r.queue_lane(1);
    r.lane_signal(1, 1);
    r.queue_lane(0);
    r.lane_wait(0, 1, 1);
    r.flush();
    let names = ops(&take(&log));
    for n in ["QueueLane", "LaneSignal", "LaneWait"] {
        assert!(
            !names.iter().any(|x| x == n),
            "{n} sent with lanes off: {names:?}"
        );
    }
    let (mut r, log) = recorder_v(vmmate_gpucmd::asyncq::MINOR);
    {
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives this second view (only the hello words are written).
        let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        c.publish_hello(&vmmate_gpucmd::GpuHello {
            apple_family: 7,
            flags: vmmate_gpucmd::hello_flags::ASYNC_COMPUTE,
            ..Default::default()
        });
    }
    assert!(r.runs_lanes());
    let s = triangle_objects(&mut r);
    let (_, t) = target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.queue_lane(1);
    r.queue_lane(1);
    r.lane_signal(1, 1);
    r.lane_signal(1, 0);
    r.queue_lane(0);
    r.lane_wait(0, 1, 1);
    r.lane_wait(1, 1, 1);
    r.flush();
    let names = ops(&take(&log));
    let i = names.iter().position(|n| n == "QueueLane").expect("sent");
    assert_eq!(
        names[i - 2..i],
        ["Draw", "EndPass"],
        "the pass ends on its own lane"
    );
    let lanes: Vec<&str> = names[i..]
        .iter()
        .map(String::as_str)
        .filter(|n| n.starts_with("Lane") || *n == "QueueLane")
        .collect();
    assert_eq!(lanes, ["QueueLane", "LaneSignal", "QueueLane", "LaneWait"]);
}
/// B2: the recorder's share of a draw on an FFXIV-like stream, the consumer only
/// walking the ring (no validation copies): per draw two constant buffers, three shader
/// resources and an index buffer change, a shader pair every 8th draw. Prints ns per draw.
/// `cargo test -p vmmate-d3d --release front_draw_bench -- --ignored --nocapture`
#[test]
#[ignore]
fn front_draw_bench() {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    r.set_kick(Box::new(move || {
        while let Some(rec) = c.next_any() {
            if let Ok(Any::Core(Cmd::Fence { value })) = rec {
                c.signal_fence(value);
            }
        }
    }));
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    let n = 200_000u32;
    let start = std::time::Instant::now();
    for i in 0..n {
        let k = i % 64;
        if i % 8 == 0 {
            r.set_shader(ShaderStage::Vertex, 100 + k % 5);
            r.set_shader(ShaderStage::Pixel, 200 + k % 7);
        }
        r.set_constant_buffers(ShaderStage::Vertex, 1, &[300 + k]);
        r.set_constant_buffers(ShaderStage::Pixel, 0, &[400 + k]);
        r.set_shader_resources(ShaderStage::Pixel, 0, &[500 + k, 600 + k % 3, 700]);
        r.set_index_buffer(800 + k % 4, 42, 0);
        r.draw_indexed(36, 1, 0, 0, 0);
    }
    r.flush();
    let ns = start.elapsed().as_nanos() as f64 / f64::from(n);
    println!("front draw bench: {ns:.0} ns per draw with its 5-7 state calls (recorder only)");
}

/// WOW64-D3D-NATIVE: `front_draw_bench`'s stream on one recorder, a
/// warm-up round (first-touch ring pages, and the translation under the x86 JIT) and then 5 timed
/// rounds, so the native host build and the i686 build under the engine compare steady states.
/// The consumer's walk of the ring (executor-side work, run inside the kick) is timed apart and
/// left out of the recorder's figure.
/// `cargo test -p vmmate-d3d --release --lib front_draw_rounds_bench -- --ignored --nocapture`
#[test]
#[ignore]
fn front_draw_rounds_bench() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let drain_ns = Arc::new(AtomicU64::new(0));
    let drained = drain_ns.clone();
    r.set_kick(Box::new(move || {
        let t = std::time::Instant::now();
        while let Some(rec) = c.next_any() {
            if let Ok(Any::Core(Cmd::Fence { value })) = rec {
                c.signal_fence(value);
            }
        }
        drained.fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }));
    let (_, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    let n = 200_000u32;
    let round = |r: &mut Recorder| {
        let d0 = drain_ns.load(Ordering::Relaxed);
        let start = std::time::Instant::now();
        for i in 0..n {
            let k = i % 64;
            if i % 8 == 0 {
                r.set_shader(ShaderStage::Vertex, 100 + k % 5);
                r.set_shader(ShaderStage::Pixel, 200 + k % 7);
            }
            r.set_constant_buffers(ShaderStage::Vertex, 1, &[300 + k]);
            r.set_constant_buffers(ShaderStage::Pixel, 0, &[400 + k]);
            r.set_shader_resources(ShaderStage::Pixel, 0, &[500 + k, 600 + k % 3, 700]);
            r.set_index_buffer(800 + k % 4, 42, 0);
            r.draw_indexed(36, 1, 0, 0, 0);
        }
        r.flush();
        let total = start.elapsed().as_nanos() as f64;
        let drain = (drain_ns.load(Ordering::Relaxed) - d0) as f64;
        (total - drain) / f64::from(n)
    };
    let warm = round(&mut r);
    let mut ns: Vec<f64> = (0..5).map(|_| round(&mut r)).collect();
    ns.sort_by(f64::total_cmp);
    println!(
        "front draw rounds bench (recorder only, ring walk excluded): warm-up {warm:.0} ns, rounds {:.0}/{:.0}/{:.0}/{:.0}/{:.0} ns per draw (min/median {:.0}/{:.0})",
        ns[0], ns[1], ns[2], ns[3], ns[4], ns[0], ns[2]
    );
}

/// `Holds::replace` with and without `holds_lean`: an FFXIV-shaped draw's slot changes (two
/// constant buffers, three shader resources of which two change, a shader pair every 8th draw)
/// over 3000 heap objects, the slot pointers checked the same both ways.
/// `cargo test -p vmmate-d3d --release --lib holds_replace_bench -- --ignored --nocapture`
#[test]
#[ignore]
fn holds_replace_bench() {
    let objs: Vec<Box<[u8; 256]>> = (0..3000).map(|_| Box::new([0u8; 256])).collect();
    let addr = |i: usize| objs[i % objs.len()].as_ptr() as usize;
    let run = |lean: bool| {
        set_holds_lean_for_test(Some(lean));
        let mut h = Holds::default();
        let n = 400_000usize;
        let mut changes = 0u64;
        let start = std::time::Instant::now();
        for i in 0..n {
            let k = i * 7 % 2900;
            let mut put = |slot: usize, o: usize| {
                if h.get(slot) != o {
                    h.replace(slot, 1000, o, o);
                    changes += 1;
                }
            };
            if i % 8 == 0 {
                put(18, addr(2900 + i / 8 % 5));
                put(22, addr(2905 + i / 8 % 7));
            }
            put(120, addr(k));
            put(135, addr(k + 1));
            put(300, addr(k + 2));
            put(301, addr(2950 + i % 3));
            put(302, addr(2999));
        }
        let ns = start.elapsed().as_nanos() as f64;
        let sum: usize = h.ptrs.iter().fold(0usize, |a, &p| a.wrapping_add(p));
        set_holds_lean_for_test(None);
        (ns / n as f64, ns / changes as f64, sum, h.set.len())
    };
    let _ = run(false);
    let full = run(false);
    let lean = run(true);
    assert_eq!(full.2, lean.2, "the same slot pointers both ways");
    assert_eq!(lean.3, 0, "lean keeps no identities");
    println!(
        "holds replace bench: identities kept {:.1} ns per draw ({:.1} per change); lean {:.1} ns per draw ({:.1} per change)",
        full.0, full.1, lean.0, lean.1
    );
    // OMSetRenderTargets' hazard walk over the 6 x 128 shader resource slots (from slot 300),
    // with 12 views bound in two stages: every slot, or the held bits
    set_lean_calls_for_test(Some(true));
    let mut h = Holds::default();
    for i in (0..8).chain(128..132) {
        h.replace(300 + i, 1100, addr(i), addr(i));
    }
    let walks = 200_000u32;
    let start = std::time::Instant::now();
    let mut every = 0usize;
    for _ in 0..walks {
        every += (300..300 + 768)
            .filter(|&i| std::hint::black_box(h.get(i)) != 0)
            .count();
    }
    let every_ns = start.elapsed().as_nanos() as f64 / f64::from(walks);
    let start = std::time::Instant::now();
    let mut held = 0usize;
    for _ in 0..walks {
        held += std::hint::black_box(&h).held_in(300, 300 + 768).count();
    }
    let held_ns = start.elapsed().as_nanos() as f64 / f64::from(walks);
    set_lean_calls_for_test(None);
    assert_eq!(every, held);
    println!("hazard walk bench: every slot {every_ns:.1} ns, held bits {held_ns:.1} ns");
}

/// With `holds_lean` a slot change still hands back the pointer it replaced.
#[test]
fn holds_lean_returns_the_replaced_pointer() {
    set_holds_lean_for_test(Some(true));
    let mut h = Holds::default();
    assert_eq!(h.replace(3, 8, 0x1000, 0x1000), 0);
    assert_eq!(h.replace(3, 8, 0x2000, 0x2000), 0x1000);
    assert_eq!(h.get(3), 0x2000);
    assert_eq!(
        h.replace(9, 8, 0x3000, 0x3000),
        0,
        "past the end: nothing held"
    );
    assert!(h.ids.is_empty() && h.set.is_empty());
    set_holds_lean_for_test(None);
}

/// `Holds::held_in` with `lean_calls`: the slots in range that hold a pointer, across word
/// edges, and none once cleared.
#[test]
fn holds_held_in_lists_the_bound_slots_of_a_range() {
    set_lean_calls_for_test(Some(true));
    let mut h = Holds::default();
    for i in [0usize, 63, 64, 127, 128, 500, 999] {
        h.replace(i, 1000, 0x1000 + i * 16, 0x1000 + i * 16);
    }
    let got = |h: &Holds, lo, hi| h.held_in(lo, hi).collect::<Vec<_>>();
    assert_eq!(got(&h, 0, 1000), [0, 63, 64, 127, 128, 500, 999]);
    assert_eq!(got(&h, 63, 128), [63, 64, 127]);
    assert_eq!(got(&h, 64, 64), Vec::<usize>::new());
    assert_eq!(got(&h, 1, 63), Vec::<usize>::new());
    assert_eq!(got(&h, 128, 129), [128]);
    h.replace(64, 1000, 0, 0);
    assert_eq!(got(&h, 63, 128), [63, 127]);
    let walked: Vec<usize> = (0..1000).filter(|&i| h.get(i) != 0).collect();
    assert_eq!(got(&h, 0, 1000), walked);
    set_lean_calls_for_test(None);
}

/// D3D-OOB: D3D12 vertex buffer view sizes (`set_vertex_buffer_sizes`) reach the consumer as
/// `Ext::VertexBufferSizes` after the SetVertexBuffers of their slots: when they change, again
/// after a new SetVertexBuffers of the slot (the consumer resets it to the whole buffer), never
/// for D3D11 (no sizes set) and never to a consumer before MINOR_VB_SIZES.
#[test]
fn vertex_buffer_sizes_follow_their_bindings() {
    let sizes = |log: &Log| -> Vec<(u32, Vec<u32>)> {
        take(log)
            .iter()
            .filter_map(|x| match x.any() {
                Any::Ext(Ext::VertexBufferSizes { start_slot, sizes }) => {
                    Some((start_slot, sizes.iter().collect()))
                }
                _ => None,
            })
            .collect()
    };
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let (_tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.flush();
    assert!(sizes(&log).is_empty(), "D3D11 sets none");
    // a pass: sent once, not again while unchanged, again after the slot is bound again (the
    // consumer resets a SetVertexBuffers slot to the whole buffer)
    r.set_vertex_buffer_sizes(0, &[24]);
    r.draw(3, 1, 0, 0);
    r.draw(3, 1, 0, 0);
    r.set_vertex_buffers(
        0,
        &[VertexBuffer {
            buffer: s.vb,
            stride: 12,
            offset: 12,
        }],
    );
    r.draw(3, 1, 0, 0);
    r.flush();
    assert_eq!(sizes(&log), [(0, vec![24]), (0, vec![24])]);
    // the next pass starts from the whole buffer again
    r.draw(3, 1, 0, 0);
    r.flush();
    assert_eq!(sizes(&log), [(0, vec![24])], "per pass");
    r.set_vertex_buffer_sizes(0, &[u32::MAX]);
    r.draw(3, 1, 0, 0);
    r.flush();
    assert!(
        sizes(&log).is_empty(),
        "the whole buffer: the consumer's default"
    );

    let (mut r, log) = recorder_v(vmmate_gpucmd::cmd::MINOR_VB_SIZES - 1);
    let s = triangle_objects(&mut r);
    let (_tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    r.set_vertex_buffer_sizes(0, &[24]);
    r.draw(3, 1, 0, 0);
    r.flush();
    assert!(sizes(&log).is_empty(), "older consumer");
}

/// A 64x64 D32_FLOAT depth target + its DSV.
fn depth_target(r: &mut Recorder) -> (u32, Target) {
    const D32: u32 = 40;
    let tex = r.create_texture2d(
        Texture2DDesc {
            width: 64,
            height: 64,
            mip_levels: 1,
            array_size: 1,
            format: D32,
            sample_count: 1,
            bind_flags: 0x40,
            ..Default::default()
        },
        &[],
    );
    let dsv = r.create_view(
        ViewKind::DepthStencil,
        ViewDesc {
            resource: tex,
            format: D32,
            dimension: 3,
            slices: 1,
            ..Default::default()
        },
    );
    (
        tex,
        Target {
            view: dsv,
            format: D32,
            samples: 1,
        },
    )
}

/// Splits a drained command log into slices of records from each `BeginPass` through its
/// matching `EndPass`.
fn passes_of(recs: &[Rec]) -> Vec<&[Rec]> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, r) in recs.iter().enumerate() {
        match r.any() {
            Any::Core(Cmd::BeginPass { .. }) => start = Some(i),
            Any::Core(Cmd::EndPass) => {
                if let Some(s) = start.take() {
                    out.push(&recs[s..=i]);
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn rect_clear_unbound_dsv_restores_state() {
    use crate::recorder::RectClear;
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let o = r.create_rect_clear_objects();
    let (_rt, rtv) = target(&mut r);
    let (_d0, dsv0) = depth_target(&mut r);
    let (_d1, atlas) = depth_target(&mut r);
    settle(&mut r, &log);

    let app_vp = Viewport {
        x: 4.0,
        y: 5.0,
        width: 50.0,
        height: 50.0,
        min_depth: 0.1,
        max_depth: 0.9,
    };
    let app_sc = Rect {
        left: 1,
        top: 2,
        right: 30,
        bottom: 40,
    };
    r.set_render_targets(&[rtv], Some(dsv0));
    bind_triangle(&mut r, &s);
    r.set_viewports(&[app_vp]);
    r.set_scissors(&[app_sc]);
    r.draw(3, 1, 0, 0);

    r.clear_rects(
        &o,
        atlas,
        1,
        (64, 64),
        RectClear::Depth {
            flags: 1,
            depth: 0.5,
            stencil: 0,
        },
        &[[32, 0, 64, 32]],
    );
    r.draw(3, 1, 0, 0);
    r.flush();

    let recs = take(&log);
    let passes = passes_of(&recs);
    assert_eq!(passes.len(), 3, "app pass, atlas clear pass, app pass");

    match passes[1][0].cmd() {
        Cmd::BeginPass { colors, depth } => {
            assert_eq!(colors.iter().count(), 0);
            assert_eq!(depth.dsv, atlas.view);
            assert_eq!(depth.depth_load, LoadAction::Load as u32);
        }
        other => panic!("expected BeginPass, got {other:?}"),
    }
    let tile = Rect {
        left: 32,
        top: 0,
        right: 64,
        bottom: 32,
    };
    let mut clear_scissors = Vec::new();
    let mut clear_draws = Vec::new();
    for rec in passes[1] {
        match rec.any() {
            Any::Core(Cmd::SetScissors { rects }) => {
                clear_scissors.push(rects.iter().collect::<Vec<_>>());
            }
            Any::Core(Cmd::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                start_instance,
            }) => {
                clear_draws.push((vertex_count, instance_count, start_vertex, start_instance));
            }
            _ => {}
        }
    }
    assert_eq!(clear_scissors, [vec![tile]]);
    assert_eq!(clear_draws, [(3, 1, 0, 0)]);

    match passes[2][0].cmd() {
        Cmd::BeginPass { colors, depth } => {
            let cs: Vec<_> = colors.iter().map(|c| c.rtv).collect();
            assert_eq!(cs, [rtv.view]);
            assert_eq!(depth.dsv, dsv0.view);
        }
        other => panic!("expected BeginPass, got {other:?}"),
    }
    let mut next_state = None;
    let mut next_vp = None;
    let mut next_sc = None;
    for rec in passes[2] {
        match rec.any() {
            Any::Core(Cmd::SetState { state }) => next_state = Some(state),
            Any::Core(Cmd::SetViewports { viewports }) => {
                next_vp = Some(viewports.iter().collect::<Vec<_>>());
            }
            Any::Core(Cmd::SetScissors { rects }) => {
                next_sc = Some(rects.iter().collect::<Vec<_>>());
            }
            _ => {}
        }
    }
    let st = next_state.expect("SetState after clear");
    assert_eq!(st.vs, s.vs);
    assert_eq!(st.ps, s.ps);
    assert_eq!(st.input_layout, s.il);
    assert_eq!(next_vp.expect("SetViewports"), [app_vp]);
    assert_eq!(next_sc.expect("SetScissors"), [app_sc]);
}

#[test]
fn rect_clear_two_rects_gives_two_scissored_draws() {
    use crate::recorder::{ColorKind, RectClear};
    let (mut r, log) = recorder();
    let o = r.create_rect_clear_objects();
    let (_rt, rtv) = target(&mut r);
    settle(&mut r, &log);

    r.clear_rects(
        &o,
        rtv,
        1,
        (64, 64),
        RectClear::Color {
            value: [1.0f32.to_bits(), 0, 0, 1.0f32.to_bits()],
            kind: ColorKind::Float,
        },
        &[[0, 0, 16, 16], [32, 32, 64, 64]],
    );
    r.flush();

    let recs = take(&log);
    let mut cur_sc = Vec::new();
    let mut drawn = Vec::new();
    for rec in &recs {
        match rec.any() {
            Any::Core(Cmd::SetScissors { rects }) => cur_sc = rects.iter().collect(),
            Any::Core(Cmd::Draw {
                vertex_count,
                instance_count,
                start_vertex,
                start_instance,
            }) => {
                assert_eq!(
                    (vertex_count, instance_count, start_vertex, start_instance),
                    (3, 1, 0, 0)
                );
                drawn.push(cur_sc.clone());
            }
            _ => {}
        }
    }
    assert_eq!(
        drawn,
        [
            vec![Rect {
                left: 0,
                top: 0,
                right: 16,
                bottom: 16
            }],
            vec![Rect {
                left: 32,
                top: 32,
                right: 64,
                bottom: 64
            }],
        ]
    );
}

#[test]
fn rect_clear_of_the_only_attachment_keeps_the_open_pass() {
    use crate::recorder::RectClear;
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let o = r.create_rect_clear_objects();
    let (_d0, dsv0) = depth_target(&mut r);
    settle(&mut r, &log);

    r.set_render_targets(&[], Some(dsv0));
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    r.clear_rects(
        &o,
        dsv0,
        1,
        (64, 64),
        RectClear::Depth {
            flags: 1,
            depth: 0.25,
            stencil: 0,
        },
        &[[0, 0, 32, 32]],
    );
    r.draw(3, 1, 0, 0);
    r.flush();

    let recs = take(&log);
    let passes = passes_of(&recs);
    assert_eq!(passes.len(), 1, "the clear must not end the open pass");
    let mut cur_ps = u32::MAX;
    let mut draw_ps = Vec::new();
    for rec in passes[0] {
        match rec.any() {
            Any::Core(Cmd::SetState { state }) => cur_ps = state.ps,
            Any::Core(Cmd::Draw { .. }) => draw_ps.push(cur_ps),
            _ => {}
        }
    }
    assert_eq!(draw_ps, [s.ps, 0, s.ps]);
}

#[test]
fn rect_clear_binds_its_target_alone() {
    use crate::recorder::RectClear;
    let (mut r, log) = recorder();
    let s = triangle_objects(&mut r);
    let o = r.create_rect_clear_objects();
    let (_rt, rtv) = target(&mut r);
    let (_d0, dsv0) = depth_target(&mut r);
    settle(&mut r, &log);
    r.set_render_targets(&[rtv], Some(dsv0));
    bind_triangle(&mut r, &s);
    r.draw(3, 1, 0, 0);
    let what = RectClear::Depth {
        flags: 1,
        depth: 0.25,
        stencil: 0,
    };
    r.clear_rects(&o, dsv0, 1, (64, 64), what, &[[0, 0, 32, 32]]);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs = take(&log);
    let colors: Vec<usize> = passes_of(&recs)
        .iter()
        .map(|p| match p[0].cmd() {
            Cmd::BeginPass { colors, depth } => {
                assert_eq!(depth.dsv, dsv0.view);
                colors.iter().count()
            }
            c => panic!("{c:?}"),
        })
        .collect();
    assert_eq!(colors, [1, 0, 1]);
}

#[test]
fn rect_clear_orders_pending_whole_clear_first() {
    use crate::recorder::{ColorKind, RectClear};
    let (mut r, log) = recorder();
    let o = r.create_rect_clear_objects();
    let (_rt, rtv) = target(&mut r);
    let (_rt2, rtv2) = target(&mut r);
    settle(&mut r, &log);

    r.set_render_targets(&[rtv], None);
    r.clear_render_target(rtv.view, [0.1, 0.2, 0.3, 1.0]);
    r.clear_rects(
        &o,
        rtv,
        1,
        (64, 64),
        RectClear::Color {
            value: [1.0f32.to_bits(); 4],
            kind: ColorKind::Float,
        },
        &[[0, 0, 16, 16]],
    );
    r.flush();
    let recs = take(&log);
    let begin = recs
        .iter()
        .position(|x| matches!(x.any(), Any::Core(Cmd::BeginPass { .. })))
        .expect("BeginPass");
    let draw = recs
        .iter()
        .position(|x| matches!(x.any(), Any::Core(Cmd::Draw { .. })))
        .expect("Draw");
    assert!(begin < draw);
    match recs[begin].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let cs: Vec<_> = colors.iter().collect();
            assert_eq!(cs.len(), 1);
            assert_eq!(cs[0].rtv, rtv.view);
            assert_eq!(cs[0].load, LoadAction::Clear);
            assert_eq!(cs[0].clear, [0.1, 0.2, 0.3, 1.0]);
        }
        other => panic!("expected BeginPass, got {other:?}"),
    }
    assert!(
        !recs
            .iter()
            .any(|x| matches!(x.any(), Any::Core(Cmd::ClearRenderTargetView { .. }))),
        "folded whole clear must not repeat after the rect draw"
    );

    r.set_render_targets(&[rtv, rtv2], None);
    r.clear_render_target(rtv.view, [0.4, 0.5, 0.6, 1.0]);
    r.clear_rects(
        &o,
        rtv,
        1,
        (64, 64),
        RectClear::Color {
            value: [1.0f32.to_bits(); 4],
            kind: ColorKind::Float,
        },
        &[[0, 0, 16, 16]],
    );
    r.flush();
    let recs = take(&log);
    let clear = recs
        .iter()
        .position(|x| {
            matches!(
                x.any(),
                Any::Core(Cmd::ClearRenderTargetView { rtv: v, color })
                    if v == rtv.view && color == [0.4, 0.5, 0.6, 1.0]
            )
        })
        .expect("flushed ClearRenderTargetView");
    let draw = recs
        .iter()
        .position(|x| matches!(x.any(), Any::Core(Cmd::Draw { .. })))
        .expect("Draw");
    assert!(clear < draw, "pending whole clear must precede rect draw");
    assert!(
        !recs[draw..]
            .iter()
            .any(|x| matches!(x.any(), Any::Core(Cmd::ClearRenderTargetView { .. }))),
        "no whole clear after the rect draw"
    );
}

#[test]
fn rect_clear_restores_depth_bounds() {
    use crate::recorder::RectClear;
    let (mut r, log) = recorder_v(vmmate_gpucmd::VERSION_MINOR);
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives this second view (only the hello words are written).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.publish_hello(&vmmate_gpucmd::GpuHello {
        apple_family: 7,
        flags: vmmate_gpucmd::hello_flags::DEPTH_BOUNDS,
        ..Default::default()
    });
    let s = triangle_objects(&mut r);
    let o = r.create_rect_clear_objects();
    let (_d0, dsv0) = depth_target(&mut r);
    settle(&mut r, &log);

    r.set_render_targets(&[], Some(dsv0));
    bind_triangle(&mut r, &s);
    r.set_depth_bounds(0.2, 0.8);
    r.draw(3, 1, 0, 0);
    r.clear_rects(
        &o,
        dsv0,
        1,
        (64, 64),
        RectClear::Depth {
            flags: 1,
            depth: 0.5,
            stencil: 0,
        },
        &[[0, 0, 32, 32]],
    );
    r.draw(3, 1, 0, 0);
    r.flush();

    let bounds: Vec<(f32, f32)> = take(&log)
        .iter()
        .filter_map(|x| match x.any() {
            Any::Ext(Ext::DepthBounds { min, max }) => Some((min, max)),
            _ => None,
        })
        .collect();
    assert_eq!(bounds, [(0.2, 0.8), (0.0, 1.0), (0.2, 0.8)]);
}

//! Fail-first recorder tests for persistent pass bindings and mid-pass unbound clears.

use super::*;
use crate::recorder::{TestOp, set_persist_pass_for_test};
use vmmate_gpucmd::cmd::SamplerDesc;

const D32_FLOAT: u32 = 40;
const R16_UINT: u32 = 57;

/// Restores `set_persist_pass_for_test(None)` on drop (even on assertion failure).
struct PersistGuard;

impl PersistGuard {
    fn set(on: bool) -> Self {
        set_persist_pass_for_test(Some(on));
        Self
    }
}

impl Drop for PersistGuard {
    fn drop(&mut self) {
        set_persist_pass_for_test(None);
    }
}

fn depth_target(r: &mut Recorder) -> (u32, Target) {
    let tex = r.create_texture2d(
        Texture2DDesc {
            width: 64,
            height: 64,
            mip_levels: 1,
            array_size: 1,
            format: D32_FLOAT,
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
            format: D32_FLOAT,
            dimension: 3,
            slices: 1,
            ..Default::default()
        },
    );
    (
        tex,
        Target {
            view: dsv,
            format: D32_FLOAT,
            samples: 1,
        },
    )
}

struct FullRig {
    rt_a: Target,
    rt_b: Target,
    dsv_a: Target,
    unbound_rtv: Target,
    unbound_dsv: Target,
    unbound_tex: u32,
}

/// Creates and binds a full graphics binding set (PSO, VB, IB, CB, SRV, sampler, viewport,
/// scissor) plus bound targets `(rt_a, dsv_a)` and unbound targets for clear/discard tests.
fn setup_full_rig(r: &mut Recorder) -> FullRig {
    let s = triangle_objects(r);
    let (_, rt_a) = target(r);
    let (_, rt_b) = target(r);
    let (_, dsv_a) = depth_target(r);
    let (unbound_tex, unbound_rtv) = target(r);
    let (_, unbound_dsv) = depth_target(r);

    let indices: Vec<u8> = [0u16, 1, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
    let ib = r.create_buffer(
        BufferDesc {
            size: indices.len() as u32,
            bind_flags: 2,
            ..Default::default()
        },
        Some(&indices),
    );
    // > 4096 bytes so it stays a real SetConstantBuffer binding (not inlined).
    let cb = r.create_buffer(
        BufferDesc {
            size: 8192,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    let (srv_tex, _) = target(r);
    let srv = r.create_view(
        ViewKind::ShaderResource,
        ViewDesc {
            resource: srv_tex,
            format: BGRA,
            dimension: 4,
            mip_levels: 1,
            slices: 1,
            ..Default::default()
        },
    );
    let smp = r.create_sampler(SamplerDesc::default());

    r.set_render_targets(&[rt_a], Some(dsv_a));
    bind_triangle(r, &s);
    r.set_scissors(&[Rect {
        left: 0,
        top: 0,
        right: 64,
        bottom: 64,
    }]);
    r.set_index_buffer(ib, R16_UINT, 0);
    r.set_constant_buffers(ShaderStage::Vertex, 0, &[cb]);
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb]);
    r.set_shader_resources(ShaderStage::Pixel, 0, &[srv]);
    r.set_samplers(ShaderStage::Pixel, 0, &[smp]);

    FullRig {
        rt_a,
        rt_b,
        dsv_a,
        unbound_rtv,
        unbound_dsv,
        unbound_tex,
    }
}

fn is_binding_op(name: &str) -> bool {
    matches!(
        name,
        "SetState"
            | "SetDynamic"
            | "SetVertexBuffers"
            | "SetIndexBuffer"
            | "SetConstantBuffer"
            | "SetConstantBytes"
            | "SetShaderResources"
            | "SetSamplers"
            | "SetViewports"
            | "SetScissors"
            | "SetGeometryShader"
            | "SetTessShaders"
            | "SetUnorderedAccessViews"
            | "DepthBounds"
            | "VertexBufferSizes"
    )
}

/// Runs the T1 sequence (draw; clear unbound RTV; clear unbound DSV; discard unbound resource;
/// draw; flush) and returns the captured wire records plus the recorder's `TestOp` log.
fn run_t1_sequence(persist: bool, consumer_minor: u16) -> (Vec<Rec>, Vec<TestOp>) {
    let _guard = PersistGuard::set(persist);
    let (mut r, log) = recorder_v(consumer_minor);
    let rig = setup_full_rig(&mut r);
    settle(&mut r, &log);
    r.test_ops.clear();

    r.draw_indexed(3, 1, 0, 0, 0);
    r.clear_render_target(rig.unbound_rtv.view, [0.2, 0.4, 0.6, 1.0]);
    r.clear_depth_stencil(rig.unbound_dsv.view, 1, 1.0, 0);
    r.discard(rig.unbound_tex);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();

    let recs = take(&log);
    let test_ops = std::mem::take(&mut r.test_ops);
    (recs, test_ops)
}

/// (T1) persist on, consumer minor >= 40: draw; clear an UNBOUND RTV; clear an UNBOUND DSV;
/// Discard an unbound resource; draw. Expect exactly ONE BeginPass, no EndPass between the two
/// draws, and the second draw re-sends no unchanged binding.
#[test]
fn persist_t1_unbound_clears_and_discard_keep_pass_open() {
    let (recs, test_ops) = run_t1_sequence(true, 40);
    assert_eq!(
        test_ops.len(),
        3,
        "expected ClearRtv, ClearDsv, Discard in TestOp log: {test_ops:?}"
    );
    assert!(matches!(test_ops[0], TestOp::ClearRtv(_, _)));
    assert!(matches!(test_ops[1], TestOp::ClearDsv(_, 1)));
    assert!(matches!(test_ops[2], TestOp::Discard(_)));

    let names = ops(&recs);
    let begin_count = names.iter().filter(|n| *n == "BeginPass").count();
    assert_eq!(
        begin_count, 1,
        "unbound clears/discard must not split the pass (got {begin_count} BeginPass): {names:?}"
    );

    let draws: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "DrawIndexed").then_some(i))
        .collect();
    assert_eq!(draws.len(), 2, "expected 2 draws: {names:?}");
    let between = &names[draws[0] + 1..draws[1]];

    assert!(
        !between.iter().any(|n| n == "EndPass" || n == "BeginPass"),
        "expected no EndPass/BeginPass between the two draws: {between:?}"
    );
    assert_eq!(
        between,
        &["ClearRenderTargetView", "ClearDepthStencilView", "Discard",],
        "second draw must re-send no unchanged binding: {between:?}"
    );
    assert!(
        !between.iter().any(|n| is_binding_op(n)),
        "unexpected binding re-send between draws: {between:?}"
    );
}

/// (T2) persist on: a render-target change ends the pass and begins a new one. The new pass
/// must not re-send unchanged SetState/CBs/SRVs/samplers/VBs/IB/viewports.
#[test]
fn persist_t2_target_change_does_not_resend_unchanged_bindings() {
    let _guard = PersistGuard::set(true);
    let (mut r, log) = recorder_v(40);
    let rig = setup_full_rig(&mut r);
    // Keep same target shape (1 BGRA RT, no DSV) across both passes so PipelineState matches.
    r.set_render_targets(&[rig.rt_a], None);
    settle(&mut r, &log);

    r.draw_indexed(3, 1, 0, 0, 0);
    r.set_render_targets(&[rig.rt_b], None);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();

    let names = ops(&take(&log));
    let begins: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "BeginPass").then_some(i))
        .collect();
    let draws: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "DrawIndexed").then_some(i))
        .collect();
    assert_eq!(
        begins.len(),
        2,
        "target change must open a second pass: {names:?}"
    );
    assert_eq!(draws.len(), 2, "expected 2 draws: {names:?}");
    assert!(
        names[draws[0] + 1..begins[1]]
            .iter()
            .any(|n| n == "EndPass"),
        "target change must end pass 1 before pass 2: {names:?}"
    );

    let pass2_before_draw = &names[begins[1] + 1..draws[1]];
    let resent: Vec<&String> = pass2_before_draw
        .iter()
        .filter(|n| is_binding_op(n))
        .collect();
    assert!(
        resent.is_empty(),
        "pass 2 must not re-send unchanged bindings, got: {resent:?} (full: {names:?})"
    );
}

/// (T3) persist off, or consumer minor 39: the stream is byte-identical to today's for the T1
/// sequence (EndPass before the clear, everything re-sent).
#[test]
fn persist_t3_off_or_minor_39_is_byte_identical_to_legacy() {
    let (legacy_recs, _) = run_t1_sequence(false, 39);
    let (off_v40_recs, _) = run_t1_sequence(false, 40);
    let (on_v39_recs, _) = run_t1_sequence(true, 39);

    fn raw(recs: &[Rec]) -> Vec<&[u8]> {
        recs.iter().map(|r| r.bytes.as_slice()).collect()
    }
    assert_eq!(
        raw(&off_v40_recs),
        raw(&legacy_recs),
        "persist OFF with consumer minor 40 must be byte-identical to legacy"
    );
    assert_eq!(
        raw(&on_v39_recs),
        raw(&legacy_recs),
        "persist ON with consumer minor 39 must be byte-identical to legacy"
    );

    let names = ops(&legacy_recs);
    let draws: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "DrawIndexed").then_some(i))
        .collect();
    assert_eq!(draws.len(), 2, "{names:?}");
    let between = &names[draws[0] + 1..draws[1]];
    assert_eq!(
        between.first().map(String::as_str),
        Some("EndPass"),
        "legacy must end the pass before the unbound clear: {between:?}"
    );
    assert!(
        between.iter().any(|n| n == "BeginPass"),
        "legacy must open a second pass before draw 2: {between:?}"
    );
    for expected in [
        "SetState",
        "SetDynamic",
        "SetViewports",
        "SetScissors",
        "SetVertexBuffers",
        "SetIndexBuffer",
        "SetConstantBuffer",
        "SetShaderResources",
        "SetSamplers",
    ] {
        assert!(
            between.iter().any(|n| n == expected),
            "legacy must re-send {expected} after BeginPass: {between:?}"
        );
    }
}

/// (T4) persist on: a clear of a BOUND target inside an open pass still ends the pass, as
/// today (both bound RTV and bound DSV).
#[test]
fn persist_t4_clear_of_bound_target_still_ends_pass() {
    let _guard = PersistGuard::set(true);
    let (mut r, log) = recorder_v(40);
    let rig = setup_full_rig(&mut r);
    settle(&mut r, &log);
    r.test_ops.clear();

    r.draw_indexed(3, 1, 0, 0, 0);
    r.clear_render_target(rig.rt_a.view, [1.0, 0.0, 0.0, 1.0]);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.clear_depth_stencil(rig.dsv_a.view, 1, 0.5, 0);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();

    let recs = take(&log);
    let names = ops(&recs);
    let begins: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "BeginPass").then_some(i))
        .collect();
    let draws: Vec<usize> = names
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n == "DrawIndexed").then_some(i))
        .collect();

    assert_eq!(
        begins.len(),
        3,
        "each bound clear must start a new pass: {names:?}"
    );
    assert_eq!(draws.len(), 3, "{names:?}");
    assert!(
        names[draws[0] + 1..begins[1]]
            .iter()
            .any(|n| n == "EndPass"),
        "bound RTV clear must end pass 1: {names:?}"
    );
    assert!(
        names[draws[1] + 1..begins[2]]
            .iter()
            .any(|n| n == "EndPass"),
        "bound DSV clear must end pass 2: {names:?}"
    );
    match recs[begins[1]].cmd() {
        Cmd::BeginPass { colors, .. } => {
            let c = colors.iter().next().expect("color attachment");
            assert_eq!(c.rtv, rig.rt_a.view);
            assert_eq!(c.load, LoadAction::Clear);
            assert_eq!(c.clear, [1.0, 0.0, 0.0, 1.0]);
        }
        c => panic!("expected BeginPass: {c:?}"),
    }
    match recs[begins[2]].cmd() {
        Cmd::BeginPass { depth, .. } => {
            assert_eq!(depth.dsv, rig.dsv_a.view);
            assert_eq!(depth.depth_load, LoadAction::Clear as u32);
            assert_eq!(depth.clear_depth, 0.5);
        }
        c => panic!("expected BeginPass: {c:?}"),
    }
}

/// Item 1 & 6: after a chunk splice (deferred-context replay) or a consumer swap (`set_kick`),
/// the producer re-sends `Ext::PersistPass { persist: true }` and every bound graphics state
/// before the next draw.
#[test]
fn persist_t5_resends_persist_pass_and_all_bindings_after_restart_and_chunk_splice() {
    let _guard = PersistGuard::set(true);
    let (mut r, log) = recorder_v(40);
    let rig = setup_full_rig(&mut r);
    settle(&mut r, &log);

    // First draw enables persistent-pass mode once.
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();
    let pass1 = take(&log);
    assert!(
        pass1
            .iter()
            .any(|rec| matches!(rec.any(), Any::Ext(Ext::PersistPass { persist: true }))),
        "first pass must negotiate PersistPass(true): {:?}",
        ops(&pass1)
    );

    // 1. Chunk splice (deferred-context replay): must exit persist mode before splicing, then
    //    re-enter PersistPass(true) and re-send every binding at the device's next pass.
    let shared = Arc::new(Mutex::new(r));
    let cfg = Recorder::chunk_cfg(&shared).expect("chunk_cfg");
    let mut chunk = Recorder::new_chunk(&cfg, None).expect("chunk");
    let out = chunk.finish_chunk().expect("empty chunk");
    drop(chunk);
    drop(cfg);
    let mut r = Arc::try_unwrap(shared)
        .unwrap_or_else(|_| panic!("sole owner"))
        .into_inner()
        .unwrap();
    r.splice(&out);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();

    let after_splice = take(&log);
    let after_splice_names = ops(&after_splice);
    let exit_pos = after_splice
        .iter()
        .position(|rec| matches!(rec.any(), Any::Ext(Ext::PersistPass { persist: false })))
        .expect("splice must emit PersistPass(false)");
    let reenter_pos = after_splice
        .iter()
        .position(|rec| matches!(rec.any(), Any::Ext(Ext::PersistPass { persist: true })))
        .expect("next pass after splice must re-send PersistPass(true)");
    assert!(
        exit_pos < reenter_pos,
        "PersistPass(false) must precede re-entry: {after_splice_names:?}"
    );
    let resent = &after_splice_names[reenter_pos + 1..];
    for expected in [
        "BeginPass",
        "SetState",
        "SetDynamic",
        "SetViewports",
        "SetScissors",
        "SetVertexBuffers",
        "SetIndexBuffer",
        "SetConstantBuffer",
        "SetShaderResources",
        "SetSamplers",
        "DrawIndexed",
    ] {
        assert!(
            resent.iter().any(|n| n == expected),
            "must re-send {expected} after chunk splice: {resent:?}"
        );
    }

    // 2. Simulated consumer restart (`set_kick` attaching a fresh consumer): must re-send
    //    PersistPass(true) and every binding before the next draw.
    let (drain2, log2) = drainer_v(&r, Some(40));
    r.set_kick(drain2);
    r.set_render_targets(&[rig.rt_b], None);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();
    let after_restart = take(&log2);
    let after_restart_names = ops(&after_restart);
    assert!(
        after_restart
            .iter()
            .any(|rec| matches!(rec.any(), Any::Ext(Ext::PersistPass { persist: true }))),
        "must re-send PersistPass(true) after consumer swap: {after_restart_names:?}"
    );
    for expected in [
        "BeginPass",
        "SetState",
        "SetDynamic",
        "SetViewports",
        "SetScissors",
        "SetVertexBuffers",
        "SetIndexBuffer",
        "SetConstantBuffer",
        "SetShaderResources",
        "SetSamplers",
        "DrawIndexed",
    ] {
        assert!(
            after_restart_names.iter().any(|n| n == expected),
            "must re-send {expected} after consumer swap: {after_restart_names:?}"
        );
    }
}

/// Item 3: ClearState under persist emits a single PersistPass(true) reset outside a pass
/// and clears sent_* shadows so subsequent bindings go out cleanly.
#[test]
fn persist_t6_clear_state_resets_via_persist_pass() {
    let _guard = PersistGuard::set(true);
    let (mut r, log) = recorder_v(40);
    let rig = setup_full_rig(&mut r);
    settle(&mut r, &log);

    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();
    take(&log);

    r.clear_state();
    r.set_render_targets(&[rig.rt_a], None);
    r.flush();
    let recs = take(&log);
    assert!(
        recs.iter()
            .any(|rec| matches!(rec.any(), Any::Ext(Ext::PersistPass { persist: true }))),
        "ClearState under persist must emit PersistPass(true) reset: {:?}",
        ops(&recs)
    );
}

/// Item 10 (sentinel regression test): with `VMMATE_D3D_PERSIST_PASS` OFF, setting constant
/// bytes on a slot and then unbinding that slot in the same pass MUST emit
/// `Cmd::SetConstantBuffer { buffer: 0 }` on the second draw. Without the `u32::MAX` sentinel
/// written into `sent_cbs`, `sent_cbs[s][slot]` stayed `Cb::default()` (`buffer: 0`) so the
/// unbind diff saw `Cb::default() == Cb::default()` and left the bytes bound on the executor.
#[test]
fn constant_bytes_then_unbind_same_pass_emits_null_cb_with_persist_off() {
    let _guard = PersistGuard::set(false);
    let (mut r, log) = recorder_v(40);
    let rig = setup_full_rig(&mut r);
    settle(&mut r, &log);

    r.set_constant_bytes(ShaderStage::Pixel, 0, &[0x42u8; 16]);
    r.draw_indexed(3, 1, 0, 0, 0);
    // Unbind PS cb0 in the SAME open pass and draw again.
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[0]);
    r.draw_indexed(3, 1, 0, 0, 0);
    r.flush();

    let recs = take(&log);
    let bytes_pos = recs
        .iter()
        .position(|rec| {
            matches!(
                rec.any(),
                Any::Core(Cmd::SetConstantBytes {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    ..
                })
            )
        })
        .expect("first draw must emit SetConstantBytes on PS slot 0");
    let unbind_pos = recs
        .iter()
        .skip(bytes_pos + 1)
        .position(|rec| {
            matches!(
                rec.any(),
                Any::Core(Cmd::SetConstantBuffer {
                    stage: ShaderStage::Pixel,
                    slot: 0,
                    buffer: 0,
                    offset: 0,
                    size: 0,
                })
            )
        })
        .expect("unbinding PS slot 0 in the same pass must emit SetConstantBuffer(0)");
    let _ = (rig, unbind_pos);
}

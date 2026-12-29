//! Compile lookahead (`VMMATE_COMPILE_LOOKAHEAD=1`, docs/designs/compile-lookahead.md): at a draw that
//! misses the pipeline cache the executor walks the commands queued behind it and builds their
//! pipelines on the prewarm workers; those draws then take them. Mac GPU tests.
//!
//! Written on Linux and never run before the Mac pass. The counts below rest on three things
//! nobody has observed on a device; if a test fails, check them first:
//!
//! 1. **One ring and one consumer per rig.** `Rig` owns one `OwnedRing` and one `Consumer` for
//!    its whole life, so ring positions only grow from one `exec_cmds` to the next. If a drain
//!    saw another ring or lower positions, the second frame's scan would start over:
//!    `lookahead_restarts` 1 and `lookahead_draws` / `lookahead_known` counted again.
//! 2. **The window starts after the record being executed.** The peek's window starts at the
//!    consumer's own read cursor (`PeekRing::bounds`, private memory),
//!    which the consumer moves past a record when it takes it, before the executor runs it. If
//!    the window started at the executing draw's record, that draw would be its own candidate
//!    in a scan that starts over at its miss: `lookahead_draws` 2 instead of 0 in the second
//!    test (one for each of its draws). The first test's counts would not show it: the second
//!    draw with the first one's state is that candidate already.
//! 3. **The scan's seen set lives across drains.** A drain that starts with a scan continues at
//!    the last scan's cursor with the states it has seen (it starts over only when the executor
//!    passed the cursor or took a create an unresolved draw waited for). If every drain started a
//!    new window, the first test's second frame would look up its three states again:
//!    `lookahead_draws` 6 and `lookahead_known` 4.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::Stats;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, List};

const RT2: u32 = 20;
const RTV2: u32 = 21;
const PS2: u32 = 22;

static COLORS2: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV2,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 0.0, 1.0],
}];

/// The canned scene and a second, BGRA8 target, with the lookahead on or off.
fn rig(on: bool) -> Rig {
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_compile_lookahead(on);
    rig.exec.set_create_ahead(false);
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: RT2,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: RTV2,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(RT2),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn begin(colors: &'static [ColorAttachment; 1]) -> Cmd<'static> {
    Cmd::BeginPass {
        colors: List::Slice(colors),
        depth: DepthAttachment::default(),
    }
}

fn present(texture: u32) -> Cmd<'static> {
    Cmd::Present {
        texture,
        hwnd: HWND,
        sync_interval: 1,
        flags: 0,
    }
}

/// A pass's bindings and one draw with state `s` (`frame_cmds` between its BeginPass and EndPass).
fn draw_with(ps_cb: &[u8], s: PipelineState) -> Vec<Cmd<'_>> {
    let mut f = frame_cmds(ps_cb);
    f[1] = Cmd::SetState { state: s };
    f.truncate(7);
    f.remove(0);
    f
}

/// Two passes with three pipelines: triangles (two draws with one state) and points into the
/// RGBA8 target, triangles into the BGRA8 one.
fn two_passes(ps_cb: &[u8]) -> Vec<Cmd<'_>> {
    let points = PipelineState {
        topology: 1, // POINTLIST: another key (the point-size vertex variant)
        ..state()
    };
    let draw = || Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let mut f = vec![begin(&COLORS)];
    f.extend(draw_with(ps_cb, state()));
    // the first draw's state again: queued behind the miss, and the executor is building its key
    f.push(draw());
    f.push(Cmd::SetState { state: points });
    f.push(draw());
    f.push(Cmd::EndPass);
    f.push(begin(&COLORS2));
    f.extend(draw_with(ps_cb, state()));
    f.push(Cmd::EndPass);
    f.push(present(RT));
    f
}

/// The `lookahead:` line's own counters (not the ones that are live with the switch off).
fn counters(s: &Stats) -> [u64; 13] {
    [
        s.lookahead_failures,
        s.lookahead_scans,
        s.lookahead_records,
        s.lookahead_draws,
        s.lookahead_started,
        s.lookahead_ready,
        s.lookahead_waited,
        s.lookahead_taken_over,
        s.lookahead_wasted,
        s.lookahead_known,
        s.lookahead_unresolved,
        s.lookahead_unsupported,
        s.lookahead_restarts,
    ]
}

#[test]
fn the_pipelines_of_queued_draws_are_built_ahead_and_taken() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut off = rig(false);
    off.exec_cmds(&two_passes(&ps_cb));
    assert_eq!(off.take_errors(), vec![]);
    let s = off.stats();
    assert_eq!(
        (s.pipelines_built, s.pipe_exec_builds, s.compile_waits),
        (3, 3, 3),
        "off: every first use builds on the executor, as before"
    );
    assert_eq!(counters(&s), [0; 13], "off: no scan, no job");
    assert!(
        s.pipe_max_build_us > 0 && s.pipe_max_wait_us == 0,
        "the timing fields are live with it off: three builds on the executor, no wait for a worker"
    );

    let mut on = rig(true);
    on.exec_cmds(&two_passes(&ps_cb));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!(
        (s.lookahead_started, s.lookahead_draws, s.lookahead_known),
        (2, 3, 1),
        "a job for each of the two other states queued behind the first miss, none for that draw's \
         own state (the executor is building it)"
    );
    assert_eq!(s.pipe_exec_builds, 1, "only the first draw had no job");
    assert_eq!(
        s.lookahead_ready + s.lookahead_waited + s.lookahead_taken_over,
        2,
        "each taken by its draw, counted once"
    );
    assert_eq!(
        (
            s.lookahead_wasted,
            s.lookahead_failures,
            s.lookahead_unresolved,
            s.lookahead_unsupported,
            s.lookahead_restarts
        ),
        (0, 0, 0, 0, 0)
    );
    assert!(s.lookahead_scans >= 1 && s.lookahead_records >= 12);
    assert_eq!(
        on.frames[0].pixels, off.frames[0].pixels,
        "the pipelines built ahead draw the same image"
    );

    // the next frame: nothing misses; the drain starts with a scan (a miss in one of the last
    // drains) that continues at its cursor and has seen every queued state in this window
    let before = (
        s.lookahead_started,
        s.pipe_exec_builds,
        s.lookahead_draws,
        s.lookahead_known,
    );
    let scans = s.lookahead_scans;
    on.exec_cmds(&two_passes(&ps_cb));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert!(s.lookahead_scans > scans, "the drain started with a scan");
    assert_eq!(
        (
            s.lookahead_started,
            s.pipe_exec_builds,
            s.lookahead_draws,
            s.lookahead_known
        ),
        before,
        "no state is looked up twice in one window, and nothing is built"
    );
    assert_eq!(s.lookahead_restarts, 0);
    assert_eq!(on.frames[1].pixels, off.frames[0].pixels);
}

#[test]
fn a_draw_whose_shader_is_created_inside_the_window_is_drawn_as_before() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let ps2 = pixel_shader_with_cb_size(2);
    let frame = || {
        let mut f = vec![begin(&COLORS)];
        f.extend(draw_with(&ps_cb, state()));
        f.push(Cmd::EndPass);
        // created behind the first draw: the executor does not have it when that draw misses
        f.push(Cmd::CreateShader {
            id: PS2,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps2),
        });
        f.push(begin(&COLORS2));
        f.extend(draw_with(&ps_cb, PipelineState { ps: PS2, ..state() }));
        f.push(Cmd::EndPass);
        f.push(present(RT2));
        f
    };
    let mut off = rig(false);
    off.exec_cmds(&frame());
    assert_eq!(off.take_errors(), vec![]);

    let mut on = rig(true);
    on.exec_cmds(&frame());
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!(
        (
            s.lookahead_unresolved,
            s.lookahead_started,
            s.lookahead_draws
        ),
        (1, 0, 0),
        "an id the executor does not have is never looked up or built for"
    );
    assert_eq!(
        s.lookahead_restarts, 1,
        "the scan starts over once the executor has taken the create"
    );
    assert_eq!(
        (s.pipe_exec_builds, s.pipelines_built),
        (2, 2),
        "both draws build as with it off"
    );
    assert_eq!(on.frames[0].pixels, off.frames[0].pixels);
}

/// The rig with create-ahead (`VMMATE_CREATE_AHEAD`) on as well.
fn rig_ahead() -> Rig {
    let mut rig = rig(true);
    rig.exec.set_create_ahead(true);
    rig
}

/// A miss in the first pass, then for each shader: its create right before a pass that draws
/// with it (what FFXV's bursts look like: compile-lookahead.md "PLA2 plan", Diagnosis).
fn fresh_shaders<'a>(ps_cb: &'a [u8], shaders: &'a [(u32, Vec<u8>)]) -> Vec<Cmd<'a>> {
    let mut f = vec![begin(&COLORS)];
    f.extend(draw_with(ps_cb, state()));
    f.push(Cmd::EndPass);
    for (id, dxbc) in shaders {
        f.push(Cmd::CreateShader {
            id: *id,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(dxbc),
        });
        f.push(begin(&COLORS2));
        f.extend(draw_with(ps_cb, PipelineState { ps: *id, ..state() }));
        f.push(Cmd::EndPass);
    }
    f.push(present(RT2));
    f
}

#[test]
fn with_create_ahead_the_draws_behind_fresh_shaders_are_built_ahead() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let shaders: Vec<(u32, Vec<u8>)> = (0..4)
        .map(|i| (30 + i, pixel_shader_with_cb_size(2 + i)))
        .collect();
    let mut la = rig(true);
    la.exec_cmds(&fresh_shaders(&ps_cb, &shaders));
    assert_eq!(la.take_errors(), vec![]);
    let s = la.stats();
    assert_eq!(
        (
            s.lookahead_ahead_creates,
            s.lookahead_started,
            s.pipe_exec_builds
        ),
        (0, 0, 5),
        "lookahead alone: the shaders are created in order, every draw builds on the executor"
    );
    assert!(s.lookahead_unresolved >= 1);

    let mut on = rig_ahead();
    on.exec_cmds(&fresh_shaders(&ps_cb, &shaders));
    assert_eq!(
        on.take_errors(),
        vec![],
        "no create ran twice (no DuplicateId)"
    );
    // a draw takes a worker's pipeline as soon as it is published, before the worker counts it
    assert!(on.exec.wait_prewarm_idle(), "the workers finished");
    let s = on.stats();
    // a scan runs creates for about MAX_AHEAD_TIME after its first: with inline translation the
    // first scan may run only some of them, so the counts are bounds
    assert_eq!(s.lookahead_ahead_create_stops, 0);
    assert!(
        (1..=4).contains(&s.lookahead_ahead_creates),
        "creates ran ahead of the executor: {}",
        s.lookahead_ahead_creates
    );
    assert!(
        s.lookahead_started >= 1,
        "a draw behind a create was queued before the executor reached the create"
    );
    assert_eq!(
        s.pipe_exec_builds + s.lookahead_started,
        5,
        "every draw with a job takes it; the others build on the executor"
    );
    // pipelines_built counts the executor's own builds, prewarm_built the workers' (complete once
    // they are idle), lookahead_taken_over a job's pipeline a draw built itself in the job's slot
    // before any worker started it (counted in neither)
    assert_eq!(
        s.pipelines_built + s.prewarm_built + s.lookahead_taken_over,
        la.stats().pipelines_built,
        "every pipeline is built once, on the executor, on a worker or by a draw taking a job: {s:?}"
    );
    assert_eq!(
        on.frames[0].pixels, la.frames[0].pixels,
        "the shaders created ahead are the ones created in order"
    );
}

#[test]
fn create_ahead_stops_at_an_id_destroyed_in_the_window() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let ps2 = pixel_shader_with_cb_size(2);
    let ps3 = pixel_shader_with_cb_size(3);
    let setup = [Cmd::CreateShader {
        id: PS2,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&ps3),
    }];
    let frame = || {
        let mut f = vec![begin(&COLORS)];
        f.extend(draw_with(&ps_cb, state()));
        f.push(Cmd::EndPass);
        // the id is free now, but in order it is still the old shader until this destroy
        f.push(Cmd::Destroy { id: PS2 });
        f.push(Cmd::CreateShader {
            id: PS2,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps2),
        });
        f.push(begin(&COLORS2));
        f.extend(draw_with(&ps_cb, PipelineState { ps: PS2, ..state() }));
        f.push(Cmd::EndPass);
        f.push(present(RT2));
        f
    };
    let mut off = rig(false);
    off.exec_cmds(&setup);
    off.exec_cmds(&frame());
    assert_eq!(off.take_errors(), vec![]);
    let mut on = rig_ahead();
    on.exec_cmds(&setup);
    on.exec_cmds(&frame());
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!(
        (s.lookahead_ahead_creates, s.lookahead_ahead_create_stops),
        (0, 1),
        "the create of an id destroyed in the window stops create-ahead"
    );
    assert_eq!(on.frames[0].pixels, off.frames[0].pixels);
}

#[test]
fn a_create_of_a_live_id_or_one_that_fails_reports_the_in_order_error() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let ps2 = pixel_shader_with_cb_size(2);
    let frame = |id| {
        let mut f = vec![begin(&COLORS)];
        f.extend(draw_with(&ps_cb, state()));
        f.push(Cmd::EndPass);
        f.push(match id {
            // PS is live (the canned scene's): DuplicateId in order
            PS => Cmd::CreateShader {
                id,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps2),
            },
            // not DXBC: the create fails
            _ => Cmd::CreateShader {
                id,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&[0u8; 32]),
            },
        });
        f.push(present(RT));
        f
    };
    for (id, ran) in [(PS, 0), (PS2, 1)] {
        let mut off = rig(false);
        off.exec_cmds(&frame(id));
        let errors = off.take_errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        let mut on = rig_ahead();
        on.exec_cmds(&frame(id));
        assert_eq!(
            on.take_errors(),
            errors,
            "the same error, once, at the same record"
        );
        let s = on.stats();
        assert_eq!(
            (s.lookahead_ahead_creates, s.lookahead_ahead_create_stops),
            (ran, 1 - ran),
            "a live id stops create-ahead; a create that fails ran and reports in order"
        );
    }
}

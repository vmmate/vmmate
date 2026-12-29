//! Start-up pipelines (`VMMATE_STARTUP_PIPELINES=1`, docs/designs/startup-pipelines.md): a (VS, PS,
//! layout) triple created together is guessed with the last pass's output state and built on a
//! worker; a draw takes the guess only on an exact key match. Mac GPU tests.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, List};

/// A rig that saw one empty pass into the RGBA8 target before the app created its shaders and
/// layout (the triple), with start-up pipelines on or off.
fn rig(on: bool) -> Rig {
    let mut rig = Rig::new();
    rig.exec.set_startup_pipelines(on);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    let mut setup = setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM);
    // the render target and its view first, and a pass into it
    let rtv = setup.remove(5);
    let rt = setup.remove(4);
    rig.exec_cmds(&[
        rt,
        rtv,
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&setup);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn wait_built(rig: &Rig, n: u64) {
    let t = Instant::now();
    while rig.stats().prewarm_built < n && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rig.stats().prewarm_built >= n, "built on a worker in time");
}

fn frame_with(ps_cb: &[u8], s: PipelineState) -> Vec<Cmd<'_>> {
    let mut f = frame_cmds(ps_cb);
    f[1] = Cmd::SetState { state: s };
    f
}

#[test]
fn a_guess_is_built_on_a_worker_and_taken_by_the_first_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut off = rig(false);
    off.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(off.take_errors(), vec![]);
    let want = off.frames[0].px(8, 8);
    let s = off.stats();
    assert_eq!(
        (s.guesses, s.guess_taken, s.compile_waits),
        (0, 0, 1),
        "off: as before"
    );

    let mut on = rig(true);
    assert_eq!(on.stats().guesses, 1, "one triple, one guess");
    wait_built(&on, 1);
    on.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!(
        (
            s.guess_taken,
            s.prewarm_ready,
            s.compile_waits,
            s.guess_wasted
        ),
        (1, 1, 0, 0),
        "the draw found its pipeline ready"
    );
    assert_eq!(
        on.frames[0].px(8, 8),
        want,
        "the guessed pipeline draws the same pixels"
    );
}

#[test]
fn a_wrong_guess_is_never_taken() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let points = PipelineState {
        topology: 1, // POINTLIST: another key (the point-size vertex variant)
        ..state()
    };
    let mut on = rig(true);
    wait_built(&on, 1);
    on.exec_cmds(&frame_with(&ps_cb, points));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!(
        (s.guesses, s.guess_taken, s.prewarm_ready, s.compile_waits),
        (1, 0, 0, 1),
        "built for its own key"
    );
    assert_eq!(s.guess_wasted, 1, "built and taken by no draw");
    // the guessed key still serves its own draw
    on.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    assert_eq!((s.guess_taken, s.prewarm_ready, s.guess_wasted), (1, 1, 0));
}

#[test]
fn without_a_pass_the_triple_waits_for_the_first_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let ps_cb = floats(&[0.1, 0.2, 0.3, 0.0]);
    let mut on = Rig::new();
    on.exec.set_startup_pipelines(true);
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    on.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    assert_eq!(on.take_errors(), vec![]);
    assert_eq!(on.stats().guesses, 0, "no output state yet");
    on.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(on.take_errors(), vec![]);
    let s = on.stats();
    // the first draw built its own key, so the waiting triple's guess is a key with a pipeline
    assert_eq!((s.guesses, s.compile_waits), (0, 1));
}

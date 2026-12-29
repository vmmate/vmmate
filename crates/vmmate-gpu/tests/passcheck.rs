//! `VMMATE_GPU_PASSCHECK=1`: a shadow executor without the pass reductions runs the same
//! stream and every Present is compared (its own test binary: the variable is process-wide).
#![cfg(target_os = "macos")]
mod common;

use common::*;

#[test]
fn shadow_executor_agrees() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: set before any executor exists, in a test binary with this one test.
    unsafe { std::env::set_var("VMMATE_GPU_PASSCHECK", "1") };
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let ps_cb = floats(&[0.0; 4]);
    for _ in 0..3 {
        rig.exec_cmds(&frame_cmds(&ps_cb));
    }
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.exec.passcheck(), Some((3, 0)));
}

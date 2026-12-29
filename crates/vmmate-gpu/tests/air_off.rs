//! `VMMATE_AIR=0`, the kill switch: every compute shader builds from MSL as before the AIR
//! path existed. No translation is tried, the self-test never runs and no AIR counter moves.
//! The switch is read once per process, so this binary turns it off before any executor exists.
#![cfg(target_os = "macos")]
#[path = "air_rig/mod.rs"]
mod air_rig;
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use air_rig::*;

fn air_off() {
    static DONE: std::sync::Once = std::sync::Once::new();
    // SAFETY: before any executor of this binary exists (the test calls it right after taking
    // the GPU test lock; Once blocks any other caller until it returns).
    DONE.call_once(|| unsafe { std::env::set_var("VMMATE_AIR", "0") });
}

#[test]
fn kill_switch_builds_every_compute_shader_from_msl() {
    vmmate_gpulock::gpu_test_guard!();
    air_off();
    for case in air_cases().into_iter().chain([srv_case()]) {
        let (got, s) = run(&case);
        if let Some(want) = expected(case.name) {
            assert_eq!(got, want, "{}", case.name);
        }
        assert_eq!(
            (
                s.air_libs,
                s.air_fallbacks,
                s.air_load_failures,
                s.air_selftest
            ),
            (0, 0, 0, 0),
            "{}: nothing tried",
            case.name
        );
    }
    assert!(vmmate_gpu::air::fallback_reasons().is_empty());
}

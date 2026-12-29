//! `VMMATE_MATH_SAFE=1`, full IEEE float math (vmmate-metal math_safe, AirTarget::safe_math): the
//! MSL build compiles with MTLMathModeSafe and the AIR build emits the matching module, and both
//! still give the CPU's words, nan_inf included. air.rs covers the default (fast math with NaN
//! self-compares tested by their bits). The switch is read once per process, so this binary sets
//! it before any executor exists.
#![cfg(target_os = "macos")]
#[path = "air_rig/mod.rs"]
mod air_rig;
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use air_rig::*;
use vmmate_gpu::air::{self, TestMode};

fn math_safe() {
    static DONE: std::sync::Once = std::sync::Once::new();
    // SAFETY: before any executor of this binary exists (the test calls it right after taking
    // the GPU test lock; Once blocks any other caller until it returns).
    DONE.call_once(|| unsafe { std::env::set_var("VMMATE_MATH_SAFE", "1") });
}

#[test]
fn safe_math_air_and_msl_builds_give_the_cpus_words() {
    vmmate_gpulock::gpu_test_guard!();
    math_safe();
    assert!(vmmate_metal::math_safe());
    for case in air_cases() {
        air::set_test_mode(TestMode::Normal);
        let (got_air, s) = run(&case);
        air::set_test_mode(TestMode::Msl);
        let (got_msl, s2) = run(&case);
        air::set_test_mode(TestMode::Normal);
        assert_eq!(
            s2.air_libs, s.air_libs,
            "{}: the MSL arm built from MSL",
            case.name
        );
        assert_eq!(got_air, got_msl, "{}: AIR and MSL agree", case.name);
        if let Some(want) = expected(case.name) {
            assert_eq!(got_air, want, "{}: the CPU's words", case.name);
        }
    }
    assert!(
        air::fallback_reasons().is_empty(),
        "{:?}",
        air::fallback_reasons()
    );
}

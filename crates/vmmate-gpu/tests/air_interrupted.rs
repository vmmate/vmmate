//! An AIR build that sees Metal's compiler service interrupted (XPC_ERROR_CONNECTION_INTERRUPTED,
//! the service crashed on our library) turns AIR off for the process: that shader and every later
//! one build from MSL with the right words, nothing reaches the app, and no shader goes to the AIR
//! loader again. The latch is per process, so this binary has the one test that sets it.
#![cfg(target_os = "macos")]
#[path = "air_rig/mod.rs"]
mod air_rig;
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use air_rig::*;
use vmmate_gpu::air::{self, TestMode};

#[test]
fn a_compiler_service_interruption_turns_air_off_for_the_process() {
    vmmate_gpulock::gpu_test_guard!();
    let cases = air_cases();
    air::set_test_mode(TestMode::Interrupted);
    let (got, s) = run(&cases[0]);
    air::set_test_mode(TestMode::Normal);
    assert_eq!(Some(got), expected(cases[0].name), "the MSL build ran");
    assert_eq!((s.air_libs, s.air_load_failures), (0, 1));
    assert_eq!(s.air_selftest, 3, "the self-test passed, then AIR went off");
    for case in &cases[1..] {
        let (got, s) = run(case);
        if let Some(want) = expected(case.name) {
            assert_eq!(got, want, "{}", case.name);
        }
        assert_eq!((s.air_libs, s.air_load_failures), (0, 1), "{}", case.name);
    }
    let reasons = air::fallback_reasons();
    assert!(
        reasons.contains(&("load-interrupted".to_string(), 1)),
        "{reasons:?}"
    );
    assert!(
        reasons.contains(&("compiler-interrupted".to_string(), cases.len() as u64 - 1)),
        "{reasons:?}"
    );
}

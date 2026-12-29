//! A failed AIR self-test turns AIR off for the process: every compute shader then builds from
//! MSL, counted as a self-test fallback, with the right words. The self-test runs once per
//! process, so this binary fails it (`TestMode::FailSelftest`) before any AIR build.
#![cfg(target_os = "macos")]
#[path = "air_rig/mod.rs"]
mod air_rig;
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use air_rig::*;
use vmmate_gpu::air::{self, TestMode};

#[test]
fn a_failed_self_test_keeps_every_shader_on_msl() {
    vmmate_gpulock::gpu_test_guard!();
    air::set_test_mode(TestMode::FailSelftest);
    let cases = air_cases();
    for (n, case) in cases.iter().enumerate() {
        let (got, s) = run(case);
        assert_eq!(s.air_selftest, 2, "the self-test failed");
        assert_eq!(
            (s.air_libs, s.air_fallbacks),
            (0, n as u64 + 1),
            "{}",
            case.name
        );
        if let Some(want) = expected(case.name) {
            assert_eq!(got, want, "{}", case.name);
        }
    }
    air::set_test_mode(TestMode::Normal);
    let (_, s) = run(&cases[0]);
    assert_eq!(
        (s.air_libs, s.air_selftest),
        (0, 2),
        "off for the rest of the process"
    );
    assert_eq!(
        air::fallback_reasons(),
        vec![("selftest".to_string(), cases.len() as u64 + 1)]
    );
}

//! AIR compute shaders through the executor (BET-SHADER C2, `VMMATE_AIR` on, the default): each
//! shader the AIR front end emits is built from AIR (newLibraryWithData) and gives exactly the
//! words the MSL build of the same shader gives, and the CPU's; every failure falls back to MSL
//! per shader with the reason counted and nothing reported to the app: a library Metal refuses,
//! a translation whose MSL differs from the executor's, a shader the front end does not emit.
//! The AIR/MSL choice is per process (`vmmate_gpu::air::set_test_mode` is a process global), so
//! the arms run on fresh executors one after the other: every test holds the GPU test lock, and the
//! gate runs this binary with `--test-threads=1` as well. A compiler-service interruption latches
//! AIR off for the whole process, so its test lives in air_interrupted.rs.
#![cfg(target_os = "macos")]
#[path = "air_rig/mod.rs"]
mod air_rig;
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use air_rig::*;
use vmmate_gpu::air::{self, TestMode};

/// Puts the product's behaviour back when a test ends (or fails).
struct Mode;

impl Mode {
    fn set(m: TestMode) -> Mode {
        air::set_test_mode(m);
        Mode
    }
}

impl Drop for Mode {
    fn drop(&mut self) {
        air::set_test_mode(TestMode::Normal);
    }
}

fn reasons() -> Vec<(String, u64)> {
    air::fallback_reasons()
}

#[test]
fn air_and_msl_builds_give_identical_words() {
    vmmate_gpulock::gpu_test_guard!();
    for case in air_cases() {
        let (got_air, s) = {
            let _m = Mode::set(TestMode::Normal);
            let before = run_stats();
            let (w, s) = run(&case);
            assert_eq!(
                s.air_libs - before.air_libs,
                1,
                "{}: built from AIR (fallbacks {:?})",
                case.name,
                reasons()
            );
            assert_eq!(s.air_fallbacks, before.air_fallbacks, "{}", case.name);
            (w, s)
        };
        assert_eq!(s.air_selftest, 1, "the self-test passed");
        let (got_msl, s2) = {
            let _m = Mode::set(TestMode::Msl);
            run(&case)
        };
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
}

/// The process totals before a run (any executor reports them).
fn run_stats() -> vmmate_gpu::Stats {
    let _m = Mode::set(TestMode::Msl);
    run(&srv_case()).1
}

#[test]
fn a_refused_library_falls_back_to_msl() {
    vmmate_gpulock::gpu_test_guard!();
    let case = &air_cases()[0];
    let before = run_stats();
    let (got, s) = {
        let _m = Mode::set(TestMode::CorruptLibrary);
        run(case)
    };
    assert_eq!(s.air_load_failures - before.air_load_failures, 1);
    assert_eq!(s.air_libs, before.air_libs, "no AIR build");
    assert_eq!(Some(got), expected(case.name), "the MSL build ran");
    assert!(reasons().iter().any(|(r, _)| r == "load"));
}

#[test]
fn a_refused_function_falls_back_to_msl() {
    vmmate_gpulock::gpu_test_guard!();
    let case = &air_cases()[2];
    let before = run_stats();
    let (got, s) = {
        let _m = Mode::set(TestMode::WrongEntry);
        run(case)
    };
    assert_eq!(s.air_load_failures - before.air_load_failures, 1);
    assert_eq!(s.air_libs, before.air_libs, "no AIR build");
    assert_eq!(Some(got), expected(case.name), "the MSL build ran");
    assert_eq!(s.air_selftest, 1, "a refusal does not turn AIR off");
}

#[test]
fn a_bindings_mismatch_falls_back_to_msl() {
    vmmate_gpulock::gpu_test_guard!();
    let case = &air_cases()[1];
    let before = run_stats();
    let (got, s) = {
        let _m = Mode::set(TestMode::BindingsDiffer);
        run(case)
    };
    assert_eq!(s.air_fallbacks - before.air_fallbacks, 1);
    assert_eq!(s.air_libs, before.air_libs, "no AIR build");
    assert_eq!(Some(got), expected(case.name), "the MSL build ran");
    assert!(reasons().iter().any(|(r, _)| r == "bindings"));
}

#[test]
fn a_shader_the_front_end_does_not_emit_stays_on_msl() {
    vmmate_gpulock::gpu_test_guard!();
    let case = srv_case();
    let before = run_stats();
    let (got, s) = run(&case);
    assert_eq!(s.air_fallbacks - before.air_fallbacks, 1, "{:?}", reasons());
    assert_eq!(s.air_libs, before.air_libs, "no AIR build");
    assert_eq!(s.air_load_failures, before.air_load_failures);
    assert_eq!(Some(got), expected(case.name));
}

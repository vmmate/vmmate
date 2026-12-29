//! HWLD: `VMMATE_GPUCAPS_NO_HWLD=1` fails the self-test, so `msl_opt` drops
//! `MslOpt::HWLD` for the process and the translators keep their guarded forms.
#![cfg(target_os = "macos")]

use vmmate_dxbc::msl::MslOpt;
use vmmate_gpu::{Executor, selftest, shader};
use vmmate_metal::Device;

#[test]
fn a_failed_self_test_keeps_the_guarded_forms() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: the only test of this binary, before any thread reads the environment.
    unsafe { std::env::set_var("VMMATE_GPUCAPS_NO_HWLD", "1") };
    let dev = Device::system_default().expect("Metal device");
    let _exec = Executor::new(dev).expect("executor");
    assert_eq!(selftest::hwld_known(), Some(false));
    assert!(!shader::msl_opt().has(MslOpt::HWLD));
}

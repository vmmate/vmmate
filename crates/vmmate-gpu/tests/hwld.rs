//! HWLD: the executor's self-test passes on this GPU (D3D's out-of-range ld values and
//! ftou/ftoi conversions from the hardware), runs before any translation, and only then does
//! `msl_opt` keep `MslOpt::HWLD`.
#![cfg(target_os = "macos")]

use vmmate_dxbc::msl::MslOpt;
use vmmate_gpu::{Executor, selftest, shader};
use vmmate_metal::Device;

#[test]
fn the_executor_proves_hwld_before_any_shader() {
    vmmate_gpulock::gpu_test_guard!();
    assert_eq!(
        selftest::hwld_known(),
        None,
        "nothing ran the self-test yet"
    );
    assert!(
        !shader::msl_opt().has(MslOpt::HWLD),
        "before the self-test the guarded forms are used"
    );
    let dev = Device::system_default().expect("Metal device");
    let _exec = Executor::new(dev.clone()).expect("executor");
    assert_eq!(
        selftest::hwld_known(),
        Some(true),
        "self-test passes on this GPU"
    );
    assert!(shader::msl_opt().has(MslOpt::HWLD));
    assert!(selftest::hwld(&dev), "cached answer");
}

#![no_main]

#[allow(dead_code, reason = "each target uses part of the shared body source")]
mod body {
    include!("../../tests/fuzz_bodies/common.rs");
    include!("../../tests/fuzz_bodies/scm_svcctl.rs");
}

libfuzzer_sys::fuzz_target!(
    init: {
        // trace on, into a sink that drops it: the log formatting runs on fuzzed data too
        vmmate_svchost::log::init(Some("+mvsvchost"), |_| {});
    },
    |data: &[u8]| {
        body::run(data);
    }
);

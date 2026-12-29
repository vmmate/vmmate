#![no_main]
//! vmmate-d3d9's multisampling and depth-texture rules over hostile app arguments
//! (tests/msaa_fuzz/body.rs).

use libfuzzer_sys::fuzz_target;

mod body {
    include!("../../tests/msaa_fuzz/body.rs");
}

fuzz_target!(|data: &[u8]| body::run(data));

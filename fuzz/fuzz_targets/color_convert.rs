//! vmmate-media's colour conversion (the video processor's and colour converter's frames): the
//! direct row kernels against the generic path under arbitrary geometry.
#![no_main]

include!("../../crates/vmmate-media/tests/fuzz_bodies/color.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

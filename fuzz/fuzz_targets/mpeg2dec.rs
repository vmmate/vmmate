//! vmmate-media's built-in MPEG-2 video decoder (VMMATE_MEDIA_GAPS): an elementary stream cut
//! into access units and decoded; every picture must lie within its declared size.
#![no_main]

include!("../../crates/vmmate-media/tests/fuzz_bodies/mpeg2dec.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

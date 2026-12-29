//! vmmate-media's built-in VP8 decoder (VMMATE_MEDIA_GAPS): the input is a sequence of
//! frames, each prefixed by a 16-bit little-endian length; every picture must lie within its
//! declared size.
#![no_main]

include!("../../crates/vmmate-media/tests/fuzz_bodies/vp8dec.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

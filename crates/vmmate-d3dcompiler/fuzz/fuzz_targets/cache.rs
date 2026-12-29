#![no_main]
//! The compile cache's file check and its entry and manifest decoders over arbitrary bytes.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| vmmate_d3dcompiler::cache::fuzz::cache(data));

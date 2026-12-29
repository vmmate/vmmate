#![no_main]
//! Arbitrary bytes through the i686 faces' guest-input decoders (src/wow64face/mod.rs's
//! fuzz_one: stack frames, face classification, tail records, the sharing import scan). See ../Cargo.toml.

#[allow(dead_code, unexpected_cfgs)]
#[path = "../../src/wow64face/mod.rs"]
mod wow64face;

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| wow64face::fuzz_one(data));

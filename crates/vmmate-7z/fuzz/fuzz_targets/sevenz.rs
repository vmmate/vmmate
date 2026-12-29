#![no_main]
//! vmmate-7z on untrusted archives (body: ../tests/fuzz_bodies/sevenz.rs).

include!("../../tests/fuzz_bodies/sevenz.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

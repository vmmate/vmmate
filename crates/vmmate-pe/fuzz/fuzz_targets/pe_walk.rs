#![no_main]
//! vmmate-pe's table walkers and planner on untrusted bytes (body: ../tests/fuzz_bodies/pe_walk.rs).

include!("../../tests/fuzz_bodies/pe_walk.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

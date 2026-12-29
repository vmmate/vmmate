#![no_main]

include!("../../tests/fuzz_bodies/uianim_engine.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

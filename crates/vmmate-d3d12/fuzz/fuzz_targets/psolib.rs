#![no_main]

include!("../../tests/fuzz_bodies/psolib.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

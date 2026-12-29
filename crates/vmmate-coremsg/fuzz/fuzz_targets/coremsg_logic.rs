#![no_main]

include!("../../tests/fuzz_bodies/coremsg_logic.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

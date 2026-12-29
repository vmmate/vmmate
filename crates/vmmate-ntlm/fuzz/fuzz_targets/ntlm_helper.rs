#![no_main]

include!("../../tests/fuzz_bodies/ntlm_helper.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

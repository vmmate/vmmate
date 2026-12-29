#![no_main]

include!("../../tests/fuzz_bodies/ntlm_msg.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

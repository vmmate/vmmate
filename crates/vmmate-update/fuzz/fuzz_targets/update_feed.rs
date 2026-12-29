#![no_main]
//! vmmate-update's feed checks on untrusted bytes (body: ../tests/fuzz_bodies/update_feed.rs).

include!("../../tests/fuzz_bodies/update_feed.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

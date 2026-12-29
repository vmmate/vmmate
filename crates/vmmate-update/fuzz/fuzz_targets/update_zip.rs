#![no_main]
//! vmmate-update's strict zip extractor on untrusted bytes (body: ../tests/fuzz_bodies/update_zip.rs).

include!("../../tests/fuzz_bodies/update_zip.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

#![no_main]
//! vmmate-pe's resource readers and the controller's icon decoder on untrusted bytes (body:
//! ../tests/fuzz_bodies/pe_resource.rs). Default sanitizer: the decoder inflates through zlib's C
//! `uncompress`.

include!("../../tests/fuzz_bodies/pe_resource.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

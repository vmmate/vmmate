//! Encode-ahead oracle: arbitrary Cmd12 arenas executed with and without
//! workers must leave the same words, counters and groups (vmmate-gpu `d12n::fuzz`).
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| vmmate_gpu::fuzz_d12n_ahead(data));

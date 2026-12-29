#![no_main]
//! The Cmd12 reader (D3D12-native command lists) over arbitrary bytes: the first 4
//! bytes are the id limit, the rest one arena range. No input may panic, and every accepted
//! record must re-encode stably (vmmate_gpucmd::cmd12::fuzz_stream). Run with debug assertions:
//!   cargo +nightly fuzz run -a cmd12 -- -max_total_time=300

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    vmmate_gpucmd::cmd12::fuzz_stream(data);
});

//! The SM4/5 token decoder on a bare program chunk (SHDR/SHEX payload).
//! Body shared with vmmate-dxbc's i686 driver (tests/fuzz32.rs).
#![no_main]

include!("../../crates/vmmate-dxbc/tests/fuzz_bodies/dxbc_decode.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

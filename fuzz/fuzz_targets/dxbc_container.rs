//! DXBC container, signatures, program header and SM4/5 instruction decoding.
//! Body shared with vmmate-dxbc's i686 driver (tests/fuzz32.rs).
#![no_main]

use vmmate_shader_fuzz::fix_dxbc;

include!("../../crates/vmmate-dxbc/tests/fuzz_bodies/dxbc_container.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

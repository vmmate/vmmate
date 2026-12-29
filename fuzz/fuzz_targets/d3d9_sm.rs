//! D3D9 SM1-3 token streams: measure, parse, translate (both stages), then the DXBC
//! translator on the result. Input: 16 bytes of variant entropy, then the tokens.
//! Body shared with vmmate-d3d9's i686 driver (tests/fuzz32.rs).
#![no_main]

use vmmate_shader_fuzz::{d3d9_run, tokens};

include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/d3d9_sm.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

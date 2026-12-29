//! D3D9 FVF codes and D3DVERTEXELEMENT9 declarations, input layouts and draw counts.
//! Body shared with vmmate-d3d9's i686 driver (tests/fuzz32.rs).
#![no_main]

include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/d3d9_vdecl.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

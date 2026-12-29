//! DirectDraw surface descriptions, pixel conversion and blit clipping; D3D9/D3D8 texture layout sizes.
//! Body shared with vmmate-d3d9's i686 driver (tests/fuzz32.rs).
#![no_main]

include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/ddraw_surface.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

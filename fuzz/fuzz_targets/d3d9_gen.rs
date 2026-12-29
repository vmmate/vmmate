//! Structured D3D9 shaders through measure, parse and translate (see the body).
//! Body shared with vmmate-d3d9's i686 driver (tests/fuzz32.rs).
#![no_main]

use vmmate_shader_fuzz::d3d9_run;

include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/d3d9_gen.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

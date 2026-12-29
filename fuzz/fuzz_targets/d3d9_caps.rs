//! VMMATE_D3D9_CAPS's parsed inputs: packed vertex elements, the unpack prologue, ATI locks
//! (see the body). Body shared with vmmate-d3d9's i686 driver (tests/fuzz32_caps.rs).
#![no_main]

include!("../../crates/vmmate-d3d9/tests/fuzz_bodies/d3d9_caps.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

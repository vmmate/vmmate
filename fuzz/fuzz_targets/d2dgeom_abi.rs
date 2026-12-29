//! vmmate-d2dgeom's C ABI (what Wine's d2d1 calls from vmmate_d3d.dll): CombineWithGeometry /
//! Outline and Widen on figures decoded from the input. The ABI has unsafe pointer code: run
//! with AddressSanitizer (the default `-s address`).
//! Body shared with vmmate-d2dgeom's i686 driver (tests/fuzz32.rs).
#![no_main]

include!("../../crates/vmmate-d2dgeom/tests/fuzz_bodies/d2dgeom_abi.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

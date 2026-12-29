//! Serialized root signatures.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = vmmate_dxil::rootsig::parse_rts0(data);
});

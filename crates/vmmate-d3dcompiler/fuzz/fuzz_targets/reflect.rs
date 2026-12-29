#![no_main]
//! D3DReflect's parser over arbitrary containers (the checksum is not checked by the parser).

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = vmmate_d3dcompiler::reflect::parse(data);
});

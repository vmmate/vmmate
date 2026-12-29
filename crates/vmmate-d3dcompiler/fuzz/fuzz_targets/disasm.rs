#![no_main]
//! D3DDisassemble's SM4/5 formatter over arbitrary containers.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| vmmate_d3dcompiler::cache::fuzz::disasm(data));

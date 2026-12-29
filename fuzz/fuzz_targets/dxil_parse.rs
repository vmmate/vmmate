//! DXIL container, LLVM bitstream, IR module and metadata (no translation).
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_dxil::container::{Container, parse_program};

fuzz_target!(|data: &[u8]| {
    let mut b = data.to_vec();
    // D3D12 accepts an all-zero digest: zero it so mutations get past the checksum
    if b.len() >= 20 && &b[0..4] == b"DXBC" {
        b[4..20].fill(0);
        if b.len() >= 28 {
            let len = b.len() as u32;
            b[24..28].copy_from_slice(&len.to_le_bytes());
        }
    }
    if let Ok(c) = Container::parse(&b) {
        if let Some(rs) = c.root_signature() {
            let _ = vmmate_dxil::rootsig::parse_rts0(rs);
        }
        let _ = c.feature_flags();
    }
    if let Ok(s) = vmmate_dxil::parse(&b) {
        let _ = vmmate_dxil::rootsig::synthesize(&s.info);
    }
    // the bare program part and bitcode as well
    let _ = parse_program(data);
    let _ = vmmate_dxil::bitstream::parse(data);
});

//! DXIL -> MSL: parse and translate, with the slot binding model or a root signature
//! layout (the container's own RTS0, or one synthesized from the shader).
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_dxil::msl::{Binding, Options};

fuzz_target!(|data: &[u8]| {
    let mut b = data.to_vec();
    if b.len() < 32 || &b[0..4] != b"DXBC" {
        return;
    }
    // the digest's first byte picks the binding model; then zero it (D3D12 accepts that)
    let pick = b[4];
    b[4..20].fill(0);
    let len = b.len() as u32;
    b[24..28].copy_from_slice(&len.to_le_bytes());
    let Ok(shader) = vmmate_dxil::parse(&b) else {
        return;
    };
    let binding = match pick % 3 {
        0 => Binding::Slots,
        1 => {
            let rs = vmmate_dxil::container::Container::parse(&b)
                .ok()
                .and_then(|c| c.root_signature())
                .and_then(|r| vmmate_dxil::rootsig::parse_rts0(r).ok());
            Binding::Root(rs.unwrap_or_else(|| vmmate_dxil::rootsig::synthesize(&shader.info)))
        }
        _ => Binding::Root(vmmate_dxil::rootsig::synthesize(&shader.info)),
    };
    // the digest's top bit: ROVs in raster order group 0 (VMMATE_D3D12_RASTER)
    vmmate_dxil::msl::set_raster_order(pick & 0x80 != 0);
    let opts = Options {
        binding,
        ..Default::default()
    };
    let _ = vmmate_dxil::msl::translate_shader(&shader, &opts);
});

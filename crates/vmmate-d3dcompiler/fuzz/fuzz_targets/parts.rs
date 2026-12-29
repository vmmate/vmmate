#![no_main]
//! D3DGetBlobPart / D3DStripShader / D3DSetBlobPart over arbitrary containers.

use libfuzzer_sys::fuzz_target;
use vmmate_d3dcompiler::parts;

fuzz_target!(|data: &[u8]| {
    let Some((&sel, data)) = data.split_first() else { return };
    let part = u32::from(sel & 0x0f);
    let flags = u32::from(sel >> 4);
    for ver in [43, 47] {
        let _ = parts::get_part(ver, Some(data), part, flags);
        let _ = parts::strip(ver, Some(data), flags);
        let _ = parts::set_part(ver, Some(data), part, flags, Some(&data[..data.len() / 2]));
    }
});

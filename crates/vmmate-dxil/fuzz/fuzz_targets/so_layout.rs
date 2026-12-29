//! Stream-output translation (vmmate-dxil gs.rs translate_so_mesh / translate_so_passthrough over the
//! shared vmmate-dxbc SO code) with the layout numbers mutated too: declaration entries, strides (full
//! u32, as a guest-written ring can carry them), topology, origin mode and rasterization.
//! Input: [flags][n][n x (register, lane, count, slot)][4 x u32 strides][DXIL container].
//! Seeds: the DXC probes of tests/so (the GS ones draw with so-vs_main).
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_dxbc::msl::gs::{InputTopology, SoLayout};
use vmmate_dxil::container::ShaderKind;

static VS: &[u8] = include_bytes!("../../tests/so/so-vs_main.cso");

fuzz_target!(|data: &[u8]| {
    let (Some(&flags), Some(&n)) = (data.first(), data.get(1)) else {
        return;
    };
    let n = usize::from(n % 9);
    let Some(ents) = data.get(2..2 + 4 * n) else {
        return;
    };
    let Some(st) = data.get(2 + 4 * n..2 + 4 * n + 16) else {
        return;
    };
    let code = &data[2 + 4 * n + 16..];
    let entries: Vec<(u8, u8, u8, u8)> = ents.chunks(4).map(|c| (c[0], c[1], c[2], c[3])).collect();
    let strides = [0, 1, 2, 3].map(|i| u32::from_le_bytes([st[4 * i], st[4 * i + 1], st[4 * i + 2], st[4 * i + 3]]));
    let Ok(layout) = SoLayout::new(&entries, strides, flags & 1 != 0) else {
        return;
    };
    let topo = InputTopology::from_d3d(u32::from(flags >> 4)).unwrap_or(InputTopology::TriangleList);
    let origin = flags & 2 != 0;
    let opts = vmmate_dxil::Options::default();
    let Ok(sh) = vmmate_dxil::parse(code) else {
        return;
    };
    match sh.kind {
        ShaderKind::Vertex => {
            let _ = vmmate_dxil::msl::gs::translate_so_passthrough(&sh, &opts, topo, &layout, origin);
        }
        ShaderKind::Geometry => {
            let vs = vmmate_dxil::parse(VS).expect("probe vertex shader");
            let _ = vmmate_dxil::msl::gs::translate_so_mesh(&sh, &vs, &opts, topo, &layout, origin);
        }
        _ => {}
    }
});

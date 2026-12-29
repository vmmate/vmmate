//! DXBC -> MSL: the translator with options chosen from the input, and the geometry
//! shader paths (declarations, mesh-pipeline emulation, the vertex object function) and
//! hull / domain shader descriptions.
#![no_main]

use libfuzzer_sys::fuzz_target;
use vmmate_dxbc::msl::{self, gs};

fuzz_target!(|data: &[u8]| {
    let mut b = data.to_vec();
    // the old checksum bytes choose the options (they are overwritten by the fix-up)
    let e = vmmate_shader_fuzz::fix_dxbc(&mut b);
    if vmmate_dxbc::Container::parse(&b).is_err() {
        return;
    }
    let _ = msl::translate_with(&b, vmmate_shader_fuzz::dxbc_options(&e));
    // hull / domain shaders as CreateShader describes them (isolines: VMMATE_DXBC_NEXT)
    let _ = msl::tess::describe_with(&b, e[15] & 2 != 0);
    if e[15] & 1 == 0 {
        return;
    }
    let _ = gs::fixed_primitives(&b);
    if gs::gs_info(&b).is_ok() {
        let _ = gs::describe(&b);
        let topo = gs::InputTopology::from_d3d(u32::from(e[14] % 13))
            .unwrap_or(gs::InputTopology::TriangleList);
        let _ = gs::translate_gs_mesh(&b, &b, topo);
    }
});

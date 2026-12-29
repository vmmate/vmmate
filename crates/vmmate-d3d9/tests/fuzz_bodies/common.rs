// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// Helpers of the D3D9 fuzz entry points, shared by fuzz/src/lib.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver).
use vmmate_d3d9::abi::{Fog, PsVariant, SamplerDim, Semantic, VsVariant};
use vmmate_d3d9::sm;

/// D3D9 translation variants from entropy bytes (missing bytes read 0).
pub fn d3d9_variants(e: &[u8]) -> (VsVariant, PsVariant) {
    let at = |i: usize| e.get(i).copied().unwrap_or(0);
    let dims = [
        SamplerDim::None,
        SamplerDim::Tex2D,
        SamplerDim::Cube,
        SamplerDim::Volume,
    ];
    let mut ps = PsVariant {
        alpha_test: at(0) % 10,
        fog: [Fog::None, Fog::Vertex, Fog::Linear, Fog::Exp, Fog::Exp2][usize::from(at(1) % 5)],
        flat: at(1) & 0x10 != 0,
        point_sprite: at(1) & 0x20 != 0,
        fog_w: at(1) & 0x40 != 0,
        fog_z: at(1) & 0x80 != 0,
        projected: at(2),
        shadow: at(3),
        fill: u32::from_le_bytes([at(4), at(5), at(6), at(7)]),
        ..Default::default()
    };
    for (i, d) in ps.sampler_dims.iter_mut().enumerate() {
        *d = dims[usize::from((at(8 + i / 4) >> (i % 4 * 2)) & 3)];
    }
    let vs = VsVariant {
        extra_outputs: (0..at(10) % 32)
            .map(|i| Semantic::new(at(11 + usize::from(i)) & 15, at(11 + usize::from(i)) >> 4))
            .collect(),
        clip_planes: at(2) % 7,
        uint_inputs: u16::from_le_bytes([at(4), at(5)]),
        sint_inputs: u16::from_le_bytes([at(6), at(7)]),
    };
    (vs, ps)
}

/// Measure, parse and translate a D3D9 token stream (both stages' entry points and the
/// device's measuring of a pointer with no length), then check what translates: the D3D9
/// translator's output must always be a well-formed DXBC container. The 64-bit build also
/// hands it to the DXBC -> MSL translator, which runs only in the (64-bit) executor; the i686
/// build (vmmate_d3d.dll in syswow64) stops at the container check.
pub fn d3d9_run(t: &[u32], variant_entropy: &[u8]) {
    let max = t.len();
    if let Some(m) = sm::measure(
        |i| {
            assert!(i < max, "measure read token {i} with max {max}");
            t[i]
        },
        max,
    ) {
        assert!(m <= max);
    }
    let Ok(p) = sm::parse(t) else { return };
    let _ = p.info();
    let (vv, pv) = d3d9_variants(variant_entropy);
    let r = if p.is_vertex() {
        let _ = sm::translate_ps(&p, &pv);
        sm::translate_vs(&p, &vv)
    } else {
        let _ = sm::translate_vs(&p, &vv);
        sm::translate_ps(&p, &pv)
    };
    if let Ok((bytes, _)) = r {
        if let Err(e) = vmmate_dxbc::Container::parse(&bytes) {
            panic!("the D3D9 translator wrote a bad container: {e}");
        }
        #[cfg(target_pointer_width = "64")]
        let _ = vmmate_dxbc::msl::translate(&bytes);
    }
}

/// Byte slice -> little-endian u32 tokens (a trailing partial token is dropped).
pub fn tokens(b: &[u8]) -> Vec<u32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

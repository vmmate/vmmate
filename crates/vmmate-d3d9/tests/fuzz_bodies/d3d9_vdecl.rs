// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d3d9_vdecl fuzz entry point, shared by fuzz_targets/d3d9_vdecl.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver). D3D9 vertex input descriptions: an FVF code
// (SetFVF, D3D7's FVF vertex parts, strides) and a D3DVERTEXELEMENT9 array read as
// CreateVertexDeclaration reads a pointer with no length, then GetFVF's conversion back, the
// fixed-function inputs and the input layout against shader inputs taken from the input, and the
// draw-call vertex counts and fan conversion. Input: FVF (4 bytes), primitive type and count
// (1 + 2 bytes), shader input count and semantics (1 + 2 per input), then 8-byte elements.
use vmmate_d3d9::abi::Semantic;
use vmmate_d3d9::{ddraw, fvf};

pub fn run(data: &[u8]) {
    let at = |i: usize| data.get(i).copied().unwrap_or(0);
    let code = u32::from_le_bytes([at(0), at(1), at(2), at(3)]);
    {
        let d = fvf::from_fvf(code);
        let stride = fvf::fvf_stride(code);
        assert!(stride >= d.iter().map(|e| fvf::type_size(e.ty)).sum::<u32>());
        let mut end = 0;
        for e in &d {
            assert!(u32::from(e.offset) >= end, "FVF elements overlap");
            end = u32::from(e.offset) + fvf::type_size(e.ty);
            assert!(end <= stride, "FVF element past stride {stride}");
        }
        // FV-4 answers the code back, except that the 0x2000 bit's FOG element counts as a
        // texture set (FV-4 item 5)
        let back = fvf::to_fvf(&d);
        if back != 0 && code & fvf::d3dfvf::RESERVED2_LOW == 0 {
            assert_eq!(fvf::from_fvf(back), d);
        }
        // D3D7's parts, when the code has a D3D7 layout, lie inside the vertex
        if let Some((pos, diffuse, specular, tex, tex_bytes)) = ddraw::fvf_parts7(code) {
            assert!(pos <= stride && tex.saturating_add(tex_bytes) <= stride);
            for o in [diffuse, specular].into_iter().flatten() {
                assert!(o + 4 <= stride, "FVF colour at {o} past stride {stride}");
            }
        }
    }

    let (pt, count) = (u32::from(at(4)), u32::from(u16::from_le_bytes([at(5), at(6)])));
    let _ = fvf::vertex_count(pt, count);
    let _ = fvf::topology(pt);
    let nv = count.min(1024);
    let mut list = Vec::new();
    fvf::fan_to_list(|i| i, nv, &mut list);
    assert_eq!(list.len(), nv as usize * 3);

    let ninputs = usize::from(at(7) % 20);
    let inputs: Vec<(Semantic, u32)> = (0..ninputs)
        .map(|i| (Semantic::new(at(8 + 2 * i), at(9 + 2 * i)), i as u32))
        .collect();
    let rest = data.get(8 + 2 * ninputs..).unwrap_or(&[]);
    let n = rest.len() / 8;
    let Ok(decl) = fvf::parse_decl(
        |i| {
            assert!(i < n, "parse_decl read element {i} of {n}");
            rest[i * 8..i * 8 + 8].try_into().unwrap()
        },
        n,
    ) else {
        return;
    };
    for e in &decl {
        assert_eq!(fvf::VertexElement::from_bytes(e.to_bytes()), *e);
    }
    // FV-4 answers a code whose own declaration answers it again, except FV-2a's XYZB2 |
    // LASTBETA_D3DCOLOR, whose declaration has a D3DCOLOR weight
    let back = fvf::to_fvf(&decl);
    if back != 0 {
        let exception = back & fvf::d3dfvf::POSITION_MASK == fvf::d3dfvf::XYZB2
            && back & fvf::d3dfvf::LASTBETA_D3DCOLOR != 0;
        assert!(exception || fvf::to_fvf(&fvf::from_fvf(back)) == back, "{back:#x}");
    }
    let ff = fvf::ff_inputs(&decl);
    let _ = fvf::input_layout(&decl, &ff);
    if let Ok((layout, _)) = fvf::input_layout(&decl, &inputs) {
        assert_eq!(layout.len(), inputs.len());
    }
}

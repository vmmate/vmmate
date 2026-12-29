// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d3d9_caps fuzz entry point (VMMATE_D3D9_CAPS), shared by
// fuzz_targets/d3d9_caps.rs (libFuzzer) and tests/fuzz32_caps.rs (the wine-hosted i686 driver).
// The parsed-input paths the caps open: a D3DVERTEXELEMENT9 array with UDEC3/DEC3N elements
// (parse_decl, the packed refusal, the input layout, the fixed-function inputs), a vertex
// shader translated with packed-input masks taken from the input (the unpack prologue) and then
// to MSL, and LockRect/LockBox boxes on ATI1N/ATI2N levels (their one-byte-per-texel pitch).
// Input: flags (1), packed masks (2 + 2), level width and height (2 + 2), box (6 x 2, signed),
// then 8-byte elements; with flag bit 1, shader tokens follow the 0xff-stream end element.
use vmmate_d3d9::abi::{PackedInputs, Semantic, VsVariant};
use vmmate_d3d9::format::{self, d3dfmt};
use vmmate_d3d9::resource::{self, Kind, LockLevel, pool};
use vmmate_d3d9::{ff, fvf, sm};

const SHADER: [u32; 41] = [
    0xfffe0300, 0x200001f, 0x80000000, 0x900f0000, 0x200001f, 0x80000003, 0x900f0001, 0x200001f,
    0x80000005, 0x900f0002, 0x200001f, 0x80000001, 0x900f0003, 0x200001f, 0x80000000, 0xe00f0000,
    0x200001f, 0x80000005, 0xe00f0001, 0x200001f, 0x80010005, 0xe00f0002, 0x3000002, 0x800f0000,
    0x90e40000, 0x90e40001, 0x4000004, 0x800f0000, 0x90e40003, 0xa0e40000, 0x80e40000, 0x2000001,
    0xe00f0000, 0x80e40000, 0x2000001, 0xe00f0001, 0x90e40002, 0x2000001, 0xe00f0002, 0x90e40001,
    0xffff,
];

pub fn run(data: &[u8]) {
    let at = |i: usize| data.get(i).copied().unwrap_or(0);
    let u16_at = |i: usize| u16::from_le_bytes([at(i), at(i + 1)]);
    let flags = at(0);
    let caps = flags & 1 != 0;
    let packed = PackedInputs {
        udec3: u16_at(1),
        dec3n: u16_at(3),
    };
    let (w, h) = (u32::from(u16_at(5)), u32::from(u16_at(7)));
    let bx: [i32; 6] = std::array::from_fn(|k| i32::from(u16_at(9 + 2 * k) as i16));
    const HEAD: usize = 21;
    let elems = data.get(HEAD..).unwrap_or(&[]);
    let read = |i: usize| -> [u8; 8] {
        std::array::from_fn(|k| elems.get(i * 8 + k).copied().unwrap_or(0xff))
    };
    let decl = fvf::parse_decl(read, 64).unwrap_or_default();

    // the vertex declaration with the shader's inputs: v0..v3 at the corpus shader's semantics
    let inputs = [
        (Semantic::new(0, 0), 0u32),
        (Semantic::new(3, 0), 1),
        (Semantic::new(5, 0), 2),
        (Semantic::new(1, 0), 3),
    ];
    let mut masks = PackedInputs::default();
    for e in &decl {
        let refused = fvf::refused_packed(e, caps, flags & 4 != 0);
        assert!(!refused || fvf::packed_kind(e.ty).is_some());
        if let Some((_, reg)) = inputs.iter().find(|(s, _)| *s == e.semantic())
            && caps
            && let Some(signed) = fvf::packed_kind(e.ty)
        {
            if signed {
                masks.dec3n |= 1 << reg;
            } else {
                masks.udec3 |= 1 << reg;
            }
        }
    }
    if let Ok((layout, _)) = fvf::input_layout(&decl, &inputs) {
        for l in &layout {
            assert!(l.format != 0);
        }
    }
    let n = |e: &fvf::VertexElement| match e.ty {
        fvf::decltype::FLOAT1 => 1,
        fvf::decltype::FLOAT2 => 2,
        fvf::decltype::FLOAT3 | fvf::decltype::UDEC3 | fvf::decltype::DEC3N => 3,
        _ => 4,
    };
    let vi = ff::VertexInputs::from_decl(
        &decl
            .iter()
            .map(|e| (e.semantic(), n(e)))
            .collect::<Vec<_>>(),
    );
    assert!(vi.blend_weights <= 4);

    // the unpack prologue on the corpus shader or the input's tokens, with input masks
    let tokens: Vec<u32> = if flags & 2 != 0 {
        let end = elems.chunks(8).position(|c| c.first() == Some(&0xff));
        let rest = end.map_or(&[][..], |i| elems.get((i + 1) * 8..).unwrap_or(&[]));
        rest.chunks(4)
            .map(|c| u32::from_le_bytes(std::array::from_fn(|k| c.get(k).copied().unwrap_or(0))))
            .collect()
    } else {
        SHADER.to_vec()
    };
    for p in [packed, masks] {
        if let Ok(prog) = sm::parse(&tokens)
            && let Ok((dxbc, _)) = sm::translate_vs_packed(&prog, &VsVariant::default(), p)
        {
            let msl = vmmate_dxbc::msl::translate(&dxbc);
            assert!(flags & 2 != 0 || msl.is_ok(), "the corpus shader translates to MSL");
        }
    }

    // LockRect/LockBox on ATI levels: the reported pitch is the width, offsets stay inside the
    // level's bytes
    for f in [d3dfmt::ATI1, d3dfmt::ATI2] {
        let Some(fmt) = format::info_ext(f, format::Ext::ati(true)) else {
            panic!("ATI formats exist with the caps");
        };
        assert!(format::info_ext(f, format::Ext::ati(false)).is_none_or(|o| o.cpu_only && !o.broken_pitch()));
        // the face creates nothing past 16384 (d3d9/core.rs, MaxTextureWidth/Height)
        let (w, h) = (w.clamp(1, 16384), h.clamp(1, 16384));
        let pitch = fmt.lock_pitch(w);
        let bytes = fmt.level_bytes(w, h);
        assert!(bytes >= pitch as usize * h as usize);
        let l = LockLevel {
            kind: Kind::Texture,
            pool: pool::MANAGED,
            fmt: &fmt,
            width: w,
            height: h,
            depth: 1,
            row_pitch: pitch,
            slice_pitch: pitch.saturating_mul(h),
        };
        let b = if flags & 8 != 0 {
            Some([bx[0], bx[1], 0, bx[3], bx[4], 1])
        } else {
            Some(bx)
        };
        // a box outside the level is accepted with its own offset outside (as on Windows, and
        // as for every other format): only a box inside the level is checked
        let inside = b.is_some_and(|[l0, t0, f0, r0, b0, k0]| {
            0 <= l0 && l0 < r0 && r0 as u32 <= w && 0 <= t0 && t0 < b0 && b0 as u32 <= h
                && 0 <= f0 && f0 < k0 && k0 <= 1
        });
        if let Ok(k) = resource::check_lock(&l, b)
            && inside
        {
            assert!(k.offset >= 0 && (k.offset as u64) < bytes as u64, "{k:?} past {bytes}");
        }
    }
}

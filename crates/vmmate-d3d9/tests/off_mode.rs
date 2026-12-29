//! Off mode is unchanged (VMMATE_D3D9_CAPS unset, docs/designs/d3d9-caps.md): the
//! fixed-function vertex shaders and constants, and translated vertex shaders, hash to the
//! values main gave before C9 (captured at 98a61945 with this file): no blending without
//! `Transforms::blend`, no unpack prologue without packed inputs.

#[cfg(target_os = "macos")]
mod common;
mod sm_common;

#[path = "ff_random.rs"]
mod random;

use random::*;
use vmmate_d3d9::abi::{SamplerDim, Semantic, VsVariant, ff_vs};
use vmmate_d3d9::ff::d3d::rs;
use vmmate_d3d9::ff::*;
use vmmate_d3d9::sm;

fn fnv(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h = (*h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
    }
}

/// Regenerated for the rewritten texture transform (docs/specs/d3d9-tables.md section C, the
/// decision of 11 Nov 2026): the old value
/// pinned the removed `texture_matrix`'s internal layout. Regenerated again for TT-12b (section
/// C.2, 12 Nov 2026: counts 0 and 1 apply no matrix and leave w 0), which changes only the
/// texture-matrix registers: [`FF_GOLDEN_NO_TEXTURE_MATRICES`] is unchanged. Regenerated for
/// section K (docs/specs/d3d9-tables.md K-16, K-17, 12 Nov 2026): the vertex shader's
/// pre-transformed branch was re-implemented from those rules, which changes the code of the
/// keys with an XYZRHW position. Off mode has no blending, indexing or tweening (K-11), so the
/// K.2 rules leave these keys and constants alone. Regenerated for section M (docs/specs/d3d9-tables.md
/// FG-1 to FG-9, 12 Nov 2026): the vertex fog, FOG0's clip z and w and the fog registers were
/// re-implemented from those rules, which changes the code of every key and the fog constants.
/// Regenerated for the run 9 corrections (FG-3a vertex fog, K-10e's untransformed normal).
/// Regenerated for the run 11 correction of FG-9: the keys with a vertex fog formula no longer
/// write the factor to COLOR1's alpha; the constants are unchanged. Regenerated from
/// the output after K-16 and K-4a (LIC-K3, 13 Nov 2026, our decision):
/// the value pinned the removed rhw-0 code of the pre-transformed branch.
const FF_GOLDEN: u64 = 0xaaad_7062_c50c_758f;
/// [`FF_GOLDEN`] without the texture-matrix registers (`ff_vs::TEXTURE_MATRICES` and the 31
/// after it: 4 per stage, all 8 stages, every component), the same for main's code before the
/// rewritten base: the rest of the fixed-function constants are unchanged (until section M,
/// see [`FF_GOLDEN`]).
const FF_GOLDEN_NO_TEXTURE_MATRICES: u64 = 0x0b2c_6285_29b5_ff66;
/// Regenerated for section M (FG-6d, FG-6e, FG-9, FG-7b: vs_1/2 shaders write oD1 and oFog
/// through temps and FOG0's clip z and w at the end), and for the run 9 corrections (FG-9: v1 is
/// oD1 as written; FG-6d and FG-6e: f = 1 without a fog write). Regenerated for the run 11
/// corrections (FG-6d and FG-6e: f = 0 without a fog output or an oD1 write; FG-6e: an oD1
/// write under a mask without .w). Regenerated for the finite rcp, rsq, log and logp of zero
/// (Microsoft's shader reference: +-FLT_MAX): of the 1200 programs only the two with a `log` change.
const SM_GOLDEN: u64 = 0xa70e_b5bc_cc20_8079;

#[test]
fn fixed_function_shaders_are_unchanged() {
    let tm = ff_vs::TEXTURE_MATRICES as usize..ff_vs::TEXTURE_MATRICES as usize + 8 * 4;
    let mut g = Rng(0x0c9b_0ff0_0000_0001);
    let dims = [SamplerDim::None, SamplerDim::Tex2D, SamplerDim::Cube];
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut masked = h;
    for _ in 0..1500 {
        let mut s = random_state(&mut g, &dims);
        s.rs[rs::VERTEXBLEND] = g.below(5);
        s.vertex.blend_weights = g.below(5) as u8;
        let i = s.inputs();
        let code = vs(&vs_key(&i));
        fnv(&mut h, &code);
        fnv(&mut masked, &code);
        for (r, reg) in vs_constants(&i).iter().enumerate() {
            for c in reg {
                fnv(&mut h, &c.to_bits().to_le_bytes());
                if !tm.contains(&r) {
                    fnv(&mut masked, &c.to_bits().to_le_bytes());
                }
            }
        }
    }
    println!("ff golden {h:#x}, without registers {tm:?}: {masked:#x}");
    assert_eq!(h, FF_GOLDEN);
    assert_eq!(masked, FF_GOLDEN_NO_TEXTURE_MATRICES);
}

#[test]
fn translated_vertex_shaders_are_unchanged() {
    let corpus = [
        "vs_1_1; dcl_position v0; dcl_color v1; dcl_normal v2; m4x4 oPos, v0, c0; mov a0.x, c8.x
         mov oD0, c[a0.x + 1]; dp3 oT0, v2, c9; expp oT1, c9.x; mov oFog, c9.z",
        "vs_2_0; dcl_position v0; dcl_texcoord v1; dcl_blendweight v2; defi i0, 3, 0, 1, 0
         mova a0.x, c1.x; mov r0, c[a0.x + 2]; loop aL, i0; add r0, r0, c[aL]; endloop
         mul r1, v2, c3; if b0; mov oT0, r0; else; mov oT0, r1; endif; mov oPos, v0",
        "vs_3_0; dcl_position v0; dcl_texcoord0 v1; dcl_normal v2; dcl_position o0
         dcl_texcoord0 o1; dcl_texcoord1 o2; mov o0, v0; mov o1, v1; nrm r0.xyz, v2; mov o2, r0",
    ]
    .map(sm_common::asm);
    let mut g = Rng(0x0c9b_0ff0_0000_0002);
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for n in 0..1200 {
        let mut t = corpus[n % corpus.len()].clone();
        if n >= corpus.len() {
            let len = t.len();
            let i = 1 + g.below(len as u64 - 1) as usize;
            t[i] ^= 1 << g.below(32);
        }
        let v = VsVariant {
            extra_outputs: (0..g.below(4))
                .map(|_| Semantic::new(g.below(14) as u8, g.below(4) as u8))
                .collect(),
            clip_planes: g.below(7) as u8,
            uint_inputs: if g.below(4) == 0 {
                g.below(1 << 16) as u16
            } else {
                0
            },
            sint_inputs: if g.below(4) == 0 {
                g.below(1 << 16) as u16
            } else {
                0
            },
        };
        let Ok(p) = sm::parse(&t) else {
            fnv(&mut h, b"parse");
            continue;
        };
        match sm::translate_vs(&p, &v) {
            Ok((dxbc, _)) => fnv(&mut h, &dxbc),
            Err(_) => fnv(&mut h, b"err"),
        }
    }
    println!("sm golden {h:#x}");
    assert_eq!(h, SM_GOLDEN);
}

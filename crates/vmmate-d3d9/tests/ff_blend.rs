//! Fixed-function vertex blending (docs/specs/d3d9-tables.md K.2, K-8 to K-13; D3DRS_VERTEXBLEND
//! with VMMATE_D3D9_CAPS, i.e. `Transforms::blend` set): the key, the CB_FF blend registers and
//! the generated shader, run on the CPU by a small DXBC evaluator (ff_eval.rs). The inputs are
//! ffprobe part B's (docs/specs/probes/ff/ffprobe.c `blending`); each expected value is a rule's
//! statement worked through, or a line of Windows' ffprobe 3 records.

use std::collections::HashMap;
use vmmate_d3d9::abi::{CB_FF, CB_VMM, SamplerDim, ff_vs, vs_vmm};
use vmmate_d3d9::ff::d3d::{self, rs};
use vmmate_d3d9::ff::*;

#[path = "ff_eval.rs"]
mod eval;
#[path = "ff_random.rs"]
mod random;
use eval::run;
use random::*;

fn translate(x: f32, y: f32) -> Matrix {
    let mut m = IDENTITY;
    m[3][0] = x;
    m[3][1] = y;
    m
}

fn scale(s: f32) -> Matrix {
    let mut m = IDENTITY;
    m[0][0] = s;
    m[1][1] = s;
    m
}

/// p * m (row vector, w = 1).
fn xform(p: [f32; 3], m: &Matrix) -> [f32; 4] {
    std::array::from_fn(|c| p[0] * m[0][c] + p[1] * m[1][c] + p[2] * m[2][c] + m[3][c])
}

fn w4(a: [f32; 3]) -> [f32; 4] {
    [a[0], a[1], a[2], 1.0]
}

/// ffprobe part B's vertices (ffprobe.c `pos`, `nrm`, `wts`): vertex v has position and normal
/// v / 4 and weights v % 4.
const POS: [[f32; 3]; 2] = [[1.0, 2.0, 3.0], [-1.0, 0.5, 2.0]];
const NRM: [[f32; 3]; 2] = [[0.0, 0.0, 1.0], [0.6, 0.8, 0.0]];
const WTS: [[f32; 3]; 4] = [[0.5, 0.25, 0.125], [1.0, 0.0, 0.0], [0.0; 3], [0.7; 3]];

/// ffprobe's WORLDMATRIX(i) (ffprobe.c `world`): translations (1, 0, 0), (0, 2, 0), (0, 0, 3)
/// after a scale (2, 1, 0.5), and (4, 4, 4); set P (`projective`) gives matrix 1 `_34` = 0.25.
fn probe_world(i: usize, projective: bool) -> Matrix {
    let t = [
        [1.0, 0.0, 0.0],
        [0.0, 2.0, 0.0],
        [0.0, 0.0, 3.0],
        [4.0, 4.0, 4.0],
    ][i];
    let mut m = IDENTITY;
    m[3][..3].copy_from_slice(&t);
    if i == 2 {
        m[0][0] = 2.0;
        m[2][2] = 0.5;
    }
    if i == 1 && projective {
        m[2][3] = 0.25;
    }
    m
}

/// ffprobe part B's state (ffprobe.c `blending`) for set T or P: lighting on with one white
/// directional light along -z, a white diffuse material, ambient 0, NORMALIZENORMALS off, VIEW
/// identity, PROJECTION scaling x and y by 0.125 and z by 0.0625 plus 0.5, and its
/// `XYZB3 | NORMAL` vertices with D3DVBF_3WEIGHTS.
fn probe_state(projective: bool) -> State {
    let mut rsv = d3d::default_render_states();
    rsv[rs::LIGHTING] = 1;
    rsv[rs::AMBIENT] = 0;
    rsv[rs::NORMALIZENORMALS] = 0;
    rsv[rs::VERTEXBLEND] = 3;
    let mut projection = IDENTITY;
    projection[0][0] = 0.125;
    projection[1][1] = 0.125;
    projection[2][2] = 0.0625;
    projection[3][2] = 0.5;
    let mut s = State {
        rs: rsv,
        tss: d3d::default_stage_states(),
        vertex: VertexInputs {
            position: Position::Xyz,
            normal: true,
            blend_weights: 3,
            ..Default::default()
        },
        textures: [SamplerDim::None; 8],
        transforms: Transforms {
            world: probe_world(0, projective),
            projection,
            blend: Some([
                probe_world(1, projective),
                probe_world(2, projective),
                probe_world(3, projective),
            ]),
            ..Transforms::default()
        },
        material: Material {
            diffuse: [1.0; 4],
            ..Default::default()
        },
        lights: [None; 8],
    };
    s.lights[0] = Some(Light {
        ty: d3d::light::DIRECTIONAL,
        diffuse: [1.0; 4],
        direction: [0.0, 0.0, -1.0],
        ..Default::default()
    });
    s
}

fn cbs(s: &State) -> HashMap<u32, Vec<[f32; 4]>> {
    HashMap::from([
        (CB_FF, vs_constants(&s.inputs())),
        (CB_VMM, vec![[0.0; 4]; vs_vmm::SIZE as usize]),
    ])
}

/// The clip position K-8 and K-9 give with `n` weights: matrix i (WORLDMATRIX(i) x VIEW, K-10a)
/// transforms (p, 1) with weight w_i, matrix n with 1 minus the sum of the others, and the
/// four-component sum goes through PROJECTION.
fn k8_k9_clip(s: &State, p: [f32; 3], w: [f32; 3], n: usize) -> [f32; 4] {
    let t = &s.transforms;
    let worlds = [
        t.world,
        t.blend.unwrap()[0],
        t.blend.unwrap()[1],
        t.blend.unwrap()[2],
    ];
    let mut ws = [0.0f32; 4];
    ws[..n].copy_from_slice(&w[..n]);
    ws[n] = 1.0 - ws[..n].iter().sum::<f32>();
    let mut ec = [0.0f32; 4];
    for (i, wm) in worlds.iter().enumerate().take(n + 1) {
        let e = xform(p, &mul(wm, &t.view));
        for k in 0..4 {
            ec[k] += ws[i] * e[k];
        }
    }
    let pr = &t.projection;
    std::array::from_fn(|c| (0..4).map(|r| ec[r] * pr[r][c]).sum())
}

fn close(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
}

/// K-8 and K-9: `D3DVBF_nWEIGHTS` blends WORLDMATRIX(0) to (n) with the vertex's first n weights
/// and 1 minus their sum, unclamped, further weights ignored; the four-component sum goes
/// through VIEW and PROJECTION. ffprobe's eight vertices in sets T and P, for n = 1 to 3 (K-8's
/// examples among them: weights (0.7, 0.7, 0.7) with 2 weights, (0.5, 0.25, 0.125) with 3).
#[test]
fn weights_blend_n_plus_one_matrices() {
    for projective in [false, true] {
        for n in 1..=3u32 {
            let mut s = probe_state(projective);
            s.rs[rs::VERTEXBLEND] = n;
            let key = vs_key(&s.inputs());
            assert_eq!(u32::from(key.blend), n);
            assert_eq!(cbs(&s)[&CB_FF].len(), ff_vs::SIZE_BLEND as usize);
            for v in 0..8 {
                let (p, w) = (POS[v / 4], WTS[v % 4]);
                let feed = [(0, w4(p)), (1, w4(NRM[v / 4])), (V_BLEND, w4(w))];
                let got = shade(&s, &[], &feed).0;
                let want = k8_k9_clip(&s, p, w, n as usize);
                assert!(
                    close(got, want),
                    "set {projective} n {n} v {v}: {got:?} vs {want:?}"
                );
            }
        }
    }
}

/// K-10: lit blending blends each matrix's normal, (x, y, z, 0) through the transpose of the
/// matrix's 4 x 4 inverse, with the position's weights. Set P's matrix 1 (a translation by
/// (0, 2, 0) with `_34` = 0.25) takes normal (0.6, 0.8, 0) to (0.6, 0.8, 0.4), the rule's
/// example; matrix 0 (a translation) leaves it; matrix 2, a scale by (2, 1, 0.5), takes it to
/// its 3 x 3 inverse transpose's (0.3, 0.8, 0).
#[test]
fn blended_normals_use_each_inverse_transpose() {
    let mut s = probe_state(true);
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACENORMAL;
    s.rs[rs::VERTEXBLEND] = 1;
    let key = vs_key(&s.inputs());
    assert!(key.normal && key.lighting && key.blend == 1);
    for w in [0.0f32, 1.0, 0.25] {
        let feed = [
            (0, w4(POS[1])),
            (1, w4(NRM[1])),
            (V_BLEND, [w, 0.0, 0.0, 1.0]),
        ];
        let got = shade(&s, &[], &feed).1;
        let want = [0.6, 0.8, 0.4 * (1.0 - w), 0.0];
        assert!(close3(got, want), "w {w}: normal {got:?} vs {want:?}");
    }
    s.rs[rs::VERTEXBLEND] = 2;
    let feed = [(0, w4(POS[1])), (1, w4(NRM[1])), (V_BLEND, w4([0.0; 3]))];
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [0.3, 0.8, 0.0, 0.0]), "{got:?}");
}

/// K-10d: an unblended vertex whose world-view matrix is not affine takes the transpose of its
/// 4 x 4 inverse for the normal, as K-10 does for one matrix of weight 1: set P's WORLDMATRIX(1)
/// takes normal (0.6, 0.8, 0) to (0.6, 0.8, 0.4) with `DISABLE`, and without the caps (K-11).
#[test]
fn unblended_non_affine_normal_uses_the_4x4_inverse() {
    let mut s = probe_state(true);
    s.transforms.world = probe_world(1, true);
    s.rs[rs::VERTEXBLEND] = 0;
    s.vertex.blend_weights = 0;
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACENORMAL;
    let feed = [(0, w4(POS[1])), (1, w4(NRM[1]))];
    for caps in [true, false] {
        if !caps {
            s.transforms.blend = None;
        }
        assert_eq!(vs_key(&s.inputs()).blend, 0);
        let got = shade(&s, &[], &feed).1;
        assert!(close3(got, [0.6, 0.8, 0.4, 0.0]), "caps {caps}: {got:?}");
    }
    // an affine matrix keeps its 3 x 3 inverse transpose: matrix 2's scale (2, 1, 0.5)
    s.transforms.world = probe_world(2, true);
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [0.3, 0.8, 0.0, 0.0]), "{got:?}");
}

/// K-11: without the caps (`Transforms::blend` None) nothing blends and the shader and constants
/// are the unblended ones, whatever D3DRS_VERTEXBLEND says. K-8: only `D3DVBF_1WEIGHTS` to
/// `3WEIGHTS` blend (`0WEIGHTS` and `TWEENING` do not); pre-transformed vertices never do (K.3).
#[test]
fn blending_needs_the_caps() {
    let mut s = probe_state(false);
    let on = vs_key(&s.inputs());
    s.transforms.blend = None;
    let off = vs_key(&s.inputs());
    assert_eq!(off.blend, 0);
    assert_eq!(off.inputs().len(), on.inputs().len() - 1);
    assert_eq!(vs_constants(&s.inputs()).len(), ff_vs::SIZE as usize);
    s.rs[rs::VERTEXBLEND] = 0;
    assert_eq!(vs_key(&s.inputs()), off);
    let mut s = probe_state(false);
    for v in [0, 255, 256, 4] {
        s.rs[rs::VERTEXBLEND] = v;
        assert_eq!(vs_key(&s.inputs()).blend, 0, "{v}");
        assert_eq!(vs_constants(&s.inputs()).len(), ff_vs::SIZE as usize);
    }
    s.rs[rs::VERTEXBLEND] = 2;
    s.vertex.position = Position::Transformed;
    assert_eq!(vs_key(&s.inputs()).blend, 0);
    // the unblended shader is the same with or without the caps
    let mut a = probe_state(false);
    a.rs[rs::VERTEXBLEND] = 0;
    let mut b = probe_state(false);
    b.rs[rs::VERTEXBLEND] = 0;
    b.transforms.blend = None;
    assert_eq!(vs(&vs_key(&a.inputs())), vs(&vs_key(&b.inputs())));
    assert_eq!(vs_constants(&a.inputs()), vs_constants(&b.inputs()));
}

/// Random states with blending: every key translates to MSL, declares BLENDWEIGHT0 and the
/// larger CB_FF, and runs on the evaluator where it only does arithmetic.
#[test]
fn random_blending_keys_translate() {
    let mut g = Rng(0x0c9b_1e4d_0000_0001);
    let dims = [SamplerDim::None, SamplerDim::Tex2D, SamplerDim::Cube];
    let mut keys = std::collections::HashSet::new();
    for n in 0..2000 {
        let mut s = random_state(&mut g, &dims);
        s.transforms.blend = Some([translate(1.0, 2.0), scale(0.5), IDENTITY]);
        s.rs[rs::VERTEXBLEND] = g.below(5);
        s.vertex.blend_weights = g.below(5) as u8;
        let i = s.inputs();
        let k = vs_key(&i);
        let blends = k.blend > 0;
        let size = if blends {
            ff_vs::SIZE_BLEND
        } else {
            ff_vs::SIZE
        };
        assert_eq!(vs_constants(&i).len(), size as usize);
        if keys.insert(k) {
            let t =
                vmmate_dxbc::msl::translate(&vs(&k)).unwrap_or_else(|e| panic!("#{n} {k:?}: {e}"));
            assert_eq!(t.inputs.len(), k.inputs().len());
            assert_eq!(
                k.inputs()
                    .iter()
                    .any(|x| x.usage == vmmate_d3d9::abi::usage::BLENDWEIGHT),
                blends
            );
        }
    }
    assert!(keys.iter().filter(|k| k.blend > 0).count() > 50);
}

/// K-8a: no blending without BLENDWEIGHT0 in the declaration. `XYZB4 | LASTBETA_UBYTE4` (3 weights and
/// UBYTE4 indices) blends non-indexed with D3DRS_INDEXEDVERTEXBLENDENABLE FALSE, and with it
/// TRUE reads its BLENDINDICES0 (docs/specs/d3d9-tables.md K-12; rewritten from that rule, which
/// replaced "the indexed state is ignored").
#[test]
fn blending_needs_weights_and_indexes_with_the_state() {
    use vmmate_d3d9::fvf;
    let mut s = probe_state(false);
    let unblended = {
        let mut u = probe_state(false);
        u.rs[rs::VERTEXBLEND] = 0;
        vs_key(&u.inputs())
    };
    s.vertex.blend_weights = 0;
    assert_eq!(vs_key(&s.inputs()), unblended);
    assert_eq!(vs_constants(&s.inputs()).len(), ff_vs::SIZE as usize);
    let decl = fvf::from_fvf(0xc | fvf::d3dfvf::LASTBETA_UBYTE4);
    let n = |ty| match ty {
        fvf::decltype::FLOAT1 => 1,
        fvf::decltype::FLOAT2 => 2,
        fvf::decltype::FLOAT3 => 3,
        _ => 4,
    };
    let elems: Vec<_> = decl.iter().map(|e| (e.semantic(), n(e.ty))).collect();
    assert!(
        elems
            .iter()
            .any(|(s, _)| s.usage == vmmate_d3d9::abi::usage::BLENDINDICES)
    );
    let mut s = probe_state(false);
    s.vertex = VertexInputs::from_decl(&elems);
    assert_eq!(s.vertex.blend_weights, 3);
    let key = vs_key(&s.inputs());
    assert_eq!(key.blend, 3);
    assert_eq!(key.indices, BlendIndices::None);
    let reads_indices = |k: &FfVsKey| {
        k.inputs()
            .iter()
            .any(|x| x.usage == vmmate_d3d9::abi::usage::BLENDINDICES)
    };
    assert!(!reads_indices(&key));
    s.rs[rs::INDEXEDVERTEXBLENDENABLE] = 1;
    let key = vs_key(&s.inputs());
    assert_eq!(key.blend, 3);
    assert_eq!(key.indices, BlendIndices::Integer);
    assert!(reads_indices(&key));
    // WORLDMATRIX(0) to (3) set, then one identity slot
    assert_eq!(
        vs_constants(&s.inputs()).len(),
        (ff_vs::INDEXED_MATRICES + 5 * ff_vs::INDEXED_STRIDE) as usize
    );
    // D3DVBF_DISABLE does not index
    s.rs[rs::VERTEXBLEND] = 0;
    assert_eq!(vs_key(&s.inputs()).indices, BlendIndices::None);
}

/// Input registers of the generated shader (ff/vs.rs).
const V_BLEND: u32 = 13;
const V_INDICES: u32 = 14;
const V_POS1: u32 = 15;
const V_NORMAL1: u32 = 16;
/// TEXCOORD0's output register (o1 + its `LEGACY_OUTPUTS` index).
const O_TEX0: u64 = 3;

/// One vertex through the generated shader: (clip position, TEXCOORD0).
fn shade(s: &State, worlds: &[Matrix], feed: &[(u32, [f32; 4])]) -> ([f32; 4], [f32; 4]) {
    let mut i = s.inputs();
    i.more_worlds = worlds;
    let key = vs_key(&i);
    let dxbc = vs(&key);
    vmmate_dxbc::msl::translate(&dxbc).unwrap();
    let c = HashMap::from([
        (CB_FF, vs_constants(&i)),
        (CB_VMM, vec![[0.0; 4]; vs_vmm::SIZE as usize]),
    ]);
    let declared = key.inputs().len();
    let fed: HashMap<u32, [f32; 4]> = feed.iter().copied().collect();
    let (o, _) = run(&dxbc, &fed, &c);
    assert!(declared <= fed.len(), "{key:?}");
    (o[&0], o[&O_TEX0])
}

fn bytes(v: [u32; 4]) -> [f32; 4] {
    v.map(f32::from_bits)
}

/// K-12: indices 3, 2, 1, 0 (lowest byte first) with weight 0.5 and `1WEIGHTS` blend matrices 3
/// and 2, the rule's example; an index names any WORLDMATRIX up to 255 (the software device's
/// `MaxVertexBlendMatrixIndex`); K-12b: one past the last matrix set reads the identity; K-12a:
/// `0WEIGHTS` takes matrix i0 alone; K-11: nothing is indexed without the caps.
#[test]
fn indexed_blending_reads_world_matrices_by_index() {
    let mut s = probe_state(false);
    s.rs[rs::INDEXEDVERTEXBLENDENABLE] = 1;
    s.rs[rs::VERTEXBLEND] = 1;
    s.transforms.view = IDENTITY;
    s.vertex.blend_indices = BlendIndices::Integer;
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    let p = [1.0, 2.0, 3.0, 1.0];
    let at = |s: &State, worlds: &[Matrix], w: f32, idx: [f32; 4]| {
        shade(
            s,
            worlds,
            &[
                (0, p),
                (1, w4(NRM[0])),
                (V_BLEND, [w, 0.0, 0.0, 1.0]),
                (V_INDICES, idx),
            ],
        )
        .1
    };
    let eye = |m: &Matrix| xform([1.0, 2.0, 3.0], m);
    let lerp =
        |a: [f32; 4], b: [f32; 4], w: f32| std::array::from_fn(|k| a[k] * w + b[k] * (1.0 - w));
    let t = s.transforms;
    let [w1, w2, w3] = t.blend.unwrap();
    let got = at(&s, &[], 0.5, bytes([3, 2, 1, 0]));
    assert!(close3(got, lerp(eye(&w3), eye(&w2), 0.5)), "{got:?}");
    let got = at(&s, &[], 0.25, bytes([0, 1, 2, 3]));
    assert!(close3(got, lerp(eye(&t.world), eye(&w1), 0.25)), "{got:?}");
    // WORLDMATRIX(200) (more_worlds[196]); 201 and up are the identity
    let mut worlds = vec![IDENTITY; 197];
    worlds[196] = translate(7.0, -3.0);
    let got = at(&s, &worlds, 0.5, bytes([200, 201, 0, 0]));
    assert!(
        close3(got, lerp(eye(&worlds[196]), eye(&IDENTITY), 0.5)),
        "{got:?}"
    );
    let got = at(&s, &worlds, 1.0, bytes([255, 0, 0, 0]));
    assert!(close3(got, eye(&IDENTITY)), "{got:?}");
    // K-12a: 0WEIGHTS takes matrix i0 with weight 1, no BLENDWEIGHT read
    s.rs[rs::VERTEXBLEND] = d3d::vbf::ZERO_WEIGHTS;
    let key = vs_key(&s.inputs());
    assert_eq!((key.blend, key.indices), (0, BlendIndices::Integer));
    let got = shade(
        &s,
        &[],
        &[(0, p), (1, w4(NRM[0])), (V_INDICES, bytes([2, 0, 0, 0]))],
    )
    .1;
    assert!(close3(got, eye(&w2)), "{got:?}");
    // without the caps nothing is indexed (K-11)
    s.transforms.blend = None;
    assert_eq!(vs_key(&s.inputs()).indices, BlendIndices::None);
}

/// K-12d: `LASTBETA_D3DCOLOR` indices (the element is fetched as B8G8R8A8_UNORM, so x is bits
/// 16-23) are i0 to i3 = bits 24-31, 0-7, 8-15 and 16-23: 0x02000103 names matrices 2 and 3, so
/// weight 0.5 and `1WEIGHTS` blend those, and 0x00030201 gives i0 = 0, i1 = 1. A declaration's
/// D3DCOLOR element takes WORLDMATRIX(0) alone, with `1WEIGHTS` and `3WEIGHTS`.
#[test]
fn d3dcolor_indices() {
    let mut s = probe_state(false);
    s.rs[rs::INDEXEDVERTEXBLENDENABLE] = 1;
    s.rs[rs::VERTEXBLEND] = 1;
    s.transforms.view = IDENTITY;
    s.vertex.blend_indices = BlendIndices::Color;
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    let fetched = |dword: u32| {
        let [b, g, r, a] = dword.to_le_bytes();
        [r, g, b, a].map(|x| f32::from(x) / 255.0)
    };
    let at = |w: f32, dword: u32| {
        shade(
            &s,
            &[],
            &[
                (0, [1.0, 2.0, 3.0, 1.0]),
                (1, w4(NRM[0])),
                (V_BLEND, [w, 0.0, 0.0, 1.0]),
                (V_INDICES, fetched(dword)),
            ],
        )
        .1
    };
    let eye = |m: &Matrix| xform([1.0, 2.0, 3.0], m);
    let lerp =
        |a: [f32; 4], b: [f32; 4], w: f32| std::array::from_fn(|k| a[k] * w + b[k] * (1.0 - w));
    let [w1, w2, w3] = s.transforms.blend.unwrap();
    let got = at(0.5, 0x0200_0103);
    assert!(close3(got, lerp(eye(&w2), eye(&w3), 0.5)), "{got:?}");
    let got = at(0.25, 0x0003_0201);
    assert!(
        close3(got, lerp(eye(&s.transforms.world), eye(&w1), 0.25)),
        "{got:?}"
    );
    use vmmate_d3d9::fvf::decltype;
    assert_eq!(
        BlendIndices::of(decltype::D3DCOLOR, true),
        BlendIndices::Color
    );
    assert_eq!(
        BlendIndices::of(decltype::D3DCOLOR, false),
        BlendIndices::Zero
    );
    assert_eq!(
        BlendIndices::of(decltype::UBYTE4, false),
        BlendIndices::Integer
    );
    s.vertex.blend_indices = BlendIndices::Zero;
    for (vbf, weights) in [(1, [0.5, 0.0, 0.0, 1.0]), (3, [0.25, 0.25, 0.25, 1.0])] {
        s.rs[rs::VERTEXBLEND] = vbf;
        let got = shade(
            &s,
            &[],
            &[
                (0, [1.0, 2.0, 3.0, 1.0]),
                (1, w4(NRM[0])),
                (V_BLEND, weights),
                (V_INDICES, fetched(0x0302_0100)),
            ],
        )
        .1;
        assert!(close3(got, eye(&s.transforms.world)), "{vbf}: {got:?}");
    }
}

/// K-10e: an unblended world-view matrix with no inverse (first column 0, `_34` 0.25) does not
/// transform the normal: the normal registers are the identity.
#[test]
fn singular_unblended_normal_is_not_transformed() {
    let mut s = probe_state(false);
    s.rs[rs::VERTEXBLEND] = 0;
    s.transforms.view = IDENTITY;
    s.transforms.world = [
        [0.0, 1.0, 2.0, 0.0],
        [0.0, 3.0, 4.0, 0.0],
        [0.0, 5.0, 7.0, 0.25],
        [0.0, 2.0, 3.0, 1.0],
    ];
    let c = vs_constants(&s.inputs());
    let n = ff_vs::NORMAL_MATRIX as usize;
    assert_eq!(
        c[n..n + 3],
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0]
        ]
    );
}

/// K-13: `D3DVBF_TWEENING` with D3DRS_TWEENFACTOR f blends POSITION0/1 and NORMAL0/1 as
/// `p0 (1 - f) + p1 f` before WORLDMATRIX(0): (1, 2, 3) and (3, 1, 3.5), f = 0.25 and a
/// translation by (1, 0, 0) give (2.5, 1.75, 3.125), the rule's example and ffprobe's tween vertex
/// 0. K-13a: a factor past 1 is not clamped; K-13b: without POSITION1 (or NORMAL1) that element
/// keeps set 0; K-11: nothing tweens without the caps.
#[test]
fn tweening_blends_the_two_sets() {
    let mut s = probe_state(false);
    s.rs[rs::VERTEXBLEND] = d3d::vbf::TWEENING;
    s.rs[rs::TWEENFACTOR] = 0.25f32.to_bits();
    s.vertex = VertexInputs {
        position: Position::Xyz,
        normal: true,
        position1: true,
        normal1: true,
        ..Default::default()
    };
    let key = vs_key(&s.inputs());
    assert!(key.tween && key.tween_position && key.tween_normal && key.blend == 0);
    let feed = [
        (0, [1.0, 2.0, 3.0, 1.0]),
        (1, [0.0, 0.0, 1.0, 1.0]),
        (V_POS1, [3.0, 1.0, 3.5, 1.0]),
        (V_NORMAL1, [1.0, 0.0, 0.0, 1.0]),
    ];
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [2.5, 1.75, 3.125, 0.0]), "{got:?}");
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACENORMAL;
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [0.25, 0.0, 0.75, 0.0]), "{got:?}");
    // K-13a: a factor outside 0 to 1 is not clamped: f = 1.5 gives p0 (-0.5) + p1 (1.5) + (1, 0, 0)
    s.rs[rs::TWEENFACTOR] = 1.5f32.to_bits();
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [5.0, 0.5, 3.75, 0.0]), "{got:?}");
    s.rs[rs::TWEENFACTOR] = 0.25f32.to_bits();
    // K-13b: without POSITION1 the position keeps POSITION0 while the normal still tweens, and
    // without NORMAL1 the normal keeps NORMAL0
    s.vertex.position1 = false;
    let key = vs_key(&s.inputs());
    assert!(key.tween && !key.tween_position && key.tween_normal);
    let feed0 = [feed[0], feed[1], feed[3]];
    let got = shade(&s, &[], &feed0).1;
    assert!(close3(got, [2.0, 2.0, 3.0, 0.0]), "{got:?}");
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACENORMAL;
    let got = shade(&s, &[], &feed0).1;
    assert!(close3(got, [0.25, 0.0, 0.75, 0.0]), "{got:?}");
    s.vertex.position1 = true;
    s.vertex.normal1 = false;
    let key = vs_key(&s.inputs());
    assert!(key.tween_position && !key.tween_normal);
    let got = shade(&s, &[], &feed[..3]).1;
    assert!(close3(got, [0.0, 0.0, 1.0, 0.0]), "{got:?}");
    // K-11: without the caps nothing tweens
    s.vertex.normal1 = true;
    s.transforms.blend = None;
    let key = vs_key(&s.inputs());
    assert!(!key.tween && !key.tween_position && !key.tween_normal);
}

/// K-8a: a vertex with fewer weights than the mode reads the missing ones as 0 (one weight w with
/// `3WEIGHTS` blends w (matrix 0) and 1 - w (matrix 3)); without a blend weight element it uses
/// WORLDMATRIX(0) alone.
#[test]
fn missing_weights_read_zero() {
    let mut s = probe_state(false);
    s.transforms.view = IDENTITY;
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    s.vertex.blend_weights = 1;
    let key = vs_key(&s.inputs());
    assert_eq!((key.blend, key.weights), (3, 1));
    let p = [1.0, 2.0, 3.0, 1.0];
    // the weight element's fetch fills y and z with 7 here, which the blend must not read
    let got = shade(
        &s,
        &[],
        &[(0, p), (1, w4(NRM[0])), (V_BLEND, [0.25, 7.0, 7.0, 1.0])],
    )
    .1;
    let t = s.transforms;
    let eye = |m: &Matrix| xform([1.0, 2.0, 3.0], m);
    let want: [f32; 4] =
        std::array::from_fn(|k| eye(&t.world)[k] * 0.25 + eye(&t.blend.unwrap()[2])[k] * 0.75);
    assert!(close3(got, want), "{got:?} vs {want:?}");
    s.vertex.blend_weights = 0;
    assert_eq!(vs_key(&s.inputs()).blend, 0);
}

/// K-10a: with a view matrix, blend matrix i is WORLDMATRIX(i) x VIEW for positions and normals;
/// K-10b: with lighting off a camera-space normal is the same, and NORMALIZENORMALS still decides;
/// K-10c: a singular matrix's normal term is 0 while its position term stays.
#[test]
fn blended_normals_with_view_lighting_off_and_singular_matrices() {
    let mut s = probe_state(false);
    s.rs[rs::VERTEXBLEND] = 1;
    s.rs[rs::LIGHTING] = 0;
    s.vertex.normal = true;
    s.transforms.world = scale(2.0);
    s.transforms.blend = Some([translate(1.0, 0.0), IDENTITY, IDENTITY]);
    s.transforms.view = scale(0.5);
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACENORMAL;
    let feed = [
        (0, [1.0, 2.0, 3.0, 1.0]),
        (1, [1.0, 1.0, 1.0, 1.0]),
        (V_BLEND, [0.5, 0.0, 0.0, 1.0]),
    ];
    // scale() scales x and y: W0 V is the identity -> normal (1, 1, 1); W1 V = diag(0.5, 0.5, 1)
    // plus a translation -> inverse transpose diag(2, 2, 1) -> (2, 2, 1); blended 0.5 each
    let key = vs_key(&s.inputs());
    assert!(key.normal && !key.lighting && key.blend == 1 && !key.normalize);
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [1.5, 1.5, 1.0, 0.0]), "{got:?}");
    s.rs[rs::NORMALIZENORMALS] = 1;
    assert!(vs_key(&s.inputs()).normalize);
    let got = shade(&s, &[], &feed).1;
    let l = (1.5f32 * 1.5 * 2.0 + 1.0).sqrt();
    assert!(close3(got, [1.5 / l, 1.5 / l, 1.0 / l, 0.0]), "{got:?}");
    s.rs[rs::NORMALIZENORMALS] = 0;
    // K-10c: matrix 1 singular (scale 0): normal term 0, position term p * W1 V
    s.transforms.blend = Some([scale(0.0), IDENTITY, IDENTITY]);
    let got = shade(&s, &[], &feed).1;
    assert!(close3(got, [0.5, 0.5, 0.5, 0.0]), "{got:?}");
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    let got = shade(&s, &[], &feed).1;
    // scale() scales x and y: W0 V is the identity and W1 V = diag(0, 0, 1)
    let p0 = [1.0, 2.0, 3.0];
    let p1 = [0.0, 0.0, 3.0];
    let want = [
        0.5 * (p0[0] + p1[0]),
        0.5 * (p0[1] + p1[1]),
        0.5 * (p0[2] + p1[2]),
        0.0,
    ];
    assert!(close3(got, want), "{got:?} vs {want:?}");
}

/// K-12a: with indexing on, `DISABLE` uses WORLDMATRIX(0); K-12b: an index naming a matrix that
/// was never set blends as identity.
#[test]
fn indexed_disable_and_unset_matrices() {
    let mut s = probe_state(false);
    s.rs[rs::INDEXEDVERTEXBLENDENABLE] = 1;
    s.rs[rs::VERTEXBLEND] = 0;
    s.vertex.blend_indices = BlendIndices::Integer;
    assert_eq!(vs_key(&s.inputs()).indices, BlendIndices::None);
    assert_eq!(vs_key(&s.inputs()).blend, 0);
    assert_eq!(K12B_UNSET_WORLD, IDENTITY);
    s.rs[rs::VERTEXBLEND] = d3d::vbf::ZERO_WEIGHTS;
    s.transforms.view = IDENTITY;
    s.tss[0][d3d::tss::TEXCOORDINDEX] = d3d::tci::CAMERASPACEPOSITION;
    // more_worlds holds WORLDMATRIX(4) to (9): index 100 was never set
    let worlds = vec![translate(9.0, 9.0); 6];
    let got = shade(
        &s,
        &worlds,
        &[
            (0, [1.0, 2.0, 3.0, 1.0]),
            (1, w4(NRM[0])),
            (V_INDICES, bytes([100, 0, 0, 0])),
        ],
    )
    .1;
    assert!(close3(got, [1.0, 2.0, 3.0, 0.0]), "{got:?}");
    let got = shade(
        &s,
        &worlds,
        &[
            (0, [1.0, 2.0, 3.0, 1.0]),
            (1, w4(NRM[0])),
            (V_INDICES, bytes([9, 0, 0, 0])),
        ],
    )
    .1;
    assert!(close3(got, [10.0, 11.0, 3.0, 0.0]), "{got:?}");
}

fn close3(a: [f32; 4], b: [f32; 4]) -> bool {
    (0..3).all(|k| (a[k] - b[k]).abs() < 2e-4)
}

/// docs/specs/d3d9-tables.md K-T: every part B line of Windows' ffprobe 3 records (x86-64 and
/// x86; K-8 to K-13, and B0's unblended point). ffprobe's state (ffprobe.c `blending`): lighting
/// on with one directional light, WORLDMATRIX(0) to (3) translations, set P giving matrix 1
/// `_34` = 0.25; each vertex is drawn with camera-space position, then camera-space normal, as
/// texture coordinate set 0. The record's values are the generated shader's TEXCOORD0 on the
/// evaluator, and the vertex lands on the record's pixel (`at=`) of the 100 x 100 target, an
/// indexed one with w = 1 (K-12c).
#[test]
fn ffprobe3_part_b_records() {
    let records = [
        include_str!("../../../docs/specs/probes/ff/records/WIN-ffprobe3-x64-x86_64.txt"),
        include_str!("../../../docs/specs/probes/ff/records/WIN-ffprobe3-x64-i686.txt"),
    ];
    // the pixel of ffprobe's 100 x 100 target a point at this NDC coordinate draws: the one
    // whose centre (on the integers) is within half a pixel, the lower one on a tie
    let screen = |ndc: f32, flip: bool| {
        let s = if flip { 1.0 - ndc } else { ndc + 1.0 } * 50.0;
        (s - 0.5 - 1e-4).ceil() as i32
    };
    let (mut checked, mut indexed_p) = (0, 0);
    for rec in records {
        for line in rec.lines().filter(|l| l.starts_with("B")) {
            let f: Vec<&str> = line.split_whitespace().collect();
            let field = |k: &str| {
                f.iter()
                    .find_map(|x| x.strip_prefix(k))
                    .unwrap_or_else(|| panic!("{k} in {line}"))
            };
            if line.contains(" pv ") || !line.contains(" pos ") {
                continue;
            }
            let (projective, vb, idx, kind) = match f[1] {
                "tween" => (false, field("vb=").parse().unwrap(), 0, "tween"),
                "pointer" | "systemmem-vb" | "default-vb" => (false, 0, 0, "b0"),
                _ => (
                    field("set=") == "P",
                    field("vb=").parse().unwrap(),
                    field("idx=").parse().unwrap(),
                    f[2],
                ),
            };
            let v: usize = if kind == "b0" {
                0
            } else {
                field("v=").parse().unwrap()
            };
            let mut s = probe_state(projective);
            s.rs[rs::VERTEXBLEND] = vb;
            s.rs[rs::INDEXEDVERTEXBLENDENABLE] = idx;
            s.rs[rs::TWEENFACTOR] = 0.25f32.to_bits();
            s.vertex.blend_weights = 0;
            let feed: Vec<(u32, [f32; 4])> = match kind {
                "b0" => vec![(0, [1.0, 2.0, 3.0, 1.0]), (1, [0.0, 0.0, 1.0, 1.0])],
                "tween" => {
                    s.vertex.position1 = true;
                    s.vertex.normal1 = true;
                    let p = POS[v];
                    vec![
                        (0, w4(p)),
                        (1, w4(NRM[v])),
                        (V_POS1, [p[0] + 2.0, p[1] - 1.0, p[2] + 0.5, 1.0]),
                        (V_NORMAL1, [(v == 0) as u32 as f32, 0.0, v as f32, 1.0]),
                    ]
                }
                _ => {
                    s.vertex.blend_weights = 3;
                    let mut feed = vec![
                        (0, w4(POS[v / 4])),
                        (1, w4(NRM[v / 4])),
                        (V_BLEND, w4(WTS[v % 4])),
                    ];
                    if kind == "XYZB4_UBYTE4" {
                        s.vertex.blend_indices = BlendIndices::Integer;
                        feed.push((V_INDICES, bytes([3, 2, 1, 0])));
                    }
                    feed
                }
            };
            let parts: Vec<&str> = line.split(" | nrm ").collect();
            // (pixels drawn, the first one's x and y, its value)
            let values = |part: &str| -> (u32, (i32, i32), [f32; 4]) {
                let g: Vec<&str> = part.split_whitespace().collect();
                let n = g.iter().position(|x| x.starts_with("n=")).unwrap();
                let (x, y) = g[n + 1]
                    .strip_prefix("at=")
                    .unwrap()
                    .split_once(',')
                    .unwrap();
                let v: Vec<f32> = g[n + 2..n + 5].iter().map(|x| x.parse().unwrap()).collect();
                (
                    g[n][2..].parse().unwrap(),
                    (x.parse().unwrap(), y.parse().unwrap()),
                    [v[0], v[1], v[2], 0.0],
                )
            };
            for (k, tci) in [d3d::tci::CAMERASPACEPOSITION, d3d::tci::CAMERASPACENORMAL]
                .into_iter()
                .enumerate()
                .take(parts.len())
            {
                s.tss[0][d3d::tss::TEXCOORDINDEX] = tci;
                let (drawn, at, want) = values(parts[k]);
                assert_eq!(drawn, 1, "{line}");
                let (clip, got) = shade(&s, &[], &feed);
                assert!(close3(got, want), "{line}: part {k} {got:?} vs {want:?}");
                assert!(clip[3] > 0.0, "{line}: clip {clip:?}");
                let pixel = (
                    screen(clip[0] / clip[3], false),
                    screen(clip[1] / clip[3], true),
                );
                assert_eq!(pixel, at, "{line}: part {k} clip {clip:?}");
                // K-12c: an indexed blend projects with w = 1, every set P line included
                if idx == 1 {
                    assert_eq!(clip[3], 1.0, "{line}: part {k} clip {clip:?}");
                    indexed_p += usize::from(projective);
                }
                // K-11: with the switch off every mode is DISABLE, the record's vb=0 answer
                let unblended = match kind {
                    "b0" => line.to_string(),
                    "tween" => format!("B tween vb=0 factor=0.25 v={v} "),
                    _ => format!("B set={} XYZB3 vb=0 idx=0 v={v} ", field("set=")),
                };
                let reference = rec.lines().find(|l| l.starts_with(&unblended)).unwrap();
                let (_, _, want_off) = values(reference.split(" | nrm ").nth(k).unwrap());
                let off = State {
                    transforms: Transforms {
                        blend: None,
                        ..s.transforms
                    },
                    vertex: s.vertex,
                    lights: s.lights,
                    material: s.material,
                    textures: s.textures,
                    rs: s.rs,
                    tss: s.tss,
                };
                let got = shade(&off, &[], &feed).1;
                assert!(
                    close3(got, want_off),
                    "{line} off: part {k} {got:?} vs {want_off:?}"
                );
                checked += 1;
            }
        }
    }
    // per record: B0's 3 points, the 176 set lines and the 4 tween lines, two parts each
    assert_eq!(checked, 2 * (3 + 2 * (176 + 4)));
    // per record: set P's 24 indexed lines, two parts each
    assert_eq!(indexed_p, 2 * 24 * 2);
}

/// K-10c: a singular blend matrix (scale 0) gives finite constants: its normal term is 0 instead
/// of a division by a zero determinant.
#[test]
fn degenerate_bone_constants_are_finite() {
    let mut s = probe_state(false);
    s.rs[rs::LIGHTING] = 1;
    s.vertex.normal = true;
    s.transforms.blend = Some([scale(0.0), IDENTITY, [[0.0; 4]; 4]]);
    let c = vs_constants(&s.inputs());
    assert_eq!(c.len(), ff_vs::SIZE_BLEND as usize);
    assert!(c.iter().flatten().all(|x| x.is_finite()));
}

/// The CB_FF size a key's shader declares is the length of the constants its state uploads,
/// blended or not. An indexed shader declares every world matrix (K-12) and its state uploads
/// the filled slots only: INDEXED holds the last slot, which bounds the shader's index (`umin`).
#[test]
fn declared_size_matches_constants() {
    let mut g = Rng(0x0c9b_1e4d_0000_0002);
    let dims = [SamplerDim::None, SamplerDim::Tex2D];
    let worlds = vec![translate(3.0, 0.0); 8];
    let mut indexed = 0;
    for _ in 0..300 {
        let mut s = random_state(&mut g, &dims);
        if g.below(2) == 1 {
            s.transforms.blend = Some([translate(1.0, 2.0), scale(0.5), IDENTITY]);
        }
        s.rs[rs::VERTEXBLEND] = g.below(4);
        s.vertex.blend_weights = g.below(5) as u8;
        if g.below(2) == 1 {
            s.rs[rs::INDEXEDVERTEXBLENDENABLE] = 1;
            s.vertex.blend_indices = BlendIndices::Integer;
        }
        let mut i = s.inputs();
        i.more_worlds = &worlds[..g.below(9) as usize];
        let key = vs_key(&i);
        let dxbc = vs(&key);
        let c = vmmate_dxbc::Container::parse(&dxbc).unwrap();
        let prog = vmmate_dxbc::program::decode(c.program().unwrap()).unwrap();
        let declared = prog
            .iter()
            .filter(|i| i.op.name == "dcl_constant_buffer")
            .map(|i| &i.operands[0])
            .find(|o| o.indices[0].imm == u64::from(CB_FF))
            .map(|o| o.indices[1].imm)
            .expect("CB_FF declared");
        let c = vs_constants(&i);
        if key.indices == BlendIndices::None {
            assert_eq!(declared, c.len() as u64);
            continue;
        }
        indexed += 1;
        assert_eq!(declared, u64::from(ff_vs::SIZE_INDEXED));
        let (first, stride) = (
            ff_vs::INDEXED_MATRICES as usize,
            ff_vs::INDEXED_STRIDE as usize,
        );
        let slots = (c.len() - first) / stride;
        assert_eq!(c.len(), first + slots * stride);
        assert_eq!(c[ff_vs::INDEXED as usize][0].to_bits() as usize, slots - 1);
        assert!(c.len() <= declared as usize);
    }
    assert!(indexed > 30, "{indexed} indexed keys");
}

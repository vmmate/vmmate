//! Apps hand CreateVertexShader/CreatePixelShader arbitrary pointers: measuring,
//! parsing and translating mutated token streams must never panic, and whatever
//! translates must be accepted (or cleanly rejected) by the MSL translator.

// sm_common's draw harness (macOS) needs the rig module in scope
#[cfg(target_os = "macos")]
mod common;
mod sm_common;

use vmmate_d3d9::abi::{Fog, PsVariant, SamplerDim, Semantic, VsVariant};
use vmmate_d3d9::sm;

fn corpus() -> Vec<Vec<u32>> {
    [
        "vs_1_1; dcl_position v0; dcl_color v1; m4x4 oPos, v0, c0; mov a0.x, c8.x
         mov oD0, c[a0.x + 1]; expp oT0, c9.x; logp oT1, c9.y; mov oFog, c9.z",
        "vs_2_0; dcl_position v0; dcl_texcoord v1; defi i0, 3, 0, 1, 0; def c3, 1, 2, 3, 4
         mova a0.x, c1.x; mov r0, c[a0.x + 2]; loop aL, i0; add r0, r0, c[aL]; endloop
         sincos r1.xy, c0.x, c4, c5; sgn r2, c0, r3, r4; lit r3, c0; dst r4, c0, c1
         if b0; mov oT0, r0; else; mov oT0, r1; endif; mov oPos, v0; call l0; ret
         label l0; mov oD0, r2; ret",
        "vs_3_0; dcl_position v0; dcl_texcoord0 v1; dcl_position o0; dcl_texcoord0 o1
         dcl_texcoord1 o2.xy; dcl_texcoord2 o2.zw; dcl_2d s0; defi i0, 2, 0, 1, 0
         mov o0, v0; texldl r0, v1, s0; loop aL, i0; mov o[aL + 1], r0; endloop
         setp_gt p0, c0, c1; (p0) mov o1, c2; crs r1.xyz, c0, c1; nrm r2, r1",
        "ps_1_1; tex t0; tex t1; texcoord t2; texkill t3; mul_x2 r0, t0, v0
         cnd r0.a, r0.a, c0, c1; +mov r0.rgb, 1-t1_bx2",
        "ps_1_3; tex t0; texbem t1, t0; texm3x2pad t2, t0; texm3x2depth t3, t0
         texreg2ar t2, t1; mad_sat r0, t1, c0_bias, -c1",
        "ps_1_1; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3vspec t3, t0
         mov r0, t3",
        "ps_1_4; texld r0, t0_dz.xyz; texcrd r1.rgb, t1; bem r2.rg, r0, r1; phase
         texld r3, r2; texdepth r5; cnd r0, r1, r3, c0_x2",
        "ps_2_0; dcl t0.xy; dcl_centroid t1; dcl v0; dcl_2d s0; dcl_cube s1
         texld r0, t0, s0; texldp r1, t1, s1; texldb r2, t0, s0; cmp r0, r1, r2, c0
         dp2add r0.x, r1, r2, c0.x; texkill r0; mov oC0, r0; mov oC1, r1",
        "ps_2_x; dcl t0; dcl_volume s0; def c0, 1, 2, 3, 4; dsx r0, t0; dsy r1, t0
         texldd r2, t0, s0, r0, r1; setp_lt p0, r2, c0; (!p0.y) mov r2, c0
         rep i0; breakp p0.x; add r2, r2, c0; endrep; mov oC0, r2",
        "ps_3_0; dcl_texcoord0 v0; dcl_texcoord1 v1.xy; dcl_color v1.zw; dcl vPos.xy
         dcl vFace; dcl_2d s0; defi i0, 4, 0, 1, 0; mov r0, v0; loop aL, i0
         add r0, r0, c[aL + 3]; add r0, r0, v[aL]; breakc_gt r0.x, c0.x; endloop; if_ne vFace, c0.x
         mov r0.xy, vPos; endif; callnz l1, b2; mov oC0, r0; mov oDepth, r0.x; ret
         label l1; pow r0.w, r0.x, c1.y; ret",
    ]
    .iter()
    .map(|s| sm_common::asm(s))
    .collect()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(r: &mut Rng, t: &mut Vec<u32>) {
    for _ in 0..1 + r.below(4) {
        if t.is_empty() {
            t.push(r.next() as u32);
        }
        let len = t.len();
        match r.below(8) {
            0 => {
                let i = r.below(len);
                t[i] ^= 1 << r.below(32);
            }
            1 => {
                let i = r.below(len);
                t[i] = r.next() as u32;
            }
            2 => t.truncate(r.below(len + 1)),
            3 => {
                let i = r.below(len + 1);
                t.insert(i, r.next() as u32);
            }
            4 => {
                let i = r.below(len);
                // flip a field that matters: register type, number, length, opcode
                let mask = [0x7ff, 0x7000_1800, 0x0f00_0000, 0xffff, 0x00ff_0000][r.below(5)];
                t[i] ^= (r.next() as u32) & mask;
            }
            5 if len > 1 => {
                let i = r.below(len);
                t.remove(i);
            }
            6 => {
                let (a, b) = (r.below(len), r.below(len));
                t.swap(a, b);
            }
            _ => {
                let i = r.below(len);
                t[i] = [
                    0x0000_ffff,
                    0x8000_0000,
                    0xffff_ffff,
                    0xffff_0300,
                    0x0000_fffe,
                ][r.below(5)];
            }
        }
    }
}

fn variants(r: &mut Rng) -> (VsVariant, PsVariant) {
    let dims = [
        SamplerDim::None,
        SamplerDim::Tex2D,
        SamplerDim::Cube,
        SamplerDim::Volume,
    ];
    let mut ps = PsVariant {
        alpha_test: r.below(10) as u8,
        fog: [Fog::None, Fog::Vertex, Fog::Linear, Fog::Exp, Fog::Exp2][r.below(5)],
        flat: r.below(2) == 0,
        fog_w: r.below(2) == 0,
        fog_z: r.below(2) == 0,
        shadow: r.below(256) as u8,
        fill: (r.below(1 << 16) as u32) | (r.below(1 << 16) as u32) << 16,
        ..Default::default()
    };
    for d in &mut ps.sampler_dims {
        *d = dims[r.below(4)];
    }
    let vs = VsVariant {
        extra_outputs: (0..r.below(30))
            .map(|_| Semantic::new(r.below(16) as u8, r.below(16) as u8))
            .collect(),
        clip_planes: r.below(7) as u8,
        // integer vertex elements: inputs converted at entry (Source's UBYTE4/SHORT2 models)
        uint_inputs: r.below(1 << 16) as u16,
        sint_inputs: r.below(1 << 16) as u16,
    };
    (vs, ps)
}

#[test]
fn mutated_shaders_never_panic() {
    let corpus = corpus();
    // every corpus shader is valid as written
    for t in &corpus {
        let p = sm::parse(t).unwrap();
        let r = if p.is_vertex() {
            sm::translate_vs(&p, &VsVariant::default()).map(|x| x.0)
        } else {
            sm::translate_ps(&p, &PsVariant::default()).map(|x| x.0)
        };
        let bytes = r.unwrap_or_else(|e| panic!("{e}"));
        vmmate_dxbc::msl::translate(&bytes).unwrap_or_else(|e| panic!("{e}"));
    }
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut parsed, mut translated) = (0, 0);
    for n in 0..20000 {
        let mut t = corpus[n % corpus.len()].clone();
        mutate(&mut r, &mut t);
        let max = r.below(t.len() + 8);
        // measure never reads at or past `max`
        let m = sm::measure(
            |i| {
                assert!(i < max, "measure read token {i} with max {max}");
                t.get(i).copied().unwrap_or(0)
            },
            max,
        );
        if let Some(m) = m {
            assert!(m <= max);
        }
        let Ok(p) = sm::parse(&t) else { continue };
        parsed += 1;
        let _ = p.info();
        let (vv, pv) = variants(&mut r);
        let res = if p.is_vertex() {
            sm::translate_vs(&p, &vv)
        } else {
            sm::translate_ps(&p, &pv)
        };
        if let Ok((bytes, _)) = res {
            translated += 1;
            let _ = vmmate_dxbc::msl::translate(&bytes);
        }
    }
    eprintln!("parsed {parsed}, translated {translated} of 20000 mutants");
    assert!(
        translated > 100,
        "the mutations should leave many shaders valid"
    );
}

#[test]
fn garbage_never_panics() {
    let mut r = Rng(12345);
    for _ in 0..3000 {
        let len = r.below(64);
        let mut t: Vec<u32> = (0..len).map(|_| r.next() as u32).collect();
        if !t.is_empty() && r.below(2) == 0 {
            t[0] = [
                0xfffe_0101,
                0xfffe_0200,
                0xfffe_0300,
                0xffff_0104,
                0xffff_0200,
                0xffff_0300,
            ][r.below(6)];
        }
        let _ = sm::measure(|i| t.get(i).copied().unwrap_or(0), len);
        if let Ok(p) = sm::parse(&t) {
            let _ = sm::translate_vs(&p, &VsVariant::default());
            let _ = sm::translate_ps(&p, &PsVariant::default());
        }
    }
}

/// A relative read of the inputs (`v[aL]`) sees the raw registers, so a variant converting an
/// integer-fed input refuses the shader (the draw is skipped and logged) instead of reading the
/// integer bits as floats.
#[test]
fn relative_input_reads_refuse_integer_conversion() {
    let t = sm_common::asm(
        "vs_3_0; dcl_position v0; dcl_texcoord0 v1; dcl_position o0; dcl_texcoord0 o1
         defi i0, 1, 0, 1, 0; mov o0, v0; loop aL, i0; mov o1, v[aL]; endloop",
    );
    let p = sm::parse(&t).unwrap();
    assert!(sm::translate_vs(&p, &VsVariant::default()).is_ok());
    let v = VsVariant {
        uint_inputs: 1 << 1,
        ..VsVariant::default()
    };
    assert!(matches!(
        sm::translate_vs(&p, &v),
        Err(sm::Error::Unsupported(_))
    ));
}

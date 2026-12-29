//! docs/specs/d3d9-tables.md K-T, parts A and C of ffprobe's records: the generated fixed-function
//! shaders run on the evaluator with ffprobe's inputs (ffprobe.c `sweep`, `premodulate`, `rhw`).
//! Part A compares each stage case's pixel with build A's record (K-2, K-3, K-5, K-6; WARP's
//! differing answers are not the rules), and step A4 (K-4) with Microsoft's definition, which
//! Windows' record follows for colour. Part C checks K-16 and K-17 on the vertex shader's clip
//! positions with perspective-correct interpolation.

use std::collections::HashMap;
use vmmate_d3d9::abi::{CB_FF, CB_VMM, Fog, SamplerDim, ps_vmm, vs_vmm};
use vmmate_d3d9::ff::d3d::{self, rs, ta, top, tss};
use vmmate_d3d9::ff::*;

#[path = "ff_eval.rs"]
mod eval;
#[path = "ff_random.rs"]
mod random;
use random::State;

const BUILD_A: &str = include_str!("../../../docs/specs/probes/ff/records/A-ffprobe2-32.txt");
const WINDOWS: &str =
    include_str!("../../../docs/specs/probes/ff/records/WIN-ffprobe3-x64-x86_64.txt");

const DIFFUSE: u32 = 0x8040_2010;
const SPECULAR: u32 = 0x1020_4080;
const WHITE: u32 = 0xffff_ffff;
const GREY: u32 = 0x8080_8080;

/// ffprobe's device state before part A (lighting, z and fog off, texture factor
/// 0x20406080) and `reset_stages`: stage 0 SELECTARG1(DIFFUSE), the others disabled, ARG0 and
/// ARG2 CURRENT, ARG1 DIFFUSE.
fn probe_state() -> State {
    let mut rsv = d3d::default_render_states();
    rsv[rs::LIGHTING] = 0;
    rsv[rs::TEXTUREFACTOR] = 0x2040_6080;
    rsv[rs::SPECULARENABLE] = 0;
    rsv[rs::FOGENABLE] = 0;
    let mut st = d3d::default_stage_states();
    for (s, t) in st.iter_mut().enumerate() {
        let op = if s == 0 {
            top::SELECTARG1
        } else {
            top::DISABLE
        };
        t[tss::COLOROP] = op;
        t[tss::ALPHAOP] = op;
        t[tss::COLORARG0] = ta::CURRENT;
        t[tss::ALPHAARG0] = ta::CURRENT;
        t[tss::COLORARG1] = ta::DIFFUSE;
        t[tss::ALPHAARG1] = ta::DIFFUSE;
        t[tss::COLORARG2] = ta::CURRENT;
        t[tss::ALPHAARG2] = ta::CURRENT;
        t[tss::RESULTARG] = ta::CURRENT;
        t[tss::TEXCOORDINDEX] = 0;
        t[tss::TEXTURETRANSFORMFLAGS] = 0;
    }
    let mut texcoords = [0; 8];
    texcoords[0] = 2;
    State {
        rs: rsv,
        tss: st,
        vertex: VertexInputs {
            position: Position::Transformed,
            diffuse: true,
            specular: true,
            texcoords,
            ..Default::default()
        },
        textures: [SamplerDim::None; 8],
        transforms: Transforms::default(),
        material: Material::default(),
        lights: [None; 8],
    }
}

/// ffprobe's `stage`: one stage's colour (`alpha` false) or alpha operation and arguments.
fn stage(s: &mut State, n: usize, alpha: bool, op: u32, a: [u32; 3]) {
    let t = &mut s.tss[n];
    if alpha {
        (
            t[tss::ALPHAOP],
            t[tss::ALPHAARG0],
            t[tss::ALPHAARG1],
            t[tss::ALPHAARG2],
        ) = (op, a[0], a[1], a[2]);
    } else {
        (
            t[tss::COLOROP],
            t[tss::COLORARG0],
            t[tss::COLORARG1],
            t[tss::COLORARG2],
        ) = (op, a[0], a[1], a[2]);
    }
}

/// The pixel the generated pixel shader writes for the state, `textures` the 1 x 1 textures by
/// stage, as an A8R8G8B8 value.
fn pixel(s: &mut State, textures: &[(usize, u32)]) -> u32 {
    let mut tex = HashMap::new();
    for &(n, c) in textures {
        s.textures[n] = SamplerDim::Tex2D;
        tex.insert(n as u64, d3d::color(c));
    }
    let i = s.inputs();
    let key = ps_key(&i, 0, Fog::None);
    let dxbc = ps(&key);
    vmmate_dxbc::msl::translate(&dxbc).unwrap();
    let mut c = vec![[0.0; 4]; ps_vmm::SIZE as usize];
    ps_constants(&i, &mut c);
    let inputs = HashMap::from([
        (1, d3d::color(DIFFUSE)),
        (2, d3d::color(SPECULAR)),
        (3, [0.5, 0.5, 0.0, 1.0]),
    ]);
    let (o, _) = eval::run_with(&dxbc, &inputs, &HashMap::from([(CB_VMM, c)]), &tex);
    let b = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u32;
    let p = o[&0];
    b(p[3]) << 24 | b(p[0]) << 16 | b(p[1]) << 8 | b(p[2])
}

fn near(a: u32, b: u32) -> bool {
    (0..4).all(|k| ((a >> (8 * k)) & 0xff).abs_diff((b >> (8 * k)) & 0xff) <= 1)
}

/// Steps A1, A2, A3 and A6 (every operation, colour and alpha, layouts L1 to L4; PREMODULATE as
/// K-4 says): stage 0 (A1,
/// A2) or stage 1 (A3, A6) runs the operation with no texture, the other channel group
/// SELECTARG1(DIFFUSE); A2 adds a white texture at stage 1, which selects CURRENT; A6's stage 0
/// selects the texture factor, so CURRENT differs from DIFFUSE.
#[test]
fn ffprobe_part_a_stage_records() {
    let layout = |l: &str| match l {
        "L1" => [ta::TFACTOR, ta::TEXTURE, ta::DIFFUSE],
        "L2" => [ta::TFACTOR, ta::DIFFUSE, ta::TEXTURE],
        "L3" => [ta::TEXTURE, ta::DIFFUSE, ta::TFACTOR],
        _ => [ta::SPECULAR, ta::DIFFUSE, ta::TFACTOR],
    };
    let mut checked = 0;
    for line in BUILD_A.lines().filter(|l| {
        ["A1 ", "A2 ", "A3 ", "A6 "]
            .iter()
            .any(|p| l.starts_with(p))
    }) {
        let f: Vec<&str> = line.split_whitespace().collect();
        let step: u32 = f[0][1..].parse().unwrap();
        let alpha = f[2] == "alpha";
        let op: u32 = f[4].strip_prefix("op=").unwrap().parse().unwrap();
        // K-4 changes build A's PREMODULATE (MODULATE there): it uses and outputs arg1 only, so
        // every layout gives the pixel of SELECTARG1 (K-2 for L1's TEXTURE in arg1; L2's in arg2
        // changes nothing; no stage after it has a texture but A2's white one)
        let record = if op == top::PREMODULATE {
            let at = format!("{} {} {} {} op=2 ", f[0], f[1], f[2], f[3]);
            BUILD_A.lines().find(|l| l.starts_with(&at)).unwrap()
        } else {
            line
        };
        let want = u32::from_str_radix(record.rsplit("px=").next().unwrap(), 16).unwrap();
        let n = usize::from(step >= 3);
        let mut s = probe_state();
        if step == 6 {
            let factor = [ta::CURRENT, ta::TFACTOR, ta::CURRENT];
            stage(&mut s, 0, false, top::SELECTARG1, factor);
            stage(&mut s, 0, true, top::SELECTARG1, factor);
        }
        let diffuse = [ta::CURRENT, ta::DIFFUSE, ta::CURRENT];
        if n == 1 {
            stage(&mut s, 1, false, top::SELECTARG1, diffuse);
            stage(&mut s, 1, true, top::SELECTARG1, diffuse);
        }
        stage(&mut s, n, !alpha, top::SELECTARG1, diffuse);
        stage(&mut s, n, alpha, op, layout(f[3]));
        let mut textures = vec![];
        if step == 2 {
            textures.push((1, WHITE));
            let current = [ta::CURRENT; 3];
            stage(&mut s, 1, false, top::SELECTARG1, current);
            stage(&mut s, 1, true, top::SELECTARG1, current);
        }
        let got = pixel(&mut s, &textures);
        assert!(near(got, want), "{line}: {got:08x}");
        checked += 1;
    }
    assert_eq!(checked, 4 * 160);
}

/// Step A4 (K-4): PREMODULATE outputs arg1, and a texture at the next stage premultiplies that
/// stage's CURRENT, colour and alpha, by its texel (grey 0x80808080 textures). Windows' record
/// gives the colours (WARP agrees with Microsoft there); the alpha is the rule's, CURRENT's 0x80
/// times the grey texel where stage 1 premultiplies (WARP's replacement by the texture is not the
/// rule).
#[test]
fn ffprobe_part_a_premodulate_records() {
    let cases: [(&str, u32, u32, u32, bool, bool, u32); 6] = [
        (
            "A4a",
            top::PREMODULATE,
            ta::TEXTURE,
            top::MODULATE,
            true,
            true,
            0x40,
        ),
        (
            "A4b",
            top::MODULATE,
            ta::TEXTURE,
            top::MODULATE,
            true,
            true,
            0x80,
        ),
        (
            "A4c",
            top::PREMODULATE,
            ta::TEXTURE,
            top::SELECTARG1,
            true,
            true,
            0x40,
        ),
        (
            "A4d",
            top::PREMODULATE,
            ta::DIFFUSE,
            top::SELECTARG1,
            false,
            true,
            0x40,
        ),
        (
            "A4e",
            top::PREMODULATE,
            ta::TEXTURE,
            top::SELECTARG1,
            true,
            false,
            0x80,
        ),
        (
            "A4f",
            top::PREMODULATE,
            ta::TEXTURE,
            top::DISABLE,
            true,
            true,
            0x80,
        ),
    ];
    for (tag, op0, a1, op1, tex0, tex1, alpha) in cases {
        let line = WINDOWS.lines().find(|l| l.starts_with(tag)).unwrap();
        let want = u32::from_str_radix(line.rsplit("px=").next().unwrap(), 16).unwrap();
        let mut s = probe_state();
        let mut textures = vec![];
        if tex0 {
            textures.push((0, GREY));
        }
        if tex1 {
            textures.push((1, GREY));
        }
        stage(&mut s, 0, false, op0, [ta::CURRENT, a1, ta::DIFFUSE]);
        stage(
            &mut s,
            0,
            true,
            top::SELECTARG1,
            [ta::CURRENT, ta::DIFFUSE, ta::CURRENT],
        );
        let a1 = if op1 == top::MODULATE {
            ta::TEXTURE
        } else {
            ta::CURRENT
        };
        stage(&mut s, 1, false, op1, [ta::CURRENT, a1, ta::CURRENT]);
        if op1 != top::DISABLE {
            stage(&mut s, 1, true, top::SELECTARG1, [ta::CURRENT; 3]);
        }
        let got = pixel(&mut s, &textures);
        assert!(near(got & 0xff_ffff, want & 0xff_ffff), "{line}: {got:08x}");
        assert!(near(got >> 24, alpha), "{tag}: alpha {got:08x}");
    }
}

/// K-3: BUMPENVMAP and BUMPENVMAPLUMINANCE at a stage with no texture give CURRENT, written to
/// the stage's result register (TEMP here, which stage 1 selects); K-5: as alpha operations they
/// give CURRENT's alpha.
#[test]
fn untextured_bump_operations_give_current() {
    for op in [top::BUMPENVMAP, top::BUMPENVMAPLUMINANCE] {
        let mut s = probe_state();
        stage(
            &mut s,
            0,
            false,
            op,
            [ta::CURRENT, ta::DIFFUSE, ta::TFACTOR],
        );
        stage(&mut s, 0, true, op, [ta::CURRENT, ta::DIFFUSE, ta::TFACTOR]);
        s.tss[0][tss::RESULTARG] = ta::TEMP;
        stage(
            &mut s,
            1,
            false,
            top::SELECTARG1,
            [ta::CURRENT, ta::TEMP, ta::CURRENT],
        );
        stage(
            &mut s,
            1,
            true,
            top::SELECTARG1,
            [ta::CURRENT, ta::TEMP, ta::CURRENT],
        );
        let got = pixel(&mut s, &[(1, WHITE)]);
        assert!(near(got, DIFFUSE), "op {op}: {got:08x}");
    }
}

/// Part C, a pre-transformed vertex through the generated vertex shader (100 x 100 viewport):
/// its pixel position and perspective weight 1 / w, and TEXCOORD0.
fn transformed(p: [f32; 4], uv: [f32; 2]) -> ([f32; 2], f32, [f32; 2]) {
    let mut s = probe_state();
    s.vertex.diffuse = false;
    s.vertex.specular = false;
    let mut i = s.inputs();
    i.viewport = [0.0, 0.0, 100.0, 100.0];
    let dxbc = vs(&vs_key(&i));
    let c = HashMap::from([
        (CB_FF, vs_constants(&i)),
        (CB_VMM, vec![[0.0; 4]; vs_vmm::SIZE as usize]),
    ]);
    let inputs = HashMap::from([(0, p), (4, [uv[0], uv[1], 0.0, 1.0])]);
    let (o, _) = eval::run(&dxbc, &inputs, &c);
    let clip = o[&0];
    let ndc = [clip[0] / clip[3], clip[1] / clip[3]];
    let at = [(ndc[0] + 1.0) * 50.0, (1.0 - ndc[1]) * 50.0];
    (at, 1.0 / clip[3], [o[&3][0], o[&3][1]])
}

/// K-16: an rhw of 0 counts as 1, so the vertex lands where rhw 1 puts it with the weight 1 and
/// the same coordinate. We read -0 as an rhw of 0 too (it compares equal to 0).
#[test]
fn k16_rhw_zero_is_weighted_as_one() {
    let one = transformed([40.0, 60.0, 0.5, 1.0], [0.25, 0.75]);
    for rhw in [0.0f32, -0.0] {
        let got = transformed([40.0, 60.0, 0.5, rhw], [0.25, 0.75]);
        assert_eq!(got, one, "rhw {rhw}");
        assert_eq!(got.1, 1.0, "rhw {rhw}");
    }
    let at = transformed([40.0, 60.0, 0.5, 2.0], [0.25, 0.75]);
    assert!((at.0[0] - 40.0).abs() < 1e-3 && (at.0[1] - 60.0).abs() < 1e-3 && at.1 == 2.0);
}

/// K-16, K-17: a point lands at its x and y for every rhw (0 counting as 1) and a negative rhw
/// is clipped (w < 0); the triangle (10, 10), (90, 10), (10, 90) with rhw 1, 1 and r3 covers
/// 3,240 pixels for r3 = 1, 4 and 0 and interpolates with rhw as the weight ((0.1429, 0.5714) at
/// (30, 30) for 4); with r3 = -1 (K-17, build A) the clipped triangle leaves (30, 30) and draws
/// (10, 0) with the coordinate (0, 0.1).
#[test]
fn ffprobe_part_c_pretransformed_records() {
    for line in BUILD_A.lines().filter(|l| l.starts_with("C point")) {
        let rhw: f32 = line.split_whitespace().nth(2).unwrap()[4..]
            .parse()
            .unwrap();
        let drawn = line.contains(" n=1 ");
        let (at, weight, uv) = transformed([40.0, 60.0, 0.5, rhw], [0.25, 0.75]);
        assert_eq!(weight > 0.0, drawn, "{line}");
        if drawn {
            assert!(
                (at[0] - 40.0).abs() < 1e-3 && (at[1] - 60.0).abs() < 1e-3,
                "{line}: {at:?}"
            );
            assert_eq!(uv, [0.25, 0.75]);
        }
    }
    let mut checked = 0;
    for line in BUILD_A.lines().filter(|l| l.starts_with("C triangle")) {
        let r3: f32 = line.split_whitespace().nth(2).unwrap()[5..]
            .parse()
            .unwrap();
        let v = [
            transformed([10.0, 10.0, 0.5, 1.0], [0.0, 0.0]),
            transformed([90.0, 10.0, 0.5, 1.0], [1.0, 0.0]),
            transformed([10.0, 90.0, 0.5, r3], [0.0, 1.0]),
        ];
        // perspective-correct interpolation at a pixel: screen barycentrics l, clip-space weights
        // l / w; inside the clipped triangle when every weight is >= 0 (the hypotenuse, a right
        // and bottom edge, excluded)
        let sample = |x: f32, y: f32| -> Option<[f32; 2]> {
            let [a, b, c] = [v[0].0, v[1].0, v[2].0];
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1]);
            let l1 = ((x - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (y - a[1])) / area;
            let l2 = ((b[0] - a[0]) * (y - a[1]) - (x - a[0]) * (b[1] - a[1])) / area;
            let l = [1.0 - l1 - l2, l1, l2];
            let w: [f32; 3] = std::array::from_fn(|k| l[k] * v[k].1);
            let sum: f32 = w.iter().sum();
            let inside = sum > 0.0 && w[0] / sum > 1e-6 && w[1] >= 0.0 && w[2] >= 0.0;
            inside.then(|| {
                std::array::from_fn(|k| (0..3).map(|j| w[j] * v[j].2[k]).sum::<f32>() / sum)
            })
        };
        let f: Vec<&str> = line.split_whitespace().collect();
        let count: usize = f[4][2..].parse().unwrap();
        let px: Vec<f32> = line
            .rsplit("px30,30=")
            .next()
            .unwrap()
            .split_whitespace()
            .map(|x| x.parse().unwrap())
            .collect();
        let at30 = sample(30.0, 30.0);
        if r3 >= 0.0 {
            let n = (0..100)
                .flat_map(|y| (0..100).map(move |x| (x, y)))
                .filter(|&(x, y)| sample(x as f32, y as f32).is_some())
                .count();
            assert_eq!(n, count, "{line}");
            let uv = at30.unwrap();
            assert!(
                (uv[0] - px[0]).abs() < 2e-4 && (uv[1] - px[1]).abs() < 2e-4,
                "{line}: {uv:?}"
            );
        } else {
            assert_eq!(at30, None, "{line}");
            let first: Vec<u32> = f[5][3..].split(',').map(|x| x.parse().unwrap()).collect();
            let uv = sample(first[0] as f32, first[1] as f32).unwrap_or_else(|| panic!("{line}"));
            assert!(
                (uv[0] - f[6].parse::<f32>().unwrap()).abs() < 2e-4,
                "{line}: {uv:?}"
            );
            assert!(
                (uv[1] - f[7].parse::<f32>().unwrap()).abs() < 2e-4,
                "{line}: {uv:?}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 4);
}

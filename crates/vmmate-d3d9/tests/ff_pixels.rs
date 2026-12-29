//! Fixed-function pixel tests: generated shaders drawn by the Metal executor, checked
//! against values computed here from the D3D9 formulas.
#![cfg(target_os = "macos")]

mod common;
#[path = "ff_random.rs"]
mod random;

use common::*;
use vmmate_d3d9::abi::{Fog, SamplerDim, ps_vmm, usage, usage_name, vs_vmm};
use vmmate_d3d9::ff::d3d::{self, fog, light, rs, ta, tci, top, tss, ttff};
use vmmate_d3d9::ff::*;

const SIZE: u32 = 16;

#[derive(Clone, Copy, Default)]
struct V {
    pos: [f32; 4],
    normal: [f32; 3],
    diffuse: [f32; 4],
    specular: [f32; 4],
    tex: [[f32; 4]; 2],
}

struct Scene {
    rs: [u32; 256],
    tss: [[u32; 33]; 8],
    vertex: VertexInputs,
    textures: Vec<(u32, u32, u32, Vec<[u8; 4]>)>, // stage, width, height, RGBA texels
    transforms: Transforms,
    material: Material,
    lights: [Option<Light>; 8],
    verts: Vec<V>,
    alpha_test: u8,
    fog: Fog,
    /// ps_vmm ALPHA_REF.x, FOG_COLOR, FOG_PARAMS
    alpha_ref: f32,
    fog_color: [f32; 4],
    fog_params: [f32; 4],
}

impl Scene {
    fn new(position: Position) -> Scene {
        let mut rsv = d3d::default_render_states();
        rsv[rs::LIGHTING] = 0;
        Scene {
            rs: rsv,
            tss: d3d::default_stage_states(),
            vertex: VertexInputs {
                position,
                diffuse: true,
                ..Default::default()
            },
            textures: Vec::new(),
            transforms: Transforms::default(),
            material: Material::default(),
            lights: [None; 8],
            verts: Vec::new(),
            alpha_test: 0,
            fog: Fog::None,
            alpha_ref: 0.0,
            fog_color: [0.0; 4],
            fog_params: [0.0; 4],
        }
    }

    /// Two triangles over the pixel/clip rectangle (x0, y0)-(x1, y1), `f` fills the rest.
    #[allow(
        clippy::too_many_arguments,
        reason = "a test helper: rectangle corners, depth, w and the vertex filler"
    )]
    fn quad(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        z: f32,
        w: f32,
        f: impl Fn(&mut V, f32, f32),
    ) {
        let c = [
            (x0, y0, 0.0, 0.0),
            (x1, y0, 1.0, 0.0),
            (x0, y1, 0.0, 1.0),
            (x1, y1, 1.0, 1.0),
        ];
        for k in [0, 1, 2, 2, 1, 3] {
            let (x, y, u, v) = c[k];
            let mut vx = V {
                pos: [x, y, z, w],
                diffuse: [1.0; 4],
                ..Default::default()
            };
            f(&mut vx, u, v);
            self.verts.push(vx);
        }
    }

    fn inputs(&self) -> FfInputs<'_> {
        let mut textures = [SamplerDim::None; 8];
        for t in &self.textures {
            textures[t.0 as usize] = SamplerDim::Tex2D;
        }
        FfInputs {
            rs: &self.rs,
            tss: &self.tss,
            vertex: self.vertex,
            textures,
            transforms: &self.transforms,
            material: &self.material,
            lights: &self.lights,
            viewport: [0.0, 0.0, SIZE as f32, SIZE as f32],
            more_worlds: &[],
            max_point_size: vmmate_d3d9::ff::max_point_size(false),
        }
    }

    fn run(&self) -> Image {
        let i = self.inputs();
        let vk = vs_key(&i);
        let pk = ps_key(&i, self.alpha_test, self.fog);
        let mut d = Draw::new(vs(&vk), ps(&pk));
        d.size = SIZE;
        d.clear = [0.0, 0.0, 0.0, 0.0];
        // vertex layout: pos 0, normal 16, color0 32, color1 48, texcoord n 64 + 16 n
        for s in vk.inputs() {
            let off = match (s.usage, s.index) {
                (usage::POSITION | usage::POSITIONT, _) => 0,
                (usage::NORMAL, _) => 16,
                (usage::COLOR, n) => 32 + 16 * u32::from(n),
                (_, n) => 64 + 16 * u32::from(n),
            };
            d.elems.push(Elem(
                usage_name(s.usage),
                u32::from(s.index),
                DXGI_R32G32B32A32_FLOAT,
                off,
            ));
        }
        d.stride = 96;
        let mut data = Vec::new();
        for v in &self.verts {
            data.extend_from_slice(&v.pos);
            data.extend_from_slice(&[v.normal[0], v.normal[1], v.normal[2], 0.0]);
            data.extend_from_slice(&v.diffuse);
            data.extend_from_slice(&v.specular);
            data.extend_from_slice(&v.tex[0]);
            data.extend_from_slice(&v.tex[1]);
        }
        d.vertices = floats(&data);
        d.vertex_count = self.verts.len() as u32;
        let flat = |r: &[[f32; 4]]| floats(&r.iter().flatten().copied().collect::<Vec<_>>());
        let fix = [[1.0 / SIZE as f32, -1.0 / SIZE as f32, 0.0, 0.0]; vs_vmm::SIZE as usize];
        d.vs_cbs = vec![(2, flat(&fix)), (3, flat(&vs_constants(&i)))];
        let mut p = vec![[0.0f32; 4]; ps_vmm::SIZE as usize];
        ps_constants(&i, &mut p);
        p[ps_vmm::ALPHA_REF as usize] = [self.alpha_ref; 4];
        p[ps_vmm::FOG_COLOR as usize] = self.fog_color;
        p[ps_vmm::FOG_PARAMS as usize] = self.fog_params;
        d.ps_cbs = vec![(2, flat(&p))];
        for (stage, w, h, texels) in &self.textures {
            d.textures.push(Tex {
                slot: *stage,
                format: DXGI_R8G8B8A8_UNORM,
                width: *w,
                height: *h,
                pixels: texels.iter().flatten().copied().collect(),
                filter: 0,
                address: 3,
            });
        }
        let (img, errors) = d.run();
        assert_eq!(errors, vec![]);
        img
    }
}

fn u8c(c: [u8; 4]) -> [f32; 4] {
    c.map(|x| f32::from(x) / 255.0)
}

fn check(img: &Image, x: u32, y: u32, want: [f32; 4], tol: u8) {
    let got = img.px(x, y);
    assert!(
        near(got, unorm(want), tol),
        "pixel ({x},{y}) = {got:?}, want {:?} ({want:?})",
        unorm(want)
    );
}

fn mulv(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    std::array::from_fn(|k| a[k] * b[k])
}

/// SDL2's renderer: XYZ | DIFFUSE | TEX1, identity world/view, ortho projection, stage 0
/// MODULATE(TEXTURE, DIFFUSE) colour and alpha, stage 1 DISABLE, vertices offset by
/// -0.5 by SDL itself, point filtering.
fn sdl2_scene(texture: bool) -> (Scene, [[u8; 4]; 4], [f32; 4]) {
    let mut s = Scene::new(Position::Xyz);
    s.vertex.texcoords[0] = 2;
    let w = SIZE as f32;
    s.transforms.projection = [
        [2.0 / w, 0.0, 0.0, 0.0],
        [0.0, -2.0 / w, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [-1.0, 1.0, 0.0, 1.0],
    ];
    for st in [tss::COLOROP, tss::ALPHAOP] {
        s.tss[0][st] = top::MODULATE;
    }
    s.tss[0][tss::COLORARG1] = ta::TEXTURE;
    s.tss[0][tss::COLORARG2] = ta::DIFFUSE;
    s.tss[0][tss::ALPHAARG1] = ta::TEXTURE;
    s.tss[0][tss::ALPHAARG2] = ta::DIFFUSE;
    let texels = [
        [255, 0, 0, 255],
        [0, 255, 0, 128],
        [0, 0, 255, 255],
        [255, 255, 255, 64],
    ];
    if texture {
        s.textures.push((0, 2, 2, texels.to_vec()));
    }
    let diffuse = [1.0, 0.6, 0.4, 0.8];
    s.quad(-0.5, -0.5, 7.5, 7.5, 0.0, 1.0, |v, u, t| {
        v.diffuse = diffuse;
        v.tex[0] = [u, t, 0.0, 1.0];
    });
    (s, texels, diffuse)
}

#[test]
fn sdl2_textured_quad_is_texel_times_diffuse_at_exact_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    let (s, texels, diffuse) = sdl2_scene(true);
    let img = s.run();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let want = if x < 8 && y < 8 {
                let t = texels[(y / 4 * 2 + x / 4) as usize];
                mulv(u8c(t), diffuse)
            } else {
                [0.0; 4]
            };
            check(&img, x, y, want, 1);
        }
    }
}

#[test]
fn sdl2_untextured_quad_is_diffuse() {
    vmmate_gpulock::gpu_test_guard!();
    let (s, _, diffuse) = sdl2_scene(false);
    let img = s.run();
    for (x, y) in [(0, 0), (7, 7), (3, 5)] {
        check(&img, x, y, diffuse, 1);
    }
    check(&img, 8, 8, [0.0; 4], 0);
}

#[test]
fn xyzrhw_quads_cover_exact_pixel_rectangles() {
    vmmate_gpulock::gpu_test_guard!();
    for rhw in [1.0, 0.25] {
        let mut s = Scene::new(Position::Transformed);
        let c = [0.2, 0.4, 0.6, 1.0];
        s.quad(2.0, 3.0, 6.0, 9.0, 0.5, rhw, |v, _, _| v.diffuse = c);
        let img = s.run();
        for y in 0..SIZE {
            for x in 0..SIZE {
                let inside = (2..6).contains(&x) && (3..9).contains(&y);
                check(&img, x, y, if inside { c } else { [0.0; 4] }, 1);
            }
        }
    }
}

/// A full-target transformed quad with constant inputs, for the stage tests.
fn stage_scene() -> Scene {
    let mut s = Scene::new(Position::Transformed);
    s.vertex.specular = true;
    s.vertex.texcoords[0] = 2;
    s.vertex.texcoords[1] = 2;
    s.rs[rs::TEXTUREFACTOR] = 0x80_30_c0_60; // a 0x80 r 0x30 g 0xc0 b 0x60
    s.tss[0][tss::CONSTANT] = 0x40_a0_20_e0;
    s.quad(0.0, 0.0, SIZE as f32, SIZE as f32, 0.5, 1.0, |v, _, _| {
        v.diffuse = DIFFUSE;
        v.specular = SPECULAR;
        v.tex = [[0.5, 0.5, 0.0, 1.0]; 2];
    });
    s.textures.push((0, 1, 1, vec![TEXEL]));
    s
}

const DIFFUSE: [f32; 4] = [0.8, 0.3, 0.5, 0.6];
const SPECULAR: [f32; 4] = [0.1, 0.7, 0.25, 0.35];
const TEXEL: [u8; 4] = [51, 204, 153, 102];

/// D3D9's texture operation on one channel set, evaluated on full vectors.
fn top_ref(op: u32, a0: [f32; 4], a1: [f32; 4], a2: [f32; 4], f: &Factors) -> [f32; 4] {
    let m =
        |g: &dyn Fn(usize) -> f32| -> [f32; 4] { std::array::from_fn(|k| g(k).clamp(0.0, 1.0)) };
    match op {
        top::SELECTARG1 | top::PREMODULATE => m(&|k| a1[k]),
        top::SELECTARG2 => m(&|k| a2[k]),
        top::MODULATE => m(&|k| a1[k] * a2[k]),
        top::MODULATE2X => m(&|k| 2.0 * a1[k] * a2[k]),
        top::MODULATE4X => m(&|k| 4.0 * a1[k] * a2[k]),
        top::ADD => m(&|k| a1[k] + a2[k]),
        top::ADDSIGNED => m(&|k| a1[k] + a2[k] - 0.5),
        top::ADDSIGNED2X => m(&|k| 2.0 * (a1[k] + a2[k] - 0.5)),
        top::SUBTRACT => m(&|k| a1[k] - a2[k]),
        top::ADDSMOOTH => m(&|k| a1[k] + a2[k] * (1.0 - a1[k])),
        top::BLENDDIFFUSEALPHA => m(&|k| a1[k] * f.diffuse_a + a2[k] * (1.0 - f.diffuse_a)),
        top::BLENDTEXTUREALPHA => m(&|k| a1[k] * f.tex_a + a2[k] * (1.0 - f.tex_a)),
        top::BLENDFACTORALPHA => m(&|k| a1[k] * f.factor_a + a2[k] * (1.0 - f.factor_a)),
        top::BLENDCURRENTALPHA => m(&|k| a1[k] * f.current_a + a2[k] * (1.0 - f.current_a)),
        top::BLENDTEXTUREALPHAPM => m(&|k| a1[k] + a2[k] * (1.0 - f.tex_a)),
        top::MODULATEALPHA_ADDCOLOR => m(&|k| a1[k] + a1[3] * a2[k]),
        top::MODULATECOLOR_ADDALPHA => m(&|k| a1[k] * a2[k] + a1[3]),
        top::MODULATEINVALPHA_ADDCOLOR => m(&|k| a1[k] + (1.0 - a1[3]) * a2[k]),
        top::MODULATEINVCOLOR_ADDALPHA => m(&|k| (1.0 - a1[k]) * a2[k] + a1[3]),
        top::DOTPRODUCT3 => {
            let d: f32 = (0..3).map(|k| (a1[k] - 0.5) * (a2[k] - 0.5)).sum();
            m(&|_| 4.0 * d)
        }
        top::MULTIPLYADD => m(&|k| a0[k] + a1[k] * a2[k]),
        top::LERP => m(&|k| a0[k] * a1[k] + (1.0 - a0[k]) * a2[k]),
        _ => panic!("op {op}"),
    }
}

struct Factors {
    diffuse_a: f32,
    tex_a: f32,
    factor_a: f32,
    current_a: f32,
}

fn arg_ref(a: u32, s: &Scene) -> [f32; 4] {
    let tfactor = d3d::color(s.rs[rs::TEXTUREFACTOR]);
    let v = match a & ta::SELECTMASK {
        ta::DIFFUSE | ta::CURRENT => DIFFUSE,
        ta::TEXTURE => u8c(TEXEL),
        ta::TFACTOR => tfactor,
        ta::SPECULAR => SPECULAR,
        ta::TEMP => [0.0; 4],
        ta::CONSTANT => d3d::color(s.tss[0][tss::CONSTANT]),
        _ => unreachable!(),
    };
    let v = if a & ta::COMPLEMENT != 0 {
        v.map(|x| 1.0 - x)
    } else {
        v
    };
    if a & ta::ALPHAREPLICATE != 0 {
        [v[3]; 4]
    } else {
        v
    }
}

#[test]
fn every_texture_op_matches_the_d3d9_formula() {
    vmmate_gpulock::gpu_test_guard!();
    let ops = [
        top::SELECTARG1,
        top::SELECTARG2,
        top::MODULATE,
        top::MODULATE2X,
        top::MODULATE4X,
        top::ADD,
        top::ADDSIGNED,
        top::ADDSIGNED2X,
        top::SUBTRACT,
        top::ADDSMOOTH,
        top::BLENDDIFFUSEALPHA,
        top::BLENDTEXTUREALPHA,
        top::BLENDFACTORALPHA,
        top::BLENDTEXTUREALPHAPM,
        top::BLENDCURRENTALPHA,
        top::PREMODULATE,
        top::MODULATEALPHA_ADDCOLOR,
        top::MODULATECOLOR_ADDALPHA,
        top::MODULATEINVALPHA_ADDCOLOR,
        top::MODULATEINVCOLOR_ADDALPHA,
        top::DOTPRODUCT3,
        top::MULTIPLYADD,
        top::LERP,
    ];
    let f = Factors {
        diffuse_a: DIFFUSE[3],
        tex_a: u8c(TEXEL)[3],
        factor_a: d3d::color(0x80_30_c0_60)[3],
        current_a: DIFFUSE[3],
    };
    // (arg0, arg1, arg2) triples exercising every source and both modifiers
    let args = [
        (ta::DIFFUSE, ta::TEXTURE, ta::DIFFUSE),
        (
            ta::TEXTURE | ta::COMPLEMENT,
            ta::TFACTOR,
            ta::SPECULAR | ta::ALPHAREPLICATE,
        ),
        (ta::CONSTANT, ta::SPECULAR | ta::COMPLEMENT, ta::CURRENT),
        (
            ta::TFACTOR | ta::ALPHAREPLICATE,
            ta::CONSTANT | ta::COMPLEMENT | ta::ALPHAREPLICATE,
            ta::TEXTURE,
        ),
    ];
    for &op in &ops {
        for (n, &(x0, x1, x2)) in args.iter().enumerate() {
            let mut s = stage_scene();
            // alpha op: a different op/args mix so colour and alpha are separate
            let aop = if op == top::SELECTARG1 {
                top::MODULATE
            } else {
                top::SELECTARG1
            };
            let st = &mut s.tss[0];
            st[tss::COLOROP] = op;
            st[tss::COLORARG0] = x0;
            st[tss::COLORARG1] = x1;
            st[tss::COLORARG2] = x2;
            st[tss::ALPHAOP] = aop;
            st[tss::ALPHAARG1] = x2 & !ta::ALPHAREPLICATE;
            st[tss::ALPHAARG2] = x1 & !ta::ALPHAREPLICATE;
            let img = s.run();
            let c = top_ref(op, arg_ref(x0, &s), arg_ref(x1, &s), arg_ref(x2, &s), &f);
            let a = if op == top::DOTPRODUCT3 {
                c[3]
            } else {
                top_ref(
                    aop,
                    [0.0; 4],
                    arg_ref(x2 & !ta::ALPHAREPLICATE, &s),
                    arg_ref(x1 & !ta::ALPHAREPLICATE, &s),
                    &f,
                )[3]
            };
            let got = img.px(8, 8);
            let want = unorm([c[0], c[1], c[2], a]);
            assert!(
                near(got, want, 2),
                "op {op} args #{n}: {got:?} want {want:?}"
            );
        }
    }
}

#[test]
fn temp_result_disable_and_stage_cascade() {
    vmmate_gpulock::gpu_test_guard!();
    // stage 0: TEMP = texture; stage 1: CURRENT = diffuse * TEMP; stage 2: ADD tfactor
    // to CURRENT (alpha SELECTARG1 TEMP); stage 3 DISABLE ends it (stage 4 ignored)
    let mut s = stage_scene();
    let st = &mut s.tss;
    st[0][tss::COLOROP] = top::SELECTARG1;
    st[0][tss::COLORARG1] = ta::TEXTURE;
    st[0][tss::ALPHAOP] = top::SELECTARG1;
    st[0][tss::ALPHAARG1] = ta::TEXTURE;
    st[0][tss::RESULTARG] = ta::TEMP;
    st[1][tss::COLOROP] = top::MODULATE;
    st[1][tss::COLORARG1] = ta::TEMP;
    st[1][tss::COLORARG2] = ta::CURRENT;
    st[1][tss::ALPHAOP] = top::SELECTARG1;
    st[1][tss::ALPHAARG1] = ta::TEMP;
    st[2][tss::COLOROP] = top::ADD;
    st[2][tss::COLORARG1] = ta::CURRENT;
    st[2][tss::COLORARG2] = ta::TFACTOR;
    st[2][tss::ALPHAOP] = top::DISABLE;
    st[4][tss::COLOROP] = top::SELECTARG1;
    st[4][tss::COLORARG1] = ta::SPECULAR;
    let img = s.run();
    let t = u8c(TEXEL);
    let tf = d3d::color(0x80_30_c0_60);
    let want: [f32; 4] = std::array::from_fn(|k| {
        if k == 3 {
            t[3]
        } else {
            (t[k] * DIFFUSE[k] + tf[k]).min(1.0)
        }
    });
    check(&img, 8, 8, want, 1);
}

#[test]
fn specular_enable_adds_color1() {
    vmmate_gpulock::gpu_test_guard!();
    let mut s = stage_scene();
    s.rs[rs::SPECULARENABLE] = 1;
    s.tss[0][tss::COLOROP] = top::SELECTARG1;
    s.tss[0][tss::COLORARG1] = ta::DIFFUSE;
    s.tss[0][tss::ALPHAOP] = top::SELECTARG1;
    s.tss[0][tss::ALPHAARG1] = ta::DIFFUSE;
    let img = s.run();
    let want = std::array::from_fn(|k| {
        if k == 3 {
            DIFFUSE[3]
        } else {
            (DIFFUSE[k] + SPECULAR[k]).min(1.0)
        }
    });
    check(&img, 8, 8, want, 1);
}

#[test]
fn bump_env_map_offsets_the_next_stage() {
    vmmate_gpulock::gpu_test_guard!();
    // stage 0: bump texel du = 1.0 (unorm), dv = 0; matrix m00 = 0.5: stage 1's u moves
    // from 0.25 to 0.75 -> second texel of a 2x1 texture. LUMINANCE scales by
    // saturate(z * lscale + loffset) = 0.5 * 0.5 + 0.25 = 0.5.
    for lum in [false, true] {
        let mut s = Scene::new(Position::Transformed);
        s.vertex.texcoords[0] = 2;
        s.vertex.texcoords[1] = 2;
        s.quad(0.0, 0.0, 16.0, 16.0, 0.5, 1.0, |v, _, _| {
            v.tex = [[0.5, 0.5, 0.0, 1.0], [0.25, 0.5, 0.0, 1.0]];
        });
        s.textures.push((0, 1, 1, vec![[255, 0, 128, 255]]));
        s.textures
            .push((1, 2, 1, vec![[255, 0, 0, 255], [0, 200, 100, 255]]));
        let op = if lum {
            top::BUMPENVMAPLUMINANCE
        } else {
            top::BUMPENVMAP
        };
        s.tss[0][tss::COLOROP] = op;
        s.tss[0][tss::BUMPENVMAT00] = 0.5f32.to_bits();
        s.tss[0][tss::BUMPENVLSCALE] = 0.5f32.to_bits();
        s.tss[0][tss::BUMPENVLOFFSET] = 0.25f32.to_bits();
        s.tss[0][tss::ALPHAOP] = top::SELECTARG1;
        s.tss[0][tss::ALPHAARG1] = ta::DIFFUSE;
        s.tss[1][tss::COLOROP] = top::SELECTARG1;
        s.tss[1][tss::COLORARG1] = ta::TEXTURE;
        s.tss[1][tss::ALPHAOP] = top::SELECTARG1;
        s.tss[1][tss::ALPHAARG1] = ta::CURRENT;
        let img = s.run();
        let k = if lum { 128.0 / 255.0 * 0.5 + 0.25 } else { 1.0 };
        check(
            &img,
            8,
            8,
            [0.0, 200.0 / 255.0 * k, 100.0 / 255.0 * k, 1.0],
            2,
        );
    }
}

#[test]
fn alpha_test_discards_failing_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut s, texels, diffuse) = sdl2_scene(true);
    // alphas: texel 0 255*0.8, texel 1 128*0.8, texel 2 255*0.8, texel 3 64*0.8
    s.alpha_test = vmmate_d3d9::abi::cmp::GREATEREQUAL;
    s.alpha_ref = 102.0 / 255.0; // 128 * 0.8 = 102.4 -> 102 passes, 51 fails
    let img = s.run();
    for (tx, ty) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
        let t = texels[ty * 2 + tx];
        let a = (f32::from(t[3]) * diffuse[3]).round();
        let want = if a >= 102.0 {
            mulv(u8c(t), diffuse)
        } else {
            [0.0; 4]
        };
        check(&img, tx as u32 * 4 + 1, ty as u32 * 4 + 1, want, 1);
    }
    s.alpha_test = vmmate_d3d9::abi::cmp::LESS;
    let img = s.run();
    check(&img, 5, 1, [0.0; 4], 0); // 102 is not < 102
    check(&img, 5, 5, mulv(u8c(texels[3]), diffuse), 1);
}

/// Identity world/view/projection quad over the whole target at z, facing the camera.
fn lit_scene(z: f32) -> Scene {
    let mut s = Scene::new(Position::Xyz);
    s.vertex.normal = true;
    s.vertex.diffuse = false;
    s.rs[rs::LIGHTING] = 1;
    s.rs[rs::AMBIENT] = 0xff_10_20_30;
    s.material = Material {
        diffuse: [0.9, 0.8, 0.7, 0.5],
        ambient: [0.5, 0.5, 0.5, 1.0],
        specular: [0.6, 0.7, 0.8, 1.0],
        emissive: [0.05, 0.0, 0.1, 0.0],
        power: 8.0,
    };
    s.quad(-1.0, 1.0, 1.0, -1.0, z, 1.0, |v, _, _| {
        v.normal = [0.0, 0.0, -1.0]
    });
    s
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn norm3(a: [f32; 3]) -> [f32; 3] {
    let l = dot3(a, a).sqrt();
    a.map(|x| x / l)
}

/// D3D9 lighting of one vertex (N = (0, 0, -1), non-local viewer) with one light:
/// (light direction to the light, attenuation * spot); returns COLOR0 + COLOR1.rgb.
fn lit_ref(s: &Scene, l: &Light, to_light: [f32; 3], att: f32, spec: bool) -> [f32; 4] {
    let m = &s.material;
    let ga = d3d::color(s.rs[rs::AMBIENT]);
    let n = [0.0, 0.0, -1.0];
    let ndl = dot3(n, to_light);
    let h = norm3([to_light[0], to_light[1], to_light[2] - 1.0]);
    let ndh = dot3(n, h);
    let sp = if spec && ndl > 0.0 && ndh > 0.0 {
        ndh.powf(m.power) * att
    } else {
        0.0
    };
    std::array::from_fn(|k| {
        if k == 3 {
            return m.diffuse[3];
        }
        let d = m.ambient[k] * (ga[k] + att * l.ambient[k])
            + m.diffuse[k] * ndl.clamp(0.0, 1.0) * att * l.diffuse[k]
            + m.emissive[k];
        d.clamp(0.0, 1.0) + (m.specular[k] * l.specular[k] * sp).clamp(0.0, 1.0)
    })
}

#[test]
fn directional_light_diffuse_and_specular() {
    vmmate_gpulock::gpu_test_guard!();
    let mut s = lit_scene(0.5);
    s.rs[rs::SPECULARENABLE] = 1;
    s.rs[rs::LOCALVIEWER] = 0;
    let l = Light {
        ty: light::DIRECTIONAL,
        diffuse: [0.8, 0.6, 0.4, 1.0],
        specular: [1.0, 0.5, 0.25, 1.0],
        ambient: [0.1, 0.2, 0.3, 1.0],
        direction: [0.3, -0.2, 1.0],
        ..Default::default()
    };
    s.lights[3] = Some(l);
    let img = s.run();
    let d = norm3(l.direction);
    let want = lit_ref(&s, &l, d.map(|x| -x), 1.0, true);
    for (x, y) in [(1, 1), (8, 8), (14, 3)] {
        check(&img, x, y, want, 2);
    }
    // without SPECULARENABLE: no specular
    s.rs[rs::SPECULARENABLE] = 0;
    let img = s.run();
    check(&img, 8, 8, lit_ref(&s, &l, d.map(|x| -x), 1.0, false), 2);
}

#[test]
fn point_and_spot_light_attenuation() {
    vmmate_gpulock::gpu_test_guard!();
    // the light sits on the axis through the quad centre, so every corner sees the same
    // distance, N.L and spot angle: the interpolated colour is uniform
    let pos = [0.0, 0.0, -1.5];
    let corner = [1.0, 1.0, 0.5];
    let to = [pos[0] - corner[0], pos[1] - corner[1], pos[2] - corner[2]];
    let d = dot3(to, to).sqrt();
    let base = Light {
        ty: light::POINT,
        diffuse: [0.9, 0.9, 0.6, 1.0],
        specular: [0.5; 4],
        ambient: [0.2, 0.1, 0.0, 1.0],
        position: pos,
        direction: [0.0, 0.0, 1.0],
        range: 10.0,
        attenuation0: 0.5,
        attenuation1: 0.2,
        attenuation2: 0.05,
        falloff: 2.0,
        theta: 2.0 * 0.9f32.acos(),
        phi: 2.0 * 0.7f32.acos(),
    };
    let att = 1.0 / (0.5 + 0.2 * d + 0.05 * d * d);
    let rho = dot3(norm3(to).map(|x| -x), [0.0, 0.0, 1.0]);
    let spot = ((rho - 0.7) / (0.9 - 0.7)).powf(2.0);
    for (ty, range, factor) in [
        (light::POINT, 10.0, att),
        (light::POINT, d - 0.1, 0.0),
        (light::SPOT, 10.0, att * spot),
    ] {
        let mut s = lit_scene(0.5);
        s.rs[rs::SPECULARENABLE] = 1;
        s.rs[rs::LOCALVIEWER] = 0;
        let l = Light { ty, range, ..base };
        s.lights[0] = Some(l);
        let img = s.run();
        let want = lit_ref(&s, &l, norm3(to), factor, true);
        check(&img, 8, 8, want, 2);
    }
}

#[test]
fn material_sources_take_vertex_colours() {
    vmmate_gpulock::gpu_test_guard!();
    let mut s = lit_scene(0.5);
    s.vertex.diffuse = true;
    s.rs[rs::DIFFUSEMATERIALSOURCE] = d3d::mcs::COLOR1;
    s.rs[rs::EMISSIVEMATERIALSOURCE] = d3d::mcs::COLOR1;
    let c = [0.2, 0.3, 0.1, 0.7];
    for v in &mut s.verts {
        v.diffuse = c;
    }
    let img = s.run();
    // no lights: Ca * Ga + Ce, alpha Cd.a (the vertex alpha)
    let ga = d3d::color(s.rs[rs::AMBIENT]);
    let want = std::array::from_fn(|k| if k == 3 { c[3] } else { 0.5 * ga[k] + c[k] });
    check(&img, 8, 8, want, 1);
}

fn two_texel_scene() -> Scene {
    let mut s = Scene::new(Position::Xyz);
    s.textures
        .push((0, 2, 1, vec![[255, 0, 0, 255], [0, 0, 255, 255]]));
    s.tss[0][tss::COLOROP] = top::SELECTARG1;
    s.tss[0][tss::ALPHAOP] = top::SELECTARG1;
    s
}

#[test]
fn texcoord_index_generation_and_transform() {
    vmmate_gpulock::gpu_test_guard!();
    let red = [1.0, 0.0, 0.0, 1.0];
    let blue = [0.0, 0.0, 1.0, 1.0];
    // TEXCOORDINDEX 1: stage 0 reads set 1 (u = 0.9 -> blue)
    let mut s = two_texel_scene();
    s.vertex.texcoords = [2, 2, 0, 0, 0, 0, 0, 0];
    s.tss[0][tss::TEXCOORDINDEX] = 1;
    s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |v, _, _| {
        v.tex = [[0.1, 0.5, 0.0, 1.0], [0.9, 0.5, 0.0, 1.0]];
    });
    check(&s.run(), 8, 8, blue, 1);

    // CAMERASPACEPOSITION through a COUNT2 texture matrix u = 0.5 x + 0.5: left half
    // red, right half blue
    let mut s = two_texel_scene();
    s.tss[0][tss::TEXCOORDINDEX] = tci::CAMERASPACEPOSITION;
    s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT2;
    s.transforms.texture[0] = [
        [0.5, 0.0, 0.0, 0.0],
        [0.0, 0.5, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.5, 0.5, 0.0, 1.0],
    ];
    s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |_, _, _| {});
    let img = s.run();
    check(&img, 3, 8, red, 1);
    check(&img, 12, 8, blue, 1);

    // COUNT3 | PROJECTED with 3-component coordinates: (1.5, 1, 2) / 2 -> u 0.75
    let mut s = two_texel_scene();
    s.vertex.texcoords[0] = 3;
    s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT3 | ttff::PROJECTED;
    s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |v, _, _| {
        v.tex[0] = [1.5, 1.0, 2.0, 1.0]
    });
    check(&s.run(), 8, 8, blue, 1);
    // ... and without PROJECTED: u = 1.5 clamps to the last texel too; use 0.4 instead
    let mut s = two_texel_scene();
    s.vertex.texcoords[0] = 3;
    s.tss[0][tss::TEXTURETRANSFORMFLAGS] = ttff::COUNT3;
    s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |v, _, _| {
        v.tex[0] = [0.4, 1.0, 2.0, 1.0]
    });
    check(&s.run(), 8, 8, red, 1);

    // CAMERASPACENORMAL: normal (0.8, 0, -1) -> u 0.8 (blue) with identity transform
    let mut s = two_texel_scene();
    s.vertex.normal = true;
    s.tss[0][tss::TEXCOORDINDEX] = tci::CAMERASPACENORMAL;
    s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |v, _, _| {
        v.normal = [0.8, 0.5, -1.0]
    });
    check(&s.run(), 8, 8, blue, 1);
}

#[test]
fn vertex_fog_linear_and_exp() {
    vmmate_gpulock::gpu_test_guard!();
    let c = [0.9, 0.5, 0.1, 1.0];
    let fc = [0.2, 0.4, 0.6, 1.0];
    for (mode, start, end, density, f) in [
        (fog::LINEAR, 0.0f32, 1.0f32, 1.0f32, 0.5f32),
        (fog::LINEAR, 0.25, 2.25, 1.0, 0.875),
        (fog::EXP, 0.0, 1.0, 2.0, (-1.0f32).exp()),
        (fog::EXP2, 0.0, 1.0, 2.0, (-1.0f32).exp()),
    ] {
        let mut s = Scene::new(Position::Xyz);
        s.rs[rs::FOGENABLE] = 1;
        s.rs[rs::FOGVERTEXMODE] = mode;
        s.rs[rs::FOGSTART] = start.to_bits();
        s.rs[rs::FOGEND] = end.to_bits();
        s.rs[rs::FOGDENSITY] = density.to_bits();
        s.fog = Fog::Vertex;
        s.fog_color = fc;
        s.quad(-1.0, 1.0, 1.0, -1.0, 0.5, 1.0, |v, _, _| v.diffuse = c);
        let img = s.run();
        let want = std::array::from_fn(|k| {
            if k == 3 {
                1.0
            } else {
                fc[k] + (c[k] - fc[k]) * f
            }
        });
        check(&img, 8, 8, want, 2);
    }
    // FOGVERTEXMODE NONE: the specular alpha is the factor
    let mut s = Scene::new(Position::Transformed);
    s.vertex.specular = true;
    s.rs[rs::FOGENABLE] = 1;
    s.fog = Fog::Vertex;
    s.fog_color = fc;
    s.quad(0.0, 0.0, 16.0, 16.0, 0.5, 1.0, |v, _, _| {
        v.diffuse = c;
        v.specular = [0.0, 0.0, 0.0, 0.25];
    });
    let img = s.run();
    check(
        &img,
        8,
        8,
        std::array::from_fn(|k| {
            if k == 3 {
                1.0
            } else {
                fc[k] + (c[k] - fc[k]) * 0.25
            }
        }),
        2,
    );
}

#[test]
fn table_fog_from_depth() {
    vmmate_gpulock::gpu_test_guard!();
    let c = [0.9, 0.5, 0.1, 1.0];
    let fc = [0.2, 0.4, 0.6, 1.0];
    for (mode, f) in [
        (Fog::Linear, 0.75),
        (Fog::Exp, (-0.5f32).exp()),
        (Fog::Exp2, (-0.25f32).exp()),
    ] {
        let mut s = Scene::new(Position::Transformed);
        s.rs[rs::FOGENABLE] = 1;
        s.rs[rs::FOGTABLEMODE] = fog::LINEAR;
        s.fog = mode;
        s.fog_color = fc;
        s.fog_params = [0.0, 1.0, 2.0, 1.0];
        s.quad(0.0, 0.0, 16.0, 16.0, 0.25, 1.0, |v, _, _| v.diffuse = c);
        let img = s.run();
        let want = std::array::from_fn(|k| {
            if k == 3 {
                1.0
            } else {
                fc[k] + (c[k] - fc[k]) * f
            }
        });
        check(&img, 8, 8, want, 2);
    }
}

#[test]
fn table_fog_from_eye_depth_under_perspective() {
    vmmate_gpulock::gpu_test_guard!();
    // a perspective projection (_44 != 1) fogs with the eye depth w: w = 2 here, the
    // pixel depth z / w = 0.125
    let c = [0.9, 0.5, 0.1, 1.0];
    let fc = [0.2, 0.4, 0.6, 1.0];
    let mut s = Scene::new(Position::Xyz);
    s.transforms.projection[3][3] = 2.0;
    s.rs[rs::FOGENABLE] = 1;
    s.rs[rs::FOGTABLEMODE] = fog::LINEAR;
    s.fog = Fog::Linear;
    s.fog_color = fc;
    s.fog_params = [0.0, 10.0, 0.0, 0.1];
    s.quad(-1.0, -1.0, 1.0, 1.0, 0.25, 1.0, |v, _, _| v.diffuse = c);
    let img = s.run();
    let f = 0.8;
    let want = std::array::from_fn(|k| {
        if k == 3 {
            1.0
        } else {
            fc[k] + (c[k] - fc[k]) * f
        }
    });
    check(&img, 8, 8, want, 2);
}

#[test]
fn random_keys_compile_on_metal() {
    vmmate_gpulock::gpu_test_guard!();
    // a smaller sample than ff_keys' translation test, drawn for real (2D textures)
    let mut g = random::Rng(0xfeed_beef_1234_5678);
    let fogs = [Fog::None, Fog::Vertex, Fog::Linear, Fog::Exp2];
    for n in 0..40 {
        let st = random::random_state(&mut g, &[SamplerDim::None, SamplerDim::Tex2D]);
        let i = st.inputs();
        let vk = vs_key(&i);
        let pk = ps_key(&i, g.below(9) as u8, g.pick(&fogs));
        let mut d = Draw::new(vs(&vk), ps(&pk));
        for (k, s) in vk.inputs().iter().enumerate() {
            d.elems.push(Elem(
                usage_name(s.usage),
                u32::from(s.index),
                DXGI_R32G32B32A32_FLOAT,
                16 * k as u32,
            ));
        }
        d.stride = 16 * (d.elems.len() as u32).max(1);
        if !d.elems.is_empty() {
            d.vertices = floats(&vec![0.5; 3 * d.stride as usize / 4]);
        }
        d.vertex_count = 3;
        d.vs_cbs = vec![
            (2, vec![0; 16]),
            (3, vec![0; 16 * vmmate_d3d9::abi::ff_vs::SIZE as usize]),
        ];
        d.ps_cbs = vec![(2, vec![0; 16 * ps_vmm::SIZE as usize])];
        for (s, t) in pk.textures().iter().enumerate() {
            if *t != SamplerDim::None {
                d.textures.push(Tex {
                    slot: s as u32,
                    format: DXGI_R8G8B8A8_UNORM,
                    width: 1,
                    height: 1,
                    pixels: vec![255; 4],
                    filter: 0,
                    address: 1,
                });
            }
        }
        let (_, errors) = d.run();
        assert_eq!(errors, vec![], "#{n} {vk:?} {pk:?}");
    }
}

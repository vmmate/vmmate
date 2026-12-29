//! Shared by the ff_* tests (included with #[path]): random fixed-function states.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

use vmmate_d3d9::abi::SamplerDim;
use vmmate_d3d9::ff::d3d::{self, fog, mcs, rs, ta, tci, top, tss, ttff};
use vmmate_d3d9::ff::*;

/// xorshift64*
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u32 {
        (self.next_u64() % n) as u32
    }
    pub fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
}

pub struct State {
    pub rs: [u32; 256],
    pub tss: [[u32; 33]; 8],
    pub vertex: VertexInputs,
    pub textures: [SamplerDim; 8],
    pub transforms: Transforms,
    pub material: Material,
    pub lights: [Option<Light>; 8],
}

impl State {
    pub fn inputs(&self) -> FfInputs<'_> {
        FfInputs {
            rs: &self.rs,
            tss: &self.tss,
            vertex: self.vertex,
            textures: self.textures,
            transforms: &self.transforms,
            material: &self.material,
            lights: &self.lights,
            viewport: [0.0, 0.0, 16.0, 16.0],
            more_worlds: &[],
            max_point_size: vmmate_d3d9::ff::max_point_size(false),
        }
    }
}

pub fn random_state(g: &mut Rng, dims: &[SamplerDim]) -> State {
    let mut rsv = d3d::default_render_states();
    let mut st = d3d::default_stage_states();
    let b = |g: &mut Rng| g.below(2);
    rsv[rs::LIGHTING] = b(g);
    rsv[rs::SPECULARENABLE] = b(g);
    rsv[rs::LOCALVIEWER] = b(g);
    rsv[rs::NORMALIZENORMALS] = b(g);
    rsv[rs::COLORVERTEX] = b(g);
    for s in [
        rs::DIFFUSEMATERIALSOURCE,
        rs::AMBIENTMATERIALSOURCE,
        rs::SPECULARMATERIALSOURCE,
        rs::EMISSIVEMATERIALSOURCE,
    ] {
        rsv[s] = g.pick(&[mcs::MATERIAL, mcs::COLOR1, mcs::COLOR2]);
    }
    rsv[rs::FOGENABLE] = b(g);
    rsv[rs::FOGTABLEMODE] = g.pick(&[fog::NONE, fog::NONE, fog::LINEAR, fog::EXP]);
    rsv[rs::FOGVERTEXMODE] = g.below(4);
    rsv[rs::RANGEFOGENABLE] = b(g);
    rsv[rs::SHADEMODE] = g.pick(&[1, 2]);
    let ops = 1 + g.below(26);
    for (i, s) in st.iter_mut().enumerate() {
        s[tss::COLOROP] = if g.below(4) == 0 {
            top::DISABLE
        } else {
            1 + g.below(26)
        };
        s[tss::ALPHAOP] = 1 + g.below(26);
        let _ = ops;
        for a in [
            tss::COLORARG0,
            tss::COLORARG1,
            tss::COLORARG2,
            tss::ALPHAARG0,
            tss::ALPHAARG1,
            tss::ALPHAARG2,
        ] {
            s[a] = g.below(7) | g.pick(&[0, ta::COMPLEMENT, ta::ALPHAREPLICATE, 0x30]);
        }
        s[tss::RESULTARG] = g.pick(&[ta::CURRENT, ta::TEMP]);
        s[tss::TEXCOORDINDEX] = g.below(8)
            | g.pick(&[
                tci::PASSTHRU,
                tci::PASSTHRU,
                tci::CAMERASPACENORMAL,
                tci::CAMERASPACEPOSITION,
                tci::CAMERASPACEREFLECTIONVECTOR,
                tci::SPHEREMAP,
            ]);
        s[tss::TEXTURETRANSFORMFLAGS] = g.below(5) | g.pick(&[0, ttff::PROJECTED]);
        let _ = i;
    }
    let mut vertex = VertexInputs {
        position: g.pick(&[
            Position::Xyz,
            Position::Xyz,
            Position::Transformed,
            Position::None,
        ]),
        normal: b(g) == 1,
        diffuse: b(g) == 1,
        specular: b(g) == 1,
        ..Default::default()
    };
    for t in &mut vertex.texcoords {
        *t = g.below(5) as u8;
    }
    let textures = std::array::from_fn(|_| g.pick(dims));
    let mut lights = [None; 8];
    for l in lights.iter_mut() {
        if g.below(3) == 0 {
            *l = Some(Light {
                ty: 1 + g.below(3),
                range: 100.0,
                attenuation0: 1.0,
                ..Default::default()
            });
        }
    }
    State {
        rs: rsv,
        tss: st,
        vertex,
        textures,
        transforms: Transforms::default(),
        material: Material::default(),
        lights,
    }
}

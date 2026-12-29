//! Translate a D3D9 VS/PS pair and draw a full-viewport quad with the rig.

use crate::common::{Draw, Image, Tex, floats};
use vmmate_d3d9::abi::{self, PsVariant, ShaderInfo, VsVariant, ps_vmm, vs_vmm};
use vmmate_d3d9::sm;

/// Translate (asserting success and that the MSL translator accepts the result).
pub fn vs(src: &str, v: &VsVariant) -> (Vec<u8>, ShaderInfo) {
    let p = sm::parse(&super::asm(src)).unwrap_or_else(|e| panic!("parse: {e}\n{src}"));
    let r = sm::translate_vs(&p, v).unwrap_or_else(|e| panic!("translate: {e}\n{src}"));
    if let Err(e) = vmmate_dxbc::msl::translate(&r.0) {
        panic!("msl: {e}\n{src}");
    }
    r
}

pub fn ps(src: &str, v: &PsVariant) -> (Vec<u8>, ShaderInfo) {
    let p = sm::parse(&super::asm(src)).unwrap_or_else(|e| panic!("parse: {e}\n{src}"));
    ps_tokens(&p, v, src)
}

pub fn ps_tokens(p: &sm::Program, v: &PsVariant, what: &str) -> (Vec<u8>, ShaderInfo) {
    let r = sm::translate_ps(p, v).unwrap_or_else(|e| panic!("translate: {e}\n{what}"));
    if let Err(e) = vmmate_dxbc::msl::translate(&r.0) {
        panic!("msl: {e}\n{what}");
    }
    r
}

/// The default vertex shader: position from v0, oT0..oT1 from v1..v2, oD0..oD1 from
/// v3..v4 (TEXCOORD0, TEXCOORD1, COLOR0, COLOR1 vertex attributes).
pub const PASS_VS: &str = "vs_2_0
    dcl_position v0
    dcl_texcoord0 v1
    dcl_texcoord1 v2
    dcl_color0 v3
    dcl_color1 v4
    mov oPos, v0
    mov oT0, v1
    mov oT1, v2
    mov oD0, v3
    mov oD1, v4";

/// One draw: everything has a neutral default.
pub struct Case {
    pub vs: String,
    pub ps: String,
    pub vsv: VsVariant,
    pub psv: PsVariant,
    pub vs_c: Vec<(u32, [f32; 4])>,
    pub ps_c: Vec<(u32, [f32; 4])>,
    /// cb1 registers (i# at 0..16, b# at 16..32 as uint .x), raw 32-bit values.
    pub vs_ib: Vec<(u32, [u32; 4])>,
    pub ps_ib: Vec<(u32, [u32; 4])>,
    pub ps_vmm: Vec<(u32, [f32; 4])>,
    /// Corner values (top-left, top-right, bottom-left, bottom-right) of TEXCOORD0,
    /// TEXCOORD1, COLOR0, COLOR1.
    pub tc0: [[f32; 4]; 4],
    pub tc1: [[f32; 4]; 4],
    pub col0: [[f32; 4]; 4],
    pub col1: [[f32; 4]; 4],
    pub textures: Vec<Tex>,
    pub clear: [f32; 4],
}

pub const UV: [[f32; 4]; 4] = [
    [0.0, 0.0, 0.0, 1.0],
    [1.0, 0.0, 0.0, 1.0],
    [0.0, 1.0, 0.0, 1.0],
    [1.0, 1.0, 0.0, 1.0],
];

impl Case {
    pub fn ps(ps: &str) -> Case {
        Case {
            vs: PASS_VS.into(),
            ps: ps.into(),
            vsv: VsVariant::default(),
            psv: PsVariant::default(),
            vs_c: Vec::new(),
            ps_c: Vec::new(),
            vs_ib: Vec::new(),
            ps_ib: Vec::new(),
            ps_vmm: Vec::new(),
            tc0: UV,
            tc1: [[0.0; 4]; 4],
            col0: [[1.0; 4]; 4],
            col1: [[0.0; 4]; 4],
            textures: Vec::new(),
            clear: [0.0, 0.0, 0.0, 1.0],
        }
    }

    pub fn pair(vs: &str, ps: &str) -> Case {
        let mut c = Case::ps(ps);
        c.vs = vs.into();
        c
    }

    pub fn c(mut self, r: u32, v: [f32; 4]) -> Case {
        self.ps_c.push((r, v));
        self
    }

    pub fn vc(mut self, r: u32, v: [f32; 4]) -> Case {
        self.vs_c.push((r, v));
        self
    }

    pub fn tex(mut self, t: Tex) -> Case {
        self.textures.push(t);
        self
    }

    /// Runs the draw; asserts no executor errors.
    pub fn run(&self) -> Image {
        let (vsb, vinfo) = vs(&self.vs, &self.vsv);
        let (psb, pinfo) = ps(&self.ps, &self.psv);
        // the device writes relatively addressed defs into its constant buffer copy
        let mut vs_c = self.vs_c.clone();
        vs_c.extend(vinfo.defs.iter().copied());
        let mut ps_c = self.ps_c.clone();
        ps_c.extend(pinfo.defs.iter().copied());
        let mut d = Draw::new(vsb, psb).quad(&[
            ("TEXCOORD", 0, self.tc0),
            ("TEXCOORD", 1, self.tc1),
            ("COLOR", 0, self.col0),
            ("COLOR", 1, self.col1),
        ]);
        d.clear = self.clear;
        let mut vvmm = vec![[0.0f32; 4]; vs_vmm::SIZE as usize];
        vvmm[vs_vmm::POS_FIXUP as usize] = [1.0 / d.size as f32, -1.0 / d.size as f32, 0.0, 0.0];
        let mut pvmm = vec![[0.0f32; 4]; ps_vmm::SIZE as usize];
        for (r, v) in &self.ps_vmm {
            pvmm[*r as usize] = *v;
        }
        d.vs_cbs = vec![
            (0, regs(abi::VS_FLOAT_CONSTANTS, &vs_c)),
            (1, iregs(&self.vs_ib)),
            (2, floats(vvmm.as_flattened())),
        ];
        d.ps_cbs = vec![
            (0, regs(abi::PS_FLOAT_CONSTANTS, &ps_c)),
            (1, iregs(&self.ps_ib)),
            (2, floats(pvmm.as_flattened())),
        ];
        d.textures = self.textures_clone();
        let (img, errors) = d.run();
        assert!(
            errors.is_empty(),
            "executor errors: {errors:?}\n{}",
            self.ps
        );
        img
    }

    fn textures_clone(&self) -> Vec<Tex> {
        self.textures
            .iter()
            .map(|t| Tex {
                slot: t.slot,
                format: t.format,
                width: t.width,
                height: t.height,
                pixels: t.pixels.clone(),
                filter: t.filter,
                address: t.address,
            })
            .collect()
    }

    /// The color at the centre pixel.
    pub fn center(&self) -> [u8; 4] {
        self.run().px(8, 8)
    }
}

fn regs(n: u32, v: &[(u32, [f32; 4])]) -> Vec<u8> {
    let mut r = vec![[0.0f32; 4]; n as usize];
    for (i, x) in v {
        r[*i as usize] = *x;
    }
    floats(r.as_flattened())
}

fn iregs(v: &[(u32, [u32; 4])]) -> Vec<u8> {
    let mut r = vec![[0u32; 4]; abi::INTBOOL_REGISTERS as usize];
    for (i, x) in v {
        r[*i as usize] = *x;
    }
    r.as_flattened()
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect()
}

/// An RGBA8 texture (point filtering, clamp) at `slot`.
pub fn rgba_tex(slot: u32, width: u32, height: u32, texels: &[[u8; 4]]) -> Tex {
    Tex {
        slot,
        format: crate::common::DXGI_R8G8B8A8_UNORM,
        width,
        height,
        pixels: texels.as_flattened().to_vec(),
        filter: 0,
        address: 3,
    }
}

/// Assert a color within `tol` levels.
#[track_caller]
pub fn check(got: [u8; 4], want: [f32; 4], tol: u8) {
    let w = crate::common::unorm(want);
    assert!(
        crate::common::near(got, w, tol),
        "got {got:?}, want {w:?} ({want:?})"
    );
}

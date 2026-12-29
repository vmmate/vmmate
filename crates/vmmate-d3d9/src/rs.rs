//! D3D9 render, texture-stage and sampler states: their indices, the documented defaults
//! of a new device, and the mapping of the pipeline-relevant ones onto the executor's
//! D3D11-shaped state objects (blend, rasterizer, depth-stencil, sampler).
//!
//! The device keeps raw D3D9 DWORDs (as the app set them) and derives these descriptors
//! only when a draw finds them dirty; equal descriptors map to one cached object id.
//! States that become shader variants (alpha test, fog, shade mode, point size, lighting
//! and the texture stages) are read by [`crate::ff`] and the device, not here.

use vmmate_gpucmd::cmd::{
    BlendDesc, DepthStencilDesc, RasterizerDesc, RtBlend, SamplerDesc, StencilFace,
};

/// D3DRENDERSTATETYPE values.
pub mod d3drs {
    pub const ZENABLE: usize = 7;
    pub const FILLMODE: usize = 8;
    pub const SHADEMODE: usize = 9;
    pub const ZWRITEENABLE: usize = 14;
    pub const ALPHATESTENABLE: usize = 15;
    pub const LASTPIXEL: usize = 16;
    pub const SRCBLEND: usize = 19;
    pub const DESTBLEND: usize = 20;
    pub const CULLMODE: usize = 22;
    pub const ZFUNC: usize = 23;
    pub const ALPHAREF: usize = 24;
    pub const ALPHAFUNC: usize = 25;
    pub const DITHERENABLE: usize = 26;
    pub const ALPHABLENDENABLE: usize = 27;
    pub const FOGENABLE: usize = 28;
    pub const SPECULARENABLE: usize = 29;
    pub const FOGCOLOR: usize = 34;
    pub const FOGTABLEMODE: usize = 35;
    pub const FOGSTART: usize = 36;
    pub const FOGEND: usize = 37;
    pub const FOGDENSITY: usize = 38;
    pub const RANGEFOGENABLE: usize = 48;
    pub const STENCILENABLE: usize = 52;
    pub const STENCILFAIL: usize = 53;
    pub const STENCILZFAIL: usize = 54;
    pub const STENCILPASS: usize = 55;
    pub const STENCILFUNC: usize = 56;
    pub const STENCILREF: usize = 57;
    pub const STENCILMASK: usize = 58;
    pub const STENCILWRITEMASK: usize = 59;
    pub const TEXTUREFACTOR: usize = 60;
    pub const WRAP0: usize = 128;
    pub const CLIPPING: usize = 136;
    pub const LIGHTING: usize = 137;
    pub const AMBIENT: usize = 139;
    pub const FOGVERTEXMODE: usize = 140;
    pub const COLORVERTEX: usize = 141;
    pub const LOCALVIEWER: usize = 142;
    pub const NORMALIZENORMALS: usize = 143;
    pub const DIFFUSEMATERIALSOURCE: usize = 145;
    pub const SPECULARMATERIALSOURCE: usize = 146;
    pub const AMBIENTMATERIALSOURCE: usize = 147;
    pub const EMISSIVEMATERIALSOURCE: usize = 148;
    pub const VERTEXBLEND: usize = 151;
    pub const CLIPPLANEENABLE: usize = 152;
    pub const POINTSIZE: usize = 154;
    pub const POINTSIZE_MIN: usize = 155;
    pub const POINTSPRITEENABLE: usize = 156;
    pub const POINTSCALEENABLE: usize = 157;
    pub const POINTSCALE_A: usize = 158;
    pub const POINTSCALE_B: usize = 159;
    pub const POINTSCALE_C: usize = 160;
    pub const MULTISAMPLEANTIALIAS: usize = 161;
    pub const MULTISAMPLEMASK: usize = 162;
    pub const PATCHEDGESTYLE: usize = 163;
    pub const DEBUGMONITORTOKEN: usize = 165;
    pub const POINTSIZE_MAX: usize = 166;
    pub const INDEXEDVERTEXBLENDENABLE: usize = 167;
    pub const COLORWRITEENABLE: usize = 168;
    pub const TWEENFACTOR: usize = 170;
    pub const BLENDOP: usize = 171;
    pub const POSITIONDEGREE: usize = 172;
    pub const NORMALDEGREE: usize = 173;
    pub const SCISSORTESTENABLE: usize = 174;
    pub const SLOPESCALEDEPTHBIAS: usize = 175;
    pub const ANTIALIASEDLINEENABLE: usize = 176;
    pub const MINTESSELLATIONLEVEL: usize = 178;
    pub const MAXTESSELLATIONLEVEL: usize = 179;
    pub const ADAPTIVETESS_X: usize = 180;
    pub const ADAPTIVETESS_Y: usize = 181;
    pub const ADAPTIVETESS_Z: usize = 182;
    pub const ADAPTIVETESS_W: usize = 183;
    pub const ENABLEADAPTIVETESSELLATION: usize = 184;
    pub const TWOSIDEDSTENCILMODE: usize = 185;
    pub const CCW_STENCILFAIL: usize = 186;
    pub const CCW_STENCILZFAIL: usize = 187;
    pub const CCW_STENCILPASS: usize = 188;
    pub const CCW_STENCILFUNC: usize = 189;
    pub const COLORWRITEENABLE1: usize = 190;
    pub const COLORWRITEENABLE2: usize = 191;
    pub const COLORWRITEENABLE3: usize = 192;
    pub const BLENDFACTOR: usize = 193;
    pub const SRGBWRITEENABLE: usize = 194;
    pub const DEPTHBIAS: usize = 195;
    pub const WRAP8: usize = 198;
    pub const SEPARATEALPHABLENDENABLE: usize = 206;
    pub const SRCBLENDALPHA: usize = 207;
    pub const DESTBLENDALPHA: usize = 208;
    pub const BLENDOPALPHA: usize = 209;
    /// One past the highest render state.
    pub const COUNT: usize = 210;
}

/// D3DTEXTURESTAGESTATETYPE values.
pub mod d3dtss {
    pub const COLOROP: usize = 1;
    pub const COLORARG1: usize = 2;
    pub const COLORARG2: usize = 3;
    pub const ALPHAOP: usize = 4;
    pub const ALPHAARG1: usize = 5;
    pub const ALPHAARG2: usize = 6;
    pub const BUMPENVMAT00: usize = 7;
    pub const BUMPENVMAT01: usize = 8;
    pub const BUMPENVMAT10: usize = 9;
    pub const BUMPENVMAT11: usize = 10;
    pub const TEXCOORDINDEX: usize = 11;
    pub const BUMPENVLSCALE: usize = 22;
    pub const BUMPENVLOFFSET: usize = 23;
    pub const TEXTURETRANSFORMFLAGS: usize = 24;
    pub const COLORARG0: usize = 26;
    pub const ALPHAARG0: usize = 27;
    pub const RESULTARG: usize = 28;
    pub const CONSTANT: usize = 32;
    pub const COUNT: usize = 33;
}

/// D3DSAMPLERSTATETYPE values.
pub mod d3dsamp {
    pub const ADDRESSU: usize = 1;
    pub const ADDRESSV: usize = 2;
    pub const ADDRESSW: usize = 3;
    pub const BORDERCOLOR: usize = 4;
    pub const MAGFILTER: usize = 5;
    pub const MINFILTER: usize = 6;
    pub const MIPFILTER: usize = 7;
    pub const MIPMAPLODBIAS: usize = 8;
    pub const MAXMIPLEVEL: usize = 9;
    pub const MAXANISOTROPY: usize = 10;
    pub const SRGBTEXTURE: usize = 11;
    pub const ELEMENTINDEX: usize = 12;
    pub const DMAPOFFSET: usize = 13;
    pub const COUNT: usize = 14;
}

/// Render states, indexed by D3DRENDERSTATETYPE (256 so any app index is in range).
pub type RenderStates = [u32; 256];
pub type StageStates = [u32; d3dtss::COUNT];
pub type SamplerStates = [u32; d3dsamp::COUNT];

fn fbits(v: f32) -> u32 {
    v.to_bits()
}

/// A new device's render states (D3D9 documented defaults); `zenable` is
/// D3DPRESENT_PARAMETERS.EnableAutoDepthStencil, and `caps_switch` the caps switch's state
/// (VMMATE_D3D9_CAPS), which sets the MaxPointSize D3DRS_POINTSIZE_MAX starts at (CP-1b).
pub fn default_render_states(zenable: bool, caps_switch: bool) -> RenderStates {
    use d3drs::*;
    let mut r = [0u32; 256];
    let set = |r: &mut RenderStates, i: usize, v: u32| r[i] = v;
    set(&mut r, ZENABLE, u32::from(zenable));
    set(&mut r, FILLMODE, 3);
    set(&mut r, SHADEMODE, 2);
    set(&mut r, ZWRITEENABLE, 1);
    set(&mut r, LASTPIXEL, 1);
    set(&mut r, SRCBLEND, 2);
    set(&mut r, DESTBLEND, 1);
    set(&mut r, CULLMODE, 3);
    set(&mut r, ZFUNC, 4);
    set(&mut r, ALPHAFUNC, 8);
    set(&mut r, FOGEND, fbits(1.0));
    set(&mut r, FOGDENSITY, fbits(1.0));
    for i in [STENCILFAIL, STENCILZFAIL, STENCILPASS] {
        set(&mut r, i, 1);
    }
    set(&mut r, STENCILFUNC, 8);
    set(&mut r, STENCILMASK, u32::MAX);
    set(&mut r, STENCILWRITEMASK, u32::MAX);
    set(&mut r, TEXTUREFACTOR, u32::MAX);
    set(&mut r, CLIPPING, 1);
    set(&mut r, LIGHTING, 1);
    set(&mut r, COLORVERTEX, 1);
    set(&mut r, LOCALVIEWER, 1);
    set(&mut r, DIFFUSEMATERIALSOURCE, 1);
    set(&mut r, SPECULARMATERIALSOURCE, 2);
    set(&mut r, POINTSIZE, fbits(1.0));
    set(&mut r, POINTSIZE_MIN, fbits(1.0));
    set(&mut r, POINTSCALE_A, fbits(1.0));
    set(&mut r, MULTISAMPLEANTIALIAS, 1);
    set(&mut r, MULTISAMPLEMASK, u32::MAX);
    set(&mut r, DEBUGMONITORTOKEN, 0xbaad_cafe);
    // CP-1b: the device's MaxPointSize, 511.0 with the switch and 256.0 without (WIN, run 21:
    // the runtime's default is its device's MaxPointSize; OWN that it follows the cap); Reset
    // makes a new device state, so it restores it (NEEDS-SOURCE, retained)
    set(
        &mut r,
        POINTSIZE_MAX,
        fbits(crate::ff::max_point_size(caps_switch)),
    );
    set(&mut r, COLORWRITEENABLE, 0xf);
    set(&mut r, BLENDOP, 1);
    set(&mut r, POSITIONDEGREE, 3);
    set(&mut r, NORMALDEGREE, 1);
    set(&mut r, MINTESSELLATIONLEVEL, fbits(1.0));
    set(&mut r, MAXTESSELLATIONLEVEL, fbits(1.0));
    set(&mut r, ADAPTIVETESS_Z, fbits(1.0));
    for i in [CCW_STENCILFAIL, CCW_STENCILZFAIL, CCW_STENCILPASS] {
        set(&mut r, i, 1);
    }
    set(&mut r, CCW_STENCILFUNC, 8);
    for i in [COLORWRITEENABLE1, COLORWRITEENABLE2, COLORWRITEENABLE3] {
        set(&mut r, i, 0xf);
    }
    set(&mut r, BLENDFACTOR, u32::MAX);
    set(&mut r, SRCBLENDALPHA, 2);
    set(&mut r, DESTBLENDALPHA, 1);
    set(&mut r, BLENDOPALPHA, 1);
    r
}

/// A new device's texture stage states for `stage`.
pub fn default_stage_states(stage: usize) -> StageStates {
    use d3dtss::*;
    let mut s = [0u32; COUNT];
    s[COLOROP] = if stage == 0 { 4 } else { 1 }; // MODULATE / DISABLE
    s[COLORARG1] = 2; // TEXTURE
    s[COLORARG2] = 1; // CURRENT
    s[ALPHAOP] = if stage == 0 { 2 } else { 1 }; // SELECTARG1 / DISABLE
    s[ALPHAARG1] = 2;
    s[ALPHAARG2] = 1;
    s[TEXCOORDINDEX] = stage as u32;
    s[COLORARG0] = 1;
    s[ALPHAARG0] = 1;
    s[RESULTARG] = 1;
    s
}

/// A new device's sampler states.
pub fn default_sampler_states() -> SamplerStates {
    use d3dsamp::*;
    let mut s = [0u32; COUNT];
    s[ADDRESSU] = 1;
    s[ADDRESSV] = 1;
    s[ADDRESSW] = 1;
    s[MAGFILTER] = 1;
    s[MINFILTER] = 1;
    s[MAXANISOTROPY] = 1;
    s
}

/// D3DCOLOR (A8R8G8B8 packed) -> rgba floats.
pub fn d3dcolor(c: u32) -> [f32; 4] {
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    [ch(16), ch(8), ch(0), ch(24)]
}

/// D3DBLEND -> D3D11_BLEND for colour (`alpha` false) or alpha factors.
fn blend_factor(b: u32, alpha: bool) -> u8 {
    let v = match b {
        1..=11 | 14 | 15 => b,
        16 => 16, // SRCCOLOR2 -> SRC1_COLOR
        17 => 17, // INVSRCCOLOR2 -> INV_SRC1_COLOR
        _ => 2,   // unknown -> ONE
    };
    // D3D11 forbids colour factors for alpha; on the alpha channel they mean the alpha.
    let v = if alpha {
        match v {
            3 => 5,
            4 => 6,
            9 => 7,
            10 => 8,
            16 => 18,
            17 => 19,
            o => o,
        }
    } else {
        v
    };
    v as u8
}

/// D3DBLEND_BOTHSRCALPHA / BOTHINVSRCALPHA override both factors (D3D9 legacy).
fn both(src: u32, dst: u32) -> (u32, u32) {
    match src {
        12 => (5, 6),
        13 => (6, 5),
        _ => (src, dst),
    }
}

fn blend_op(op: u32) -> u8 {
    if (1..=5).contains(&op) { op as u8 } else { 1 }
}

/// D3D9 blend + colour-write states -> the blend object. `x8` marks render targets
/// stored with an alpha channel the app's format does not have (X8R8G8B8): their alpha
/// is never written, so it stays at the 1 the clear put there and DESTALPHA reads 1.
pub fn blend_desc(rs: &RenderStates, x8: [bool; 4]) -> BlendDesc {
    use d3drs::*;
    let enable = rs[ALPHABLENDENABLE] != 0;
    let (src, dst) = both(rs[SRCBLEND], rs[DESTBLEND]);
    let (sa, da, opa) = if rs[SEPARATEALPHABLENDENABLE] != 0 {
        let (s, d) = both(rs[SRCBLENDALPHA], rs[DESTBLENDALPHA]);
        (s, d, rs[BLENDOPALPHA])
    } else {
        (src, dst, rs[BLENDOP])
    };
    let masks = [
        rs[COLORWRITEENABLE],
        rs[COLORWRITEENABLE1],
        rs[COLORWRITEENABLE2],
        rs[COLORWRITEENABLE3],
    ];
    let mut desc = BlendDesc {
        alpha_to_coverage: false,
        independent_blend: masks.iter().any(|m| *m != masks[0]) || x8.iter().any(|x| *x != x8[0]),
        targets: [RtBlend::default(); 8],
    };
    for (i, t) in desc.targets.iter_mut().enumerate() {
        let (mask, x8) = if i < 4 {
            (masks[i], x8[i])
        } else {
            (0xf, false)
        };
        *t = if enable {
            RtBlend {
                enable: true,
                src: blend_factor(src, false),
                dst: blend_factor(dst, false),
                op: blend_op(rs[BLENDOP]),
                src_alpha: blend_factor(sa, true),
                dst_alpha: blend_factor(da, true),
                op_alpha: blend_op(opa),
                write_mask: 0,
            }
        } else {
            RtBlend {
                enable: false,
                src: 2,
                dst: 1,
                op: 1,
                src_alpha: 2,
                dst_alpha: 1,
                op_alpha: 1,
                write_mask: 0,
            }
        };
        t.write_mask = (mask & if x8 { 0x7 } else { 0xf }) as u8;
    }
    desc
}

/// Rasterizer states. `depth_resolution_bits` is the bound depth buffer's precision
/// (16 or 24; D3D9's DEPTHBIAS is in depth units, D3D11's in units of 2^-bits).
pub fn rasterizer_desc(rs: &RenderStates, depth_resolution_bits: u32) -> RasterizerDesc {
    use d3drs::*;
    let bias = f32::from_bits(rs[DEPTHBIAS]);
    let scale = (1u64 << depth_resolution_bits.min(24)) as f32;
    RasterizerDesc {
        fill: if rs[FILLMODE] == 2 { 2 } else { 3 },
        // D3DCULL_CW culls clockwise faces = D3D11's front (FrontCounterClockwise FALSE);
        // D3DCULL_CCW (the default) culls D3D11's back.
        cull: match rs[CULLMODE] {
            2 => 2,
            3 => 3,
            _ => 1,
        },
        front_ccw: false,
        depth_bias: if bias.is_finite() {
            (bias * scale).round().clamp(-1e9, 1e9) as i32
        } else {
            0
        },
        depth_bias_clamp: 0.0,
        slope_scaled_depth_bias: {
            let s = f32::from_bits(rs[SLOPESCALEDEPTHBIAS]);
            if s.is_finite() { s } else { 0.0 }
        },
        depth_clip: true,
        scissor: rs[SCISSORTESTENABLE] != 0,
        multisample: rs[MULTISAMPLEANTIALIAS] != 0,
        antialiased_line: rs[ANTIALIASEDLINEENABLE] != 0,
    }
}

fn cmp(f: u32) -> u8 {
    if (1..=8).contains(&f) { f as u8 } else { 8 }
}

fn stencil_op(o: u32) -> u8 {
    if (1..=8).contains(&o) { o as u8 } else { 1 }
}

/// Depth/stencil states (`depth`/`stencil`: what the bound depth surface has).
pub fn depth_stencil_desc(rs: &RenderStates, depth: bool, stencil: bool) -> DepthStencilDesc {
    use d3drs::*;
    let front = StencilFace {
        fail: stencil_op(rs[STENCILFAIL]),
        depth_fail: stencil_op(rs[STENCILZFAIL]),
        pass: stencil_op(rs[STENCILPASS]),
        func: cmp(rs[STENCILFUNC]),
    };
    let back = if rs[TWOSIDEDSTENCILMODE] != 0 {
        StencilFace {
            fail: stencil_op(rs[CCW_STENCILFAIL]),
            depth_fail: stencil_op(rs[CCW_STENCILZFAIL]),
            pass: stencil_op(rs[CCW_STENCILPASS]),
            func: cmp(rs[CCW_STENCILFUNC]),
        }
    } else {
        front
    };
    let depth_enable = depth && rs[ZENABLE] != 0;
    DepthStencilDesc {
        depth_enable,
        depth_write: depth_enable && rs[ZWRITEENABLE] != 0,
        depth_func: if depth_enable { cmp(rs[ZFUNC]) } else { 8 },
        stencil_enable: stencil && rs[STENCILENABLE] != 0,
        stencil_read_mask: rs[STENCILMASK] as u8,
        stencil_write_mask: rs[STENCILWRITEMASK] as u8,
        front,
        back,
    }
}

/// Sampler states -> sampler object.
pub fn sampler_desc(ss: &SamplerStates) -> SamplerDesc {
    use d3dsamp::*;
    let (mag, min, mip) = (ss[MAGFILTER], ss[MINFILTER], ss[MIPFILTER]);
    let aniso = ss[MAXANISOTROPY].clamp(1, 16);
    let linear = |f: u32| f >= 2;
    let filter = if (mag == 3 || min == 3) && aniso > 1 {
        0x55
    } else {
        (if linear(min) { 0x10 } else { 0 })
            | (if linear(mag) { 0x04 } else { 0 })
            | (if mip >= 2 { 0x01 } else { 0 })
    };
    let address = |a: u32| if (1..=5).contains(&a) { a } else { 1 };
    let max_level = ss[MAXMIPLEVEL] as f32;
    let bias = f32::from_bits(ss[MIPMAPLODBIAS]);
    SamplerDesc {
        filter,
        address: [
            address(ss[ADDRESSU]),
            address(ss[ADDRESSV]),
            address(ss[ADDRESSW]),
        ],
        mip_lod_bias: if bias.is_finite() {
            bias.clamp(-16.0, 15.99)
        } else {
            0.0
        },
        max_anisotropy: aniso,
        comparison: 1,
        border: d3dcolor(ss[BORDERCOLOR]),
        min_lod: max_level,
        // D3DTEXF_NONE as the mip filter samples one level only: MAXMIPLEVEL's.
        max_lod: if mip == 0 { max_level } else { f32::MAX },
    }
}

/// The depth range a D3D9 viewport maps to: D3D9 never draws with an empty or inverted range; MaxZ
/// is at least MinZ + 0.001 (a viewport with MinZ == MaxZ == 0 draws at depth 0.001), both within
/// [0, 1] (a MinZ == MaxZ == 1 skybox stays at 1) (Windows; d3d9-tables.md section S).
pub fn viewport_depth_range(min_z: f32, max_z: f32) -> (f32, f32) {
    (
        min_z.clamp(0.0, 1.0),
        max_z.max(min_z + 0.001).clamp(0.0, 1.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_depth_never_empty() {
        assert_eq!(viewport_depth_range(0.0, 1.0), (0.0, 1.0));
        assert_eq!(viewport_depth_range(0.0, 0.0), (0.0, 0.001));
        assert_eq!(viewport_depth_range(0.5, 0.0), (0.5, 0.501));
        assert_eq!(viewport_depth_range(1.0, 1.0), (1.0, 1.0));
    }

    #[test]
    fn defaults_are_opaque_lessequal_ccw() {
        let rs = default_render_states(true, false);
        let b = blend_desc(&rs, [false; 4]);
        assert!(!b.targets[0].enable);
        assert_eq!(b.targets[0].write_mask, 0xf);
        let r = rasterizer_desc(&rs, 24);
        assert_eq!((r.fill, r.cull, r.front_ccw), (3, 3, false));
        let d = depth_stencil_desc(&rs, true, true);
        assert!(d.depth_enable && d.depth_write);
        assert_eq!(d.depth_func, 4);
        assert!(!d.stencil_enable);
        let d = depth_stencil_desc(&rs, false, false);
        assert!(!d.depth_enable && !d.depth_write);
        let s = sampler_desc(&default_sampler_states());
        assert_eq!((s.filter, s.address, s.max_lod), (0, [1, 1, 1], 0.0));
    }

    #[test]
    fn sdl2_blend_modes_map() {
        let mut rs = default_render_states(false, false);
        rs[d3drs::ALPHABLENDENABLE] = 1;
        rs[d3drs::SRCBLEND] = 5;
        rs[d3drs::DESTBLEND] = 6;
        rs[d3drs::SEPARATEALPHABLENDENABLE] = 1;
        rs[d3drs::SRCBLENDALPHA] = 2;
        rs[d3drs::DESTBLENDALPHA] = 6;
        let b = blend_desc(&rs, [true, false, false, false]);
        let t = b.targets[0];
        assert!(t.enable);
        assert_eq!(
            (t.src, t.dst, t.op, t.src_alpha, t.dst_alpha),
            (5, 6, 1, 2, 6)
        );
        assert_eq!(t.write_mask, 0x7); // X8 target: alpha stays 1
        assert!(b.independent_blend);
        rs[d3drs::SRCBLEND] = 12; // BOTHSRCALPHA
        rs[d3drs::SEPARATEALPHABLENDENABLE] = 0;
        rs[d3drs::SRCBLEND] = 3;
        let t = blend_desc(&rs, [false; 4]).targets[0];
        assert_eq!((t.src, t.src_alpha), (3, 5));
        rs[d3drs::SRCBLEND] = 12;
        let t = blend_desc(&rs, [false; 4]).targets[0];
        assert_eq!((t.src, t.dst), (5, 6));
    }

    #[test]
    fn samplers_states_and_bias() {
        let mut ss = default_sampler_states();
        ss[d3dsamp::MINFILTER] = 2;
        ss[d3dsamp::MAGFILTER] = 2;
        ss[d3dsamp::MIPFILTER] = 2;
        ss[d3dsamp::ADDRESSU] = 3;
        ss[d3dsamp::BORDERCOLOR] = 0x80ff_0000;
        let s = sampler_desc(&ss);
        assert_eq!(s.filter, 0x15);
        assert_eq!(s.address[0], 3);
        assert_eq!(s.max_lod, f32::MAX);
        assert_eq!(s.border[0], 1.0);
        ss[d3dsamp::MINFILTER] = 3;
        ss[d3dsamp::MAXANISOTROPY] = 8;
        assert_eq!(sampler_desc(&ss).filter, 0x55);
        let mut rs = default_render_states(true, false);
        rs[d3drs::DEPTHBIAS] = (-0.0001f32).to_bits();
        assert_eq!(rasterizer_desc(&rs, 16).depth_bias, -7);
        rs[d3drs::CULLMODE] = 1;
        assert_eq!(rasterizer_desc(&rs, 24).cull, 1);
    }

    #[test]
    fn two_sided_stencil_uses_ccw_states_for_back_faces() {
        let mut rs = default_render_states(true, false);
        rs[d3drs::STENCILENABLE] = 1;
        rs[d3drs::STENCILPASS] = 3;
        rs[d3drs::TWOSIDEDSTENCILMODE] = 1;
        rs[d3drs::CCW_STENCILPASS] = 7;
        let d = depth_stencil_desc(&rs, true, true);
        assert!(d.stencil_enable);
        assert_eq!((d.front.pass, d.back.pass), (3, 7));
        assert!(!depth_stencil_desc(&rs, true, false).stencil_enable);
    }
}

//! The Direct3D 9 enum values the fixed-function pipeline reads (d3d9types.h), as plain
//! integers so the device code can index its raw state arrays with them.

/// D3DRENDERSTATETYPE (indices into the 256-entry render state array).
pub mod rs {
    pub const SHADEMODE: usize = 9;
    pub const ALPHATESTENABLE: usize = 15;
    pub const ALPHAREF: usize = 24;
    pub const ALPHAFUNC: usize = 25;
    pub const FOGENABLE: usize = 28;
    pub const SPECULARENABLE: usize = 29;
    pub const FOGCOLOR: usize = 34;
    pub const FOGTABLEMODE: usize = 35;
    /// float bits
    pub const FOGSTART: usize = 36;
    /// float bits
    pub const FOGEND: usize = 37;
    /// float bits
    pub const FOGDENSITY: usize = 38;
    pub const RANGEFOGENABLE: usize = 48;
    pub const TEXTUREFACTOR: usize = 60;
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
    pub const INDEXEDVERTEXBLENDENABLE: usize = 167;
    /// float bits
    pub const TWEENFACTOR: usize = 170;
}

/// D3DVERTEXBLENDFLAGS (D3DRS_VERTEXBLEND) beside `D3DVBF_1WEIGHTS` to `3WEIGHTS` (1 to 3).
pub mod vbf {
    pub const TWEENING: u32 = 255;
    pub const ZERO_WEIGHTS: u32 = 256;
}

/// D3DTEXTURESTAGESTATETYPE (indices into a stage's 33-entry state array).
pub mod tss {
    pub const COLOROP: usize = 1;
    pub const COLORARG1: usize = 2;
    pub const COLORARG2: usize = 3;
    pub const ALPHAOP: usize = 4;
    pub const ALPHAARG1: usize = 5;
    pub const ALPHAARG2: usize = 6;
    /// float bits
    pub const BUMPENVMAT00: usize = 7;
    pub const BUMPENVMAT01: usize = 8;
    pub const BUMPENVMAT10: usize = 9;
    pub const BUMPENVMAT11: usize = 10;
    pub const TEXCOORDINDEX: usize = 11;
    /// float bits
    pub const BUMPENVLSCALE: usize = 22;
    pub const BUMPENVLOFFSET: usize = 23;
    pub const TEXTURETRANSFORMFLAGS: usize = 24;
    pub const COLORARG0: usize = 26;
    pub const ALPHAARG0: usize = 27;
    pub const RESULTARG: usize = 28;
    /// D3DCOLOR
    pub const CONSTANT: usize = 32;
}

/// D3DTEXTUREOP.
pub mod top {
    pub const DISABLE: u32 = 1;
    pub const SELECTARG1: u32 = 2;
    pub const SELECTARG2: u32 = 3;
    pub const MODULATE: u32 = 4;
    pub const MODULATE2X: u32 = 5;
    pub const MODULATE4X: u32 = 6;
    pub const ADD: u32 = 7;
    pub const ADDSIGNED: u32 = 8;
    pub const ADDSIGNED2X: u32 = 9;
    pub const SUBTRACT: u32 = 10;
    pub const ADDSMOOTH: u32 = 11;
    pub const BLENDDIFFUSEALPHA: u32 = 12;
    pub const BLENDTEXTUREALPHA: u32 = 13;
    pub const BLENDFACTORALPHA: u32 = 14;
    pub const BLENDTEXTUREALPHAPM: u32 = 15;
    pub const BLENDCURRENTALPHA: u32 = 16;
    pub const PREMODULATE: u32 = 17;
    pub const MODULATEALPHA_ADDCOLOR: u32 = 18;
    pub const MODULATECOLOR_ADDALPHA: u32 = 19;
    pub const MODULATEINVALPHA_ADDCOLOR: u32 = 20;
    pub const MODULATEINVCOLOR_ADDALPHA: u32 = 21;
    pub const BUMPENVMAP: u32 = 22;
    pub const BUMPENVMAPLUMINANCE: u32 = 23;
    pub const DOTPRODUCT3: u32 = 24;
    pub const MULTIPLYADD: u32 = 25;
    pub const LERP: u32 = 26;
}

/// D3DTA_* texture stage arguments.
pub mod ta {
    pub const SELECTMASK: u32 = 0xf;
    pub const DIFFUSE: u32 = 0;
    pub const CURRENT: u32 = 1;
    pub const TEXTURE: u32 = 2;
    pub const TFACTOR: u32 = 3;
    pub const SPECULAR: u32 = 4;
    pub const TEMP: u32 = 5;
    pub const CONSTANT: u32 = 6;
    pub const COMPLEMENT: u32 = 0x10;
    pub const ALPHAREPLICATE: u32 = 0x20;
}

/// D3DTEXTURETRANSFORMFLAGS.
pub mod ttff {
    pub const DISABLE: u32 = 0;
    pub const COUNT1: u32 = 1;
    pub const COUNT2: u32 = 2;
    pub const COUNT3: u32 = 3;
    pub const COUNT4: u32 = 4;
    pub const PROJECTED: u32 = 256;
}

/// D3DTSS_TCI_* (high word of D3DTSS_TEXCOORDINDEX).
pub mod tci {
    pub const PASSTHRU: u32 = 0;
    pub const CAMERASPACENORMAL: u32 = 0x10000;
    pub const CAMERASPACEPOSITION: u32 = 0x20000;
    pub const CAMERASPACEREFLECTIONVECTOR: u32 = 0x30000;
    pub const SPHEREMAP: u32 = 0x40000;
}

/// D3DMATERIALCOLORSOURCE.
pub mod mcs {
    pub const MATERIAL: u32 = 0;
    pub const COLOR1: u32 = 1;
    pub const COLOR2: u32 = 2;
}

/// D3DFOGMODE.
pub mod fog {
    pub const NONE: u32 = 0;
    pub const EXP: u32 = 1;
    pub const EXP2: u32 = 2;
    pub const LINEAR: u32 = 3;
}

/// D3DLIGHTTYPE.
pub mod light {
    pub const POINT: u32 = 1;
    pub const SPOT: u32 = 2;
    pub const DIRECTIONAL: u32 = 3;
}

/// D3DSHADEMODE.
pub mod shade {
    pub const FLAT: u32 = 1;
    pub const GOURAUD: u32 = 2;
    pub const PHONG: u32 = 3;
}

/// D3DCOLOR (0xAARRGGBB) -> rgba floats.
pub fn color(c: u32) -> [f32; 4] {
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    [ch(16), ch(8), ch(0), ch(24)]
}

/// The D3D9 device defaults of every state this module reads (the rest stay 0): a
/// freshly created device, or a test, starts from these.
pub fn default_render_states() -> [u32; 256] {
    let mut s = [0u32; 256];
    s[rs::SHADEMODE] = shade::GOURAUD;
    s[rs::ALPHAFUNC] = crate::abi::cmp::ALWAYS as u32;
    s[rs::FOGEND] = 1.0f32.to_bits();
    s[rs::FOGDENSITY] = 1.0f32.to_bits();
    s[rs::TEXTUREFACTOR] = 0xffff_ffff;
    s[rs::LIGHTING] = 1;
    s[rs::COLORVERTEX] = 1;
    s[rs::LOCALVIEWER] = 1;
    s[rs::DIFFUSEMATERIALSOURCE] = mcs::COLOR1;
    s[rs::SPECULARMATERIALSOURCE] = mcs::COLOR2;
    s
}

/// D3D9 texture stage defaults: stage 0 MODULATE / SELECTARG1, the others DISABLE;
/// args TEXTURE / CURRENT, arg0 and result CURRENT, TEXCOORDINDEX = stage.
pub fn default_stage_states() -> [[u32; 33]; 8] {
    let mut s = [[0u32; 33]; 8];
    for (i, st) in s.iter_mut().enumerate() {
        st[tss::COLOROP] = if i == 0 { top::MODULATE } else { top::DISABLE };
        st[tss::ALPHAOP] = if i == 0 {
            top::SELECTARG1
        } else {
            top::DISABLE
        };
        st[tss::COLORARG1] = ta::TEXTURE;
        st[tss::COLORARG2] = ta::CURRENT;
        st[tss::ALPHAARG1] = ta::TEXTURE;
        st[tss::ALPHAARG2] = ta::CURRENT;
        st[tss::COLORARG0] = ta::CURRENT;
        st[tss::ALPHAARG0] = ta::CURRENT;
        st[tss::RESULTARG] = ta::CURRENT;
        st[tss::TEXCOORDINDEX] = i as u32;
    }
    s
}

//! D9N §6f S2b: GetDeviceCaps's D3DCAPS9 (com.rs caps and caps_for, d3d9-tables.md section P),
//! as the 76 words of the i686 structure.

/// D3DCAPS9 on i686: 76 u32 words (304 bytes).
pub const CAPS_WORDS: usize = 76;

/// VMMATE_D3D9_COMPAT's vertex texture filters: point or linear for min, mag and mip (com.rs
/// compat_caps).
const COMPAT_VERTEX_TEXTURE_FILTERS: u32 =
    0x100 | 0x200 | 0x1_0000 | 0x2_0000 | 0x100_0000 | 0x200_0000;

/// What a native device reports (com.rs caps).
pub fn caps() -> [u32; CAPS_WORDS] {
    caps_for(crate::d3d9::core::caps9(), crate::d3d9::core::compat9())
}

/// com.rs caps_for(caps_switch) in D3DCAPS9's field order, with compat_caps when compat.
pub fn caps_for(on: bool, compat: bool) -> [u32; CAPS_WORDS] {
    let pick = |a: u32, b: u32| if on { a } else { b };
    let f = f32::to_bits;
    [
        1,           // DeviceType: HAL
        0,           // AdapterOrdinal
        0,           // Caps
        0x6002_0000, // Caps2
        0x320,       // Caps3
        0x8000_000f, // PresentationIntervals
        0,           // CursorCaps
        0x19_aff0,   // DevCaps
        pick(0x2f_cef2, 0x2e_ccf2),
        pick(0x773_2190, 0x733_2191),
        0xff,     // ZCmpCaps
        0x3fff,   // SrcBlendCaps
        0x27ff,   // DestBlendCaps
        0xff,     // AlphaCmpCaps
        0x8_4208, // ShadeCaps
        pick(0x1_ecc5, 0x1_ec85),
        0x703_0700, // TextureFilterCaps
        0x703_0700, // CubeTextureFilterCaps
        0x303_0300, // VolumeTextureFilterCaps
        0x3f,       // TextureAddressCaps
        0x3f,       // VolumeTextureAddressCaps
        0x1f,       // LineCaps
        0x4000,     // MaxTextureWidth
        0x4000,     // MaxTextureHeight
        0x800,      // MaxVolumeExtent
        pick(0x2000, 0x8000),
        0x4000, // MaxTextureAspectRatio
        0x10,   // MaxAnisotropy
        f(1e10),
        f(-32768.0),
        f(-32768.0),
        f(if on { 32767.0 } else { 32768.0 }),
        f(if on { 32767.0 } else { 32768.0 }),
        f(0.0),    // ExtentsAdjust
        0x1ff,     // StencilCaps
        0x10_0008, // FVFCaps
        pick(0x3ff_ffff, 0x3fe_ffff),
        8, // MaxTextureBlendStages
        8, // MaxSimultaneousTextures
        pick(0x17b, 0x13b),
        8, // MaxActiveLights
        6, // MaxUserClipPlanes
        pick(4, 0),
        0, // MaxVertexBlendMatrixIndex
        f(vmmate_d3d9::ff::max_point_size(on)),
        pick(0x7f_ffff, 0xff_ffff),
        0xff_ffff, // MaxVertexIndex
        0x10,      // MaxStreams
        pick(0xffff, 0x400),
        0xfffe_0300, // VertexShaderVersion
        0x100,       // MaxVertexShaderConst
        0xffff_0300, // PixelShaderVersion
        f(if on { f32::MAX } else { 8.0 }),
        0x51,   // DevCaps2
        f(0.0), // MaxNpatchTessellationLevel
        0,      // Reserved5
        0,      // MasterAdapterOrdinal
        0,      // AdapterOrdinalInGroup
        1,      // NumberOfAdaptersInGroup
        pick(0x33f, 0x322),
        4,          // NumSimultaneousRTs
        0x300_0300, // StretchRectFilterCaps
        1,          // VS20Caps
        0x18,
        0x20,
        4,
        0x1f, // PS20Caps
        0x18,
        0x20,
        4,
        0x200,
        if compat {
            COMPAT_VERTEX_TEXTURE_FILTERS
        } else {
            0
        },
        pick(0xffff_ffff, 0xffff),
        pick(0xffff_ffff, 0xffff),
        0x8000, // MaxVertexShader30InstructionSlots
        0x8000, // MaxPixelShader30InstructionSlots
    ]
}

#[cfg(test)]
#[path = "d9caps_tests.rs"]
mod tests;

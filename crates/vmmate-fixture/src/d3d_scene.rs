// The `--d3d11-draw` scene, platform-independent so a host test (vmmate-display's
// gpu.rs, through `include!`) renders exactly these bytes on Metal and checks the colours
// scripts/e2e.py expects on screen.
//
// Shaders: hand-assembled SM4 DXBC (no fxc), generated from vmmate-gpu's
// tests/common/mod.rs `vertex_shader()` / `pixel_shader()` (checksummed containers):
//   vs_4_0: o0 = float4(v0.xy, 0, 1); o1 = v1 * cb0[0]   (POSITION float2, COLOR float4)
//   ps_4_0: o0 = v1 + cb0[0]
// Frame: clear blue, one triangle (-0.5,-0.5) (0,0.5) (0.5,-0.5) (clockwise as seen: the
// front face under the default rasterizer state, as on Windows) with vertex colour
// (0.4, 0.2, 0.5, 1), VS constant buffer (0.5, 1, 1, 1), PS constant buffer
// (0.4, 0, -0.3, 0) -> (0.6, 0.2, 0.2, 1) = RGB (153, 51, 51) inside the triangle.

#[rustfmt::skip]
pub const SCENE_VS: [u32; 82] = [0x43425844, 0x91b31a77, 0x0ec49097, 0x7c425393, 0x993b31a1, 0x00000001, 0x00000148, 0x00000003, 0x0000002c, 0x0000007c, 0x000000d0, 0x4e475349, 0x00000048, 0x00000002, 0x00000008, 0x00000038, 0x00000000, 0x00000000, 0x00000003, 0x00000000, 0x00000303, 0x00000041, 0x00000000, 0x00000000, 0x00000003, 0x00000001, 0x00000f0f, 0x49534f50, 0x4e4f4954, 0x4c4f4300, 0xab00524f, 0x4e47534f, 0x0000004c, 0x00000002, 0x00000008, 0x00000038, 0x00000000, 0x00000001, 0x00000003, 0x00000000, 0x00000f0f, 0x00000044, 0x00000000, 0x00000000, 0x00000003, 0x00000001, 0x00000f0f, 0x505f5653, 0x7469736f, 0x006e6f69, 0x4f4c4f43, 0xabab0052, 0x52444853, 0x00000070, 0x00010040, 0x0000001c, 0x04000059, 0x00208e46, 0x00000000, 0x00000001, 0x05000036, 0x00102032, 0x00000000, 0x00101046, 0x00000000, 0x08000036, 0x001020c2, 0x00000000, 0x00004e46, 0x00000000, 0x00000000, 0x00000000, 0x3f800000, 0x08000038, 0x001020f2, 0x00000001, 0x00101e46, 0x00000001, 0x00208e46, 0x00000000, 0x00000000, 0x0100003e];

#[rustfmt::skip]
pub const SCENE_PS: [u32; 62] = [0x43425844, 0x4c7c4c8e, 0xb7d41ac5, 0xa530bc1c, 0x9b0d62ea, 0x00000001, 0x000000f8, 0x00000003, 0x0000002c, 0x00000080, 0x000000b4, 0x4e475349, 0x0000004c, 0x00000002, 0x00000008, 0x00000038, 0x00000000, 0x00000001, 0x00000003, 0x00000000, 0x00000f0f, 0x00000044, 0x00000000, 0x00000000, 0x00000003, 0x00000001, 0x00000f0f, 0x505f5653, 0x7469736f, 0x006e6f69, 0x4f4c4f43, 0xabab0052, 0x4e47534f, 0x0000002c, 0x00000001, 0x00000008, 0x00000020, 0x00000000, 0x00000040, 0x00000003, 0x00000000, 0x00000f0f, 0x545f5653, 0x65677261, 0xabab0074, 0x52444853, 0x0000003c, 0x00000040, 0x0000000f, 0x04000059, 0x00208e46, 0x00000000, 0x00000001, 0x08000000, 0x001020f2, 0x00000000, 0x00101e46, 0x00000001, 0x00208e46, 0x00000000, 0x00000000, 0x0100003e];

/// POSITION float2 + COLOR float4 per vertex (24-byte stride).
#[rustfmt::skip]
pub const SCENE_VERTICES: [f32; 18] = [
    -0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
     0.0,  0.5,  0.4, 0.2, 0.5, 1.0,
     0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
];
pub const SCENE_STRIDE: u32 = 24;
pub const SCENE_VS_CB: [f32; 4] = [0.5, 1.0, 1.0, 1.0];
pub const SCENE_PS_CB: [f32; 4] = [0.4, 0.0, -0.3, 0.0];
pub const SCENE_CLEAR: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
/// Expected RGB inside the triangle and of the clear.
pub const SCENE_INSIDE_RGB: [u8; 3] = [153, 51, 51];
pub const SCENE_CLEAR_RGB: [u8; 3] = [0, 0, 255];

/// Little-endian bytes of a word or float table (DXBC, vertex and constant data).
pub fn scene_bytes<T: Copy + Into<SceneWord>>(v: &[T]) -> Vec<u8> {
    v.iter().flat_map(|w| (*w).into().0.to_le_bytes()).collect()
}

/// A 32-bit word (u32 as is, f32 by its bits).
pub struct SceneWord(pub u32);

impl From<u32> for SceneWord {
    fn from(v: u32) -> Self {
        SceneWord(v)
    }
}

impl From<f32> for SceneWord {
    fn from(v: f32) -> Self {
        SceneWord(v.to_bits())
    }
}

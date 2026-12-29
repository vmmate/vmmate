// The `--d3d11-compute` scene, platform-independent so a host test (vmmate-gpu's
// tests/fixture_compute.rs, through `#[path]`) runs exactly these shaders through the
// recorder and the Metal executor and checks the values scripts/e2e.py expects.
//
// Shaders: hand-assembled SM5 DXBC (no fxc; the host test checks these words are what
// vmmate-dxbc's assembler produces):
//   CS_FILL [8,8,1]: RWTexture2D<float4> u0[x, y] = FILL_A if ((x >> 4) ^ (y >> 4)) & 1
//                    else FILL_B (16-pixel checkerboard; out-of-range threads dropped)
//   CS_COPY [64,1,1]: RWByteAddressBuffer u0 word i = ByteAddressBuffer t0 word i
//                    (the d3d_scene triangle's vertices into the vertex buffer it draws)
//   CS_SUM  [64,1,1]: u0 word i = t0 word i * 3 + 1 (run by DispatchIndirect)
// Frame: CS_FILL into an R8G8B8A8 UAV texture, CopyResource into the back buffer,
// CS_COPY into the vertex buffer, the d3d_scene triangle drawn from it (no clear),
// Present. Once at start: CS_SUM over SUM_WORDS words with indirect arguments
// SUM_ARGS, ClearUnorderedAccessViewUint of the first CLEARED words to CLEAR_VALUE,
// CopyResource to a staging buffer, Map(READ): `sum_expected` exactly.

#[rustfmt::skip]
pub const CS_FILL: [u32; 78] = [0x43425844, 0x13bee87a, 0x086f7695, 0x8d2bdd34, 0xa3a8e49e, 0x00000001, 0x00000138, 0x00000003, 0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000, 0x00000008, 0x4e47534f, 0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x000000e4, 0x00050050, 0x00000039, 0x02000068, 0x00000002, 0x0400009b, 0x00000008, 0x00000008, 0x00000001, 0x0400189c, 0x0011e000, 0x00000000, 0x00005555, 0x09000055, 0x00100032, 0x00000000, 0x00020046, 0x00004002, 0x00000004, 0x00000004, 0x00000000, 0x00000000, 0x07000057, 0x00100012, 0x00000000, 0x0010000a, 0x00000000, 0x0010001a, 0x00000000, 0x07000001, 0x00100012, 0x00000000, 0x0010000a, 0x00000000, 0x00004001, 0x00000001, 0x0f000037, 0x001000f2, 0x00000001, 0x00100006, 0x00000000, 0x00004002, 0x00000000, 0x3f4ccccd, 0x3ecccccd, 0x3f800000, 0x00004002, 0x3f19999a, 0x00000000, 0x3f4ccccd, 0x3f800000, 0x060000a4, 0x0011e0f2, 0x00000000, 0x00020546, 0x00100e46, 0x00000001, 0x0100003e];

#[rustfmt::skip]
pub const CS_COPY: [u32; 56] = [0x43425844, 0xdbc8644c, 0x64fe0863, 0xdbf9815d, 0xe909b36a, 0x00000001, 0x000000e0, 0x00000003, 0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000, 0x00000008, 0x4e47534f, 0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x0000008c, 0x00050050, 0x00000023, 0x02000068, 0x00000002, 0x0400009b, 0x00000040, 0x00000001, 0x00000001, 0x030000a1, 0x00107000, 0x00000000, 0x0300009d, 0x0011e000, 0x00000000, 0x06000029, 0x00100012, 0x00000000, 0x00020006, 0x00004001, 0x00000002, 0x070000a5, 0x00100012, 0x00000001, 0x0010000a, 0x00000000, 0x00107006, 0x00000000, 0x070000a6, 0x0011e012, 0x00000000, 0x0010000a, 0x00000000, 0x0010000a, 0x00000001, 0x0100003e];

#[rustfmt::skip]
pub const CS_SUM: [u32; 65] = [0x43425844, 0x51a14b23, 0xfe19fe8e, 0x59f5a8b7, 0xbe4fd5c8, 0x00000001, 0x00000104, 0x00000003, 0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000, 0x00000008, 0x4e47534f, 0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x000000b0, 0x00050050, 0x0000002c, 0x02000068, 0x00000002, 0x0400009b, 0x00000040, 0x00000001, 0x00000001, 0x030000a1, 0x00107000, 0x00000000, 0x0300009d, 0x0011e000, 0x00000000, 0x06000029, 0x00100012, 0x00000000, 0x00020006, 0x00004001, 0x00000002, 0x070000a5, 0x00100012, 0x00000001, 0x0010000a, 0x00000000, 0x00107006, 0x00000000, 0x09000023, 0x00100012, 0x00000001, 0x0010000a, 0x00000001, 0x00004001, 0x00000003, 0x00004001, 0x00000001, 0x070000a6, 0x0011e012, 0x00000000, 0x0010000a, 0x00000000, 0x0010000a, 0x00000001, 0x0100003e];

/// Checkerboard colours (unorm8 exact: 0.8 * 255 = 204, 0.4 * 255 = 102, 0.6 * 255 = 153).
pub const FILL_A: [f32; 4] = [0.0, 0.8, 0.4, 1.0];
pub const FILL_B: [f32; 4] = [0.6, 0.0, 0.8, 1.0];
pub const FILL_A_RGB: [u8; 3] = [0, 204, 102];
pub const FILL_B_RGB: [u8; 3] = [153, 0, 204];
/// Checkerboard cell size in pixels (a power of two: the shader shifts by 4).
pub const CELL: u32 = 16;

/// RGB of client pixel (x, y) outside the triangle.
pub fn fill_rgb(x: u32, y: u32) -> [u8; 3] {
    if ((x / CELL) ^ (y / CELL)) & 1 != 0 {
        FILL_A_RGB
    } else {
        FILL_B_RGB
    }
}

/// CS_SUM: words, indirect thread groups (64 threads each), cleared prefix.
pub const SUM_WORDS: u32 = 256;
pub const SUM_ARGS: [u32; 3] = [SUM_WORDS / 64, 1, 1];
pub const CLEARED: u32 = 16;
pub const CLEAR_VALUE: u32 = 0x00c1_ea2d;

pub fn sum_input(i: u32) -> u32 {
    i.wrapping_mul(2_654_435_761)
}

pub fn sum_expected(i: u32) -> u32 {
    if i < CLEARED {
        CLEAR_VALUE
    } else {
        sum_input(i).wrapping_mul(3).wrapping_add(1)
    }
}

/// Dispatches timed by the fixture (the in-app per-dispatch cost under Rosetta).
pub const BENCH_DISPATCHES: u32 = 2000;

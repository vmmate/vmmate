//! Direct3D 8 on VMMate's Direct3D 9: the translation rules, pure and host-tested.
//!
//! The Windows-side COM layer (`vmmate-d3d/src/d3d8`) wraps VMMate's own `IDirect3D9`
//! objects in the D3D8 interfaces and uses these functions for everything that differs
//! between the two APIs: presentation parameters and their swap interval, the D3D8-only
//! render states, texture-stage states that became sampler states, D3D8 vertex shader
//! declarations (`D3DVSD_*` tokens) and their bytecode (no `dcl` instructions), caps and
//! the D3D8 resource descriptions, as d3d9-tables.md sections D, I, P and T specify them from
//! Microsoft's DirectX 8.1 documentation and SDK headers.

const RESERVED0: u32 = 1;
const SHADER_HANDLE_TAG: u32 = 0x8000_0000 | RESERVED0;
const SHADER_SLOT_MASK: u32 = (1 << 30) - 1;

/// Handle of the vertex or pixel shader in creation slot `slot` (bits 31 and 0 set, 30-bit slot
/// in bits 1..=30); `None` when `slot` does not fit.
pub fn shader_handle(slot: usize) -> Option<u32> {
    let slot = u32::try_from(slot).ok()?;
    (slot <= SHADER_SLOT_MASK).then_some(SHADER_HANDLE_TAG | (slot << 1))
}

/// Creation slot of a candidate shader handle (bits 31 and 0 set, 30-bit slot in bits 1..=30);
/// `None` for any other word.
pub fn shader_slot(handle: u32) -> Option<usize> {
    (handle & SHADER_HANDLE_TAG == SHADER_HANDLE_TAG)
        .then_some(((handle >> 1) & SHADER_SLOT_MASK) as usize)
}

/// Strict SDK-layout screen for D3D8 fixed-function vertex format (FVF) words (test helper only).
#[cfg(test)]
fn valid_fvf(word: u32) -> bool {
    const POSITION: u32 = 0x000e;
    const XYZRHW: u32 = 0x0004;
    const XYZB1: u32 = 0x0006;
    const NORMAL: u32 = 0x0010;
    const LASTBETA_UBYTE4: u32 = 0x1000;
    const RESERVED2: u32 = 0xe000;
    let position = word & POSITION;
    let count = (word >> 8) & 0xf;
    let dimensions = word >> 16;
    word & (RESERVED0 | RESERVED2) == 0
        && position != 0
        && (position != XYZRHW || word & NORMAL == 0)
        && (position >= XYZB1 || word & LASTBETA_UBYTE4 == 0)
        && count <= 8
        && dimensions >> (2 * count) == 0
}

pub const D3DPRESENT_INTERVAL_DEFAULT: u32 = 0;
pub const D3DPRESENT_INTERVAL_ONE: u32 = 1;
pub const D3DPRESENT_INTERVAL_TWO: u32 = 2;
pub const D3DPRESENT_INTERVAL_THREE: u32 = 4;
pub const D3DPRESENT_INTERVAL_FOUR: u32 = 8;
pub const D3DPRESENT_INTERVAL_IMMEDIATE: u32 = 0x8000_0000;

pub const D3DSWAPEFFECT_DISCARD: u32 = 1;
pub const D3DSWAPEFFECT_FLIP: u32 = 2;
pub const D3DSWAPEFFECT_COPY: u32 = 3;
pub const D3DSWAPEFFECT_COPY_VSYNC: u32 = 4;

const D3DERR_INVALIDCALL: i32 = 0x8876_086c_u32 as i32;

/// The D3D8 present parameters' fields that differ from D3D9's, resolved: what D3D9's
/// `D3DPRESENT_PARAMETERS` gets for SwapEffect, BackBufferCount and PresentationInterval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Present9 {
    pub swap_effect: u32,
    pub back_buffers: u32,
    pub interval: u32,
}

/// D3D8 presentation parameters (`CreateDevice`, `Reset`, `CreateAdditionalSwapChain`):
/// d3d9-tables.md F8-6.
pub fn present_params(
    windowed: bool,
    swap_effect: u32,
    back_buffers: u32,
    fs_interval: u32,
    vsync_windowed: bool,
) -> Result<Present9, i32> {
    // F8-6: a count of 0 means 1
    let back_buffers = back_buffers.max(1);
    let copy = matches!(swap_effect, D3DSWAPEFFECT_COPY | D3DSWAPEFFECT_COPY_VSYNC);
    // F8-6: swap effects 1 to 4; at most 3 back buffers, exactly 1 with COPY or COPY_VSYNC
    if !(D3DSWAPEFFECT_DISCARD..=D3DSWAPEFFECT_COPY_VSYNC).contains(&swap_effect)
        || back_buffers > 3
        || (copy && back_buffers > 1)
    {
        return Err(D3DERR_INVALIDCALL);
    }
    // F8-6: the interval field is checked windowed too
    if !matches!(
        fs_interval,
        D3DPRESENT_INTERVAL_DEFAULT
            | D3DPRESENT_INTERVAL_ONE
            | D3DPRESENT_INTERVAL_TWO
            | D3DPRESENT_INTERVAL_THREE
            | D3DPRESENT_INTERVAL_FOUR
            | D3DPRESENT_INTERVAL_IMMEDIATE
    ) {
        return Err(D3DERR_INVALIDCALL);
    }
    let copy_vsync = swap_effect == D3DSWAPEFFECT_COPY_VSYNC;
    // F8-6: full screen presents at the given interval; windowed at ONE with COPY_VSYNC or
    // VMMATE_D3D8_VSYNC=1, else IMMEDIATE (OWN pacing)
    let interval = if !windowed {
        fs_interval
    } else if copy_vsync || vsync_windowed {
        D3DPRESENT_INTERVAL_ONE
    } else {
        D3DPRESENT_INTERVAL_IMMEDIATE
    };
    Ok(Present9 {
        // F8-6: Direct3D 9 gets COPY for COPY_VSYNC
        swap_effect: if copy_vsync {
            D3DSWAPEFFECT_COPY
        } else {
            swap_effect
        },
        back_buffers,
        interval,
    })
}

/// F8-3: whether a `LockRect` rectangle (left, top, right, bottom) may lock a standalone surface or
/// cube face of `width` x `height`: not negative at left or top, not empty, not past the surface.
pub fn lock_rect_ok(rect: [i32; 4], width: u32, height: u32) -> bool {
    let [l, t, r, b] = rect;
    l >= 0
        && t >= 0
        && l < r
        && t < b
        && i64::from(r) <= i64::from(width)
        && i64::from(b) <= i64::from(height)
}

/// F8-3: whether the Direct3D 8 face hands a 2D texture level's `LockRect` rectangle to Direct3D 9
/// as it is: inside the `width` x `height` level, not empty, and for a format of `block` (width,
/// height) texel blocks on their grid (left and top multiples of the block, right and bottom
/// multiples or the level's edge), which every pool accepts with [`level_lock_offset`]'s pointer.
/// Any other rectangle, which the face accepts unchecked, locks the whole level instead.
pub fn level_rect_direct(rect: [i32; 4], width: u32, height: u32, block: [u32; 2]) -> bool {
    let [l, t, r, b] = rect;
    let on = |v: i32, n: u32| i64::from(v).rem_euclid(i64::from(n.max(1))) == 0;
    lock_rect_ok(rect, width, height)
        && on(l, block[0])
        && on(t, block[1])
        && (on(r, block[0]) || i64::from(r) == i64::from(width))
        && (on(b, block[1]) || i64::from(b) == i64::from(height))
}

/// F8-3: the byte offset of a texture level's `LockRect` pointer from the whole level's, for any
/// rectangle (left, top, right, bottom): top x pitch + left x bytes per texel, or for a format of
/// `block` texel blocks of `block_bytes` floor(top / block height) x pitch + floor(left / block
/// width) x block bytes (LK-2's formula; negative for a negative left or top). ATI1N and ATI2N
/// pass a 1 x 1 block of one byte (AT-2). Only returned to the application, never dereferenced.
pub fn level_lock_offset(rect: [i32; 4], pitch: i32, block: [u32; 2], block_bytes: u32) -> i64 {
    let [l, t, ..] = rect;
    i64::from(t).div_euclid(i64::from(block[1].max(1))) * i64::from(pitch)
        + i64::from(l).div_euclid(i64::from(block[0].max(1))) * i64::from(block_bytes)
}

/// LK-4: the memory a lock of `rect` (left, top, right, bottom, inside the level) spans from the
/// pointer the lock returns, as (rows, bytes in each row), at the pitch the lock reports: per texel
/// for the [`Format::broken_pitch`] formats (AT-2: one byte per texel, offsets per texel), else in
/// the format's blocks, every block the rectangle touches (rows of 4 x 4 blocks for DXTn). Within
/// the level for every rectangle inside it, also one off the block grid; (0, 0) when empty.
pub fn lock_span(f: &crate::format::Format, rect: [u32; 4]) -> (usize, usize) {
    let [l, t, r, b] = rect;
    if r <= l || b <= t {
        return (0, 0);
    }
    if f.broken_pitch() {
        return ((b - t) as usize, (r - l) as usize);
    }
    let (bw, bh) = (f.block_w.max(1), f.block_h.max(1));
    let rows = b.div_ceil(bh) - t / bh;
    let cols = r.div_ceil(bw) - l / bw;
    (
        rows as usize,
        (cols as usize).saturating_mul(f.block_bytes as usize),
    )
}

/// F8-4: the destination rectangle of one `CopyRects` rectangle `src` (left, top, right, bottom)
/// placed at `dst` (x, y), when the source lies inside `src_size` and the destination inside
/// `dst_size` (both width, height); None otherwise (D3DERR_INVALIDCALL). An empty rectangle and
/// an inverted one are not contained (WIN: WP-20 step 7). F8-4a: with `blocks` (a format that
/// [`copies_blocks`]) both rectangles must also lie on the grid ([`copy_rect_on_grid`]).
pub fn copy_rect_dest(
    src: [i32; 4],
    dst: [i32; 2],
    src_size: [u32; 2],
    dst_size: [u32; 2],
    blocks: bool,
) -> Option<[i32; 4]> {
    let [l, t, r, b] = src;
    let [x, y] = dst;
    let inside = |l: i32, t: i32, r: i32, b: i32, [w, h]: [u32; 2]| {
        l >= 0
            && t >= 0
            && l < r
            && t < b
            && i64::from(r) <= i64::from(w)
            && i64::from(b) <= i64::from(h)
    };
    if !inside(l, t, r, b, src_size) {
        return None;
    }
    let dr = x.checked_add(r - l)?;
    let db = y.checked_add(b - t)?;
    let d = [x, y, dr, db];
    (inside(x, y, dr, db, dst_size) && (!blocks || copy_rect_on_grid(src, d, src_size, dst_size)))
        .then_some(d)
}

/// F8-4a: the formats whose `CopyRects` copies whole 4 x 4 blocks: DXT1 to DXT5, and ATI1N and
/// ATI2N (BC4 and BC5, AT-1; only while `VMMATE_D3D9_CAPS=1` makes surfaces of theirs, AT-2).
pub fn copies_blocks(format: u32) -> bool {
    use crate::format::d3dfmt as d;
    matches!(
        format,
        d::DXT1 | d::DXT2 | d::DXT3 | d::DXT4 | d::DXT5 | d::ATI1 | d::ATI2
    )
}

/// F8-4a: whether a `CopyRects` rectangle `src` and its destination `dst` (both inside their
/// surfaces, F8-4) lie on the 4 x 4 block grid: the source's left and top and the destination's
/// left and top (the point) multiples of 4, and each right and bottom a multiple of 4 or its own
/// surface's edge (`src_size`, `dst_size`: width, height).
pub fn copy_rect_on_grid(
    src: [i32; 4],
    dst: [i32; 4],
    src_size: [u32; 2],
    dst_size: [u32; 2],
) -> bool {
    let on = |v: i32| v.rem_euclid(4) == 0;
    let ends = |v: i32, edge: u32| on(v) || i64::from(v) == i64::from(edge);
    let fits =
        |[l, t, r, b]: [i32; 4], [w, h]: [u32; 2]| on(l) && on(t) && ends(r, w) && ends(b, h);
    fits(src, src_size) && fits(dst, dst_size)
}

/// F8-4a: the CPU copy of block-format memory: the 4 x 4 blocks the texel rectangle `src_rect`
/// (on the grid, [`copy_rect_on_grid`]) covers in `src`, whose rows of blocks lie `src_pitch`
/// bytes apart, go to the blocks at the texel point `dst_at` in `dst` (`dst_pitch`), with
/// `block_bytes` per block. False, with nothing copied, when a row would fall outside either slice.
pub fn copy_blocks(
    src: &[u8],
    src_pitch: usize,
    src_rect: [u32; 4],
    dst: &mut [u8],
    dst_pitch: usize,
    dst_at: [u32; 2],
    block_bytes: usize,
) -> bool {
    let [l, t, r, b] = src_rect.map(|v| v as usize);
    let (x, y) = (dst_at[0] as usize / 4, dst_at[1] as usize / 4);
    let (cols, rows) = (
        r.div_ceil(4).saturating_sub(l / 4),
        b.div_ceil(4).saturating_sub(t / 4),
    );
    let Some(row) = cols.checked_mul(block_bytes) else {
        return false;
    };
    let at = |by: usize, bx: usize, pitch: usize| {
        by.checked_mul(pitch)?
            .checked_add(bx.checked_mul(block_bytes)?)
    };
    let span = |by: usize, bx: usize, pitch: usize, len: usize| {
        let o = at(by, bx, pitch)?;
        (o.checked_add(row)? <= len).then_some(o)
    };
    let fits = |by0: usize, bx: usize, pitch: usize, len: usize| {
        rows == 0 || span(by0 + rows - 1, bx, pitch, len).is_some()
    };
    if !fits(t / 4, l / 4, src_pitch, src.len()) || !fits(y, x, dst_pitch, dst.len()) {
        return false;
    }
    for i in 0..rows {
        let (Some(so), Some(d0)) = (
            span(t / 4 + i, l / 4, src_pitch, src.len()),
            span(y + i, x, dst_pitch, dst.len()),
        ) else {
            return false;
        };
        dst[d0..d0 + row].copy_from_slice(&src[so..so + row]);
    }
    true
}

/// The D3D9 swap effect reported back to a D3D8 app for its own swap effect (COPY_VSYNC is
/// remembered by the swap chain wrapper, not by D3D9).
pub fn swap_effect_back(swap9: u32, was_copy_vsync: bool) -> u32 {
    if was_copy_vsync && swap9 == D3DSWAPEFFECT_COPY {
        D3DSWAPEFFECT_COPY_VSYNC
    } else {
        swap9
    }
}

const X8R8G8B8: u32 = 22;
const A8R8G8B8: u32 = 21;
const R5G6B5: u32 = 23;
const X1R5G5B5: u32 = 24;
const A1R5G5B5: u32 = 25;

/// D3D8 `CheckDeviceType` format pairing screen: the five directed `(display, back_buffer)` RGB
/// candidate pairs passed to D3D9.
pub fn device_type_ok(display: u32, back_buffer: u32) -> bool {
    matches!(
        (display, back_buffer),
        (X8R8G8B8, X8R8G8B8 | A8R8G8B8) | (R5G6B5, R5G6B5) | (X1R5G5B5, X1R5G5B5 | A1R5G5B5)
    )
}

pub const D3DRS_POINTSIZE_MIN: u32 = 155;

/// D3D8's render state defaults where they differ from D3D9's (d3d9-tables.md F8-8): set after
/// Direct3D 9's `CreateDevice` and every `Reset`.
pub const DEFAULT_STATES: [(u32, u32); 1] = [(D3DRS_POINTSIZE_MIN, 0.0f32.to_bits())];

pub const D3DRS_POINTSIZE_MAX: u32 = 166;
/// D3DCAPS9's MaxPointSize, as a dword index (CP-1 row 44).
pub const CAPS9_MAX_POINT_SIZE: usize = 44;

/// CP-1b through F8-8: a new or Reset device's `D3DRS_POINTSIZE_MAX` is the `MaxPointSize` the
/// device advertises (`caps9`, the D3DCAPS9 dwords): 511.0 with `VMMATE_D3D9_CAPS=1` and 256.0
/// without. None when the caps are too short to hold it.
pub fn point_size_max_default(caps9: &[u32]) -> Option<(u32, u32)> {
    caps9
        .get(CAPS9_MAX_POINT_SIZE)
        .map(|&m| (D3DRS_POINTSIZE_MAX, m))
}

// ------------------------------------------------------------------ render states

pub const D3DRS_LINEPATTERN: u32 = 10;
pub const D3DRS_ZVISIBLE: u32 = 30;
pub const D3DRS_EDGEANTIALIAS: u32 = 40;
pub const D3DRS_ZBIAS: u32 = 47;
pub const D3DRS_SOFTWAREVERTEXPROCESSING: u32 = 153;
pub const D3DRS_PATCHSEGMENTS: u32 = 164;
pub const D3DRS_DEPTHBIAS: u32 = 195;

/// D3D7's and D3D8's integer z-bias in D3D9 depth-bias units: d3d9-tables.md ZB-2 (section I),
/// an OWN value derived in the rule: one unit is s = 2^-15 (D15S1's depth step, the coarsest of the
/// Direct3D 8 depth formats), toward the viewer, so DEPTHBIAS is -n * 2^-15 (ZB-1, F8-9).
pub const ZBIAS_SCALE: f32 = -1.0 / 32768.0;

/// What a D3D8 `SetRenderState` becomes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rs {
    /// The same state number and value in D3D9.
    Same(u32, u32),
    /// `D3DRS_ZBIAS`: D3D9 `D3DRS_DEPTHBIAS` with this float (bits in the u32).
    DepthBias(u32),
    /// `D3DRS_SOFTWAREVERTEXPROCESSING`: `SetSoftwareVertexProcessing`.
    SoftwareVp(bool),
    /// Accepted and remembered for `GetRenderState`, no D3D9 equivalent
    /// (LINEPATTERN, ZVISIBLE, EDGEANTIALIAS, PATCHSEGMENTS).
    Kept,
}

pub fn render_state(state: u32, value: u32) -> Rs {
    match state {
        D3DRS_ZBIAS => Rs::DepthBias((value as f32 * ZBIAS_SCALE).to_bits()),
        D3DRS_SOFTWAREVERTEXPROCESSING => Rs::SoftwareVp(value != 0),
        D3DRS_LINEPATTERN | D3DRS_ZVISIBLE | D3DRS_EDGEANTIALIAS | D3DRS_PATCHSEGMENTS => Rs::Kept,
        _ => Rs::Same(state, value),
    }
}

/// The Direct3D 8 states that Direct3D 9 does not have, at their starting values (F8-8):
/// LINEPATTERN 0, EDGEANTIALIAS FALSE and PATCHSEGMENTS 1.0f from MS8, ZVISIBLE 0 (WIN: WP-20
/// step 8). A successful Reset sets them to these values again (WIN: step 8).
pub const D3D8_ONLY_DEFAULTS: [(u32, u32); 4] = [
    (D3DRS_LINEPATTERN, 0),
    (D3DRS_ZVISIBLE, 0),
    (D3DRS_EDGEANTIALIAS, 0),
    (D3DRS_PATCHSEGMENTS, 0x3F80_0000),
];

/// ZB-3: `GetRenderState(D3DRS_ZBIAS)` returns the value last set, in or out of 0 to 16, while
/// D3D9's depth bias still holds what that Set made of it; otherwise (a state block applied
/// another) the integer the depth bias stands for.
pub fn zbias_get(last_set: u32, depth_bias_bits: u32) -> u32 {
    match render_state(D3DRS_ZBIAS, last_set) {
        Rs::DepthBias(b) if b == depth_bias_bits => last_set,
        _ => zbias_from_depth_bias(depth_bias_bits),
    }
}

/// D3D8 `GetRenderState(D3DRS_ZBIAS)` from D3D9's depth bias bits.
pub fn zbias_from_depth_bias(bits: u32) -> u32 {
    let v = (f32::from_bits(bits) / ZBIAS_SCALE).round();
    if v.is_finite() && v >= 0.0 {
        v as u32
    } else {
        0
    }
}

/// A D3D8 texture-stage state: still a stage state, or a D3D9 sampler state
/// (D3DTSS_ADDRESSU.. MAXANISOTROPY and ADDRESSW moved to `SetSamplerState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tss {
    Stage(u32),
    Sampler(u32),
}

pub fn texture_stage_state(state: u32) -> Tss {
    match state {
        13 => Tss::Sampler(1),  // ADDRESSU
        14 => Tss::Sampler(2),  // ADDRESSV
        15 => Tss::Sampler(4),  // BORDERCOLOR
        16 => Tss::Sampler(5),  // MAGFILTER
        17 => Tss::Sampler(6),  // MINFILTER
        18 => Tss::Sampler(7),  // MIPFILTER
        19 => Tss::Sampler(8),  // MIPMAPLODBIAS
        20 => Tss::Sampler(9),  // MAXMIPLEVEL
        21 => Tss::Sampler(10), // MAXANISOTROPY
        25 => Tss::Sampler(3),  // ADDRESSW
        s => Tss::Stage(s),
    }
}

// ------------------------------------------------------------------ vertex shaders

/// One D3D9 vertex element (D3DVERTEXELEMENT9's fields).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element {
    pub stream: u16,
    pub offset: u16,
    pub ty: u8,
    pub method: u8,
    pub usage: u8,
    pub usage_index: u8,
}

/// A D3D8 vertex shader declaration, converted.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Declaration {
    pub elements: Vec<Element>,
    /// The input registers the declaration binds (`v<n>`, usage, usage index).
    pub registers: Vec<(u32, u8, u8)>,
    /// `D3DVSD_CONST` loads: (first constant register, values, 4 floats per register).
    pub constants: Vec<(u32, Vec<f32>)>,
    /// The declaration's token count, END included (`GetVertexShaderDeclaration`).
    pub tokens: usize,
}

/// The Direct3D 9 usage and usage index a `D3DVSD_REG` input register binds; `None`: no such
/// register (docs/specs/d3d9-tables.md D8-1 and D8-2; registers are the `D3DVSDE_*` values of
/// Microsoft's DirectX 8.1 SDK `d3d8types.h`, usages the `D3DDECLUSAGE` values).
pub fn register_usage(reg: u32) -> Option<(u8, u8)> {
    const POSITION: u8 = 0;
    const BLENDWEIGHT: u8 = 1;
    const BLENDINDICES: u8 = 2;
    const NORMAL: u8 = 3;
    const PSIZE: u8 = 4;
    const TEXCOORD: u8 = 5;
    const COLOR: u8 = 10;
    Some(match reg {
        0 => (POSITION, 0),
        1 => (BLENDWEIGHT, 0),
        2 => (BLENDINDICES, 0),
        3 => (NORMAL, 0),
        4 => (PSIZE, 0),
        5 => (COLOR, 0),
        6 => (COLOR, 1),
        7..=14 => (TEXCOORD, (reg - 7) as u8),
        15 => (POSITION, 1),
        16 => (NORMAL, 1),
        _ => return None,
    })
}

/// D3DVSDT_* type -> (D3DDECLTYPE, bytes). The D3D8 types keep their D3D9 numbers.
fn vsd_type(t: u32) -> Option<(u8, u16)> {
    Some(match t {
        0 => (0, 4),
        1 => (1, 8),
        2 => (2, 12),
        3 => (3, 16),
        4 => (4, 4),
        5 => (5, 4),
        6 => (6, 4),
        7 => (7, 8),
        _ => return None,
    })
}

/// Parse a D3D8 vertex shader declaration (`D3DVSD_STREAM`, `D3DVSD_REG`, `D3DVSD_SKIP`,
/// `D3DVSD_CONST`, `D3DVSD_END`). Tessellator and extension tokens are skipped.
pub fn parse_declaration(tokens: &[u32]) -> Result<Declaration, i32> {
    let mut d = Declaration::default();
    let mut stream = 0u16;
    let mut offset = 0u16;
    let mut i = 0;
    loop {
        let Some(&t) = tokens.get(i) else {
            return Err(D3DERR_INVALIDCALL);
        };
        i += 1;
        if t == 0xFFFF_FFFF {
            break;
        }
        match t >> 29 {
            0 => {}
            1 => {
                // D3DVSD_STREAM (or STREAM_TESS, bit 28)
                if t & 0x1000_0000 == 0 {
                    stream = (t & 0xF) as u16;
                    offset = 0;
                }
            }
            2 => {
                if t & 0x1000_0000 != 0 {
                    // SKIP(count dwords)
                    offset = offset
                        .checked_add(4 * ((t >> 16) & 0xF) as u16)
                        .ok_or(D3DERR_INVALIDCALL)?;
                } else {
                    let reg = t & 0x1F;
                    let (ty, size) = vsd_type((t >> 16) & 0xF).ok_or(D3DERR_INVALIDCALL)?;
                    let (usage, usage_index) = register_usage(reg).ok_or(D3DERR_INVALIDCALL)?;
                    d.elements.push(Element {
                        stream,
                        offset,
                        ty,
                        method: 0,
                        usage,
                        usage_index,
                    });
                    d.registers.push((reg, usage, usage_index));
                    offset = offset.checked_add(size).ok_or(D3DERR_INVALIDCALL)?;
                }
            }
            3 => {} // tessellator: no D3D9 equivalent on this path
            4 => {
                let count = ((t >> 25) & 0xF) as usize;
                let addr = t & 0x7F;
                let vals = tokens
                    .get(i..i.saturating_add(count * 4))
                    .ok_or(D3DERR_INVALIDCALL)?;
                d.constants
                    .push((addr, vals.iter().map(|v| f32::from_bits(*v)).collect()));
                i += count * 4;
            }
            5 => i += ((t >> 24) & 0x1F) as usize, // extension: skip its dwords
            _ => return Err(D3DERR_INVALIDCALL),
        }
    }
    d.tokens = i;
    Ok(d)
}

/// The D3D9 `D3DVERTEXELEMENT9` array bytes of a declaration, D3DDECL_END included
/// (8 bytes per element, little endian).
pub fn elements9(d: &Declaration) -> Vec<u8> {
    let mut out = Vec::with_capacity((d.elements.len() + 1) * 8);
    for e in &d.elements {
        out.extend_from_slice(&e.stream.to_le_bytes());
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&[e.ty, e.method, e.usage, e.usage_index]);
    }
    out.extend_from_slice(&0xFFu16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&[17, 0, 0, 0]); // D3DDECLTYPE_UNUSED
    out
}

/// D3D8 vertex shader bytecode -> D3D9 vs_1_1: vs_1_0 becomes vs_1_1 and every register the
/// declaration binds gets its `dcl_<usage> v<n>` right after the version token (D3D8
/// shaders declare their inputs through the declaration only). Returns `None` for a token
/// stream that is not a 1.x vertex shader.
pub fn vs_bytecode9(code: &[u32], d: &Declaration) -> Option<Vec<u32>> {
    let ver = *code.first()?;
    if ver >> 16 != 0xFFFE || (ver >> 8) & 0xFF != 1 {
        return None;
    }
    let mut out = Vec::with_capacity(code.len() + d.registers.len() * 3);
    out.push(if ver & 0xFF == 0 { 0xFFFE_0101 } else { ver });
    let mut seen = 0u32;
    for &(reg, usage, index) in &d.registers {
        if seen & (1 << reg) != 0 {
            continue;
        }
        seen |= 1 << reg;
        out.push(0x0000_001F); // D3DSIO_DCL
        out.push(0x8000_0000 | usage as u32 | (index as u32) << 16);
        out.push(0x8000_0000 | 1 << 28 | 0xF << 16 | reg); // v<reg>.xyzw
    }
    out.extend_from_slice(&code[1..]);
    Some(out)
}

/// Token count of a shader function at `read(0..)`, the END token (0x0000FFFF) included,
/// measured by instruction structure as D3D9's `CreateVertexShader`/`CreatePixelShader`
/// re-measure it (a raw 0x0000FFFF inside a comment or a `def` constant is not the end);
/// None if malformed or longer than `max` tokens. Reads no token past the end.
pub fn function_len(read: impl Fn(usize) -> u32, max: usize) -> Option<usize> {
    crate::sm::measure(read, max)
}

/// Token count of a D3D8 vertex shader declaration at `read(0..)`, `D3DVSD_END` included,
/// walked by token structure (a `D3DVSD_CONST` value or an extension's data dword may be
/// 0xFFFFFFFF); None past `max` tokens or on an unknown token type. Reads no token past END.
pub fn declaration_len(read: impl Fn(usize) -> u32, max: usize) -> Option<usize> {
    let mut i = 0usize;
    loop {
        if i >= max {
            return None;
        }
        let t = read(i);
        i += 1;
        if t == 0xFFFF_FFFF {
            return Some(i);
        }
        i = match t >> 29 {
            0..=3 => i,
            4 => i.checked_add(((t >> 25) & 0xF) as usize * 4)?,
            5 => i.checked_add(((t >> 24) & 0x1F) as usize)?,
            _ => return None,
        };
    }
}

/// D3D8 pixel shaders are ps_1_0..1_4 and keep their D3D9 bytecode.
pub fn ps_version_ok(ver: u32) -> bool {
    ver >> 16 == 0xFFFF && (ver >> 8) & 0xFF == 1 && ver & 0xFF <= 4
}

// ------------------------------------------------------------------ caps and descriptions

/// D3DCAPS8 is D3DCAPS9's prefix up to (and including) MaxPixelShaderValue: 53 dwords.
pub const CAPS8_DWORDS: usize = 53;

/// D3DCAPS8 dwords from D3DCAPS9 dwords (d3d9-tables.md section P, CP-5): the first 53, with
/// VertexShaderVersion the lower of CP-1's and 0xFFFE0101 (1.1) and PixelShaderVersion the lower
/// of CP-1's and 0xFFFF0104 (1.4), in both switch states (that today's switch-off answer clamps
/// the same: NEEDS-SOURCE, retained). With VMMATE_D3D9_CAPS (`caps_switch`, CP-4)
/// the fields Direct3D 8 answers otherwise change as CP-5 lists and the presentation intervals
/// are Direct3D 9's; without it they are copied and the intervals are IMMEDIATE and ONE alone
/// (today's CP-5). Which component makes these changes on Windows: NEEDS-SOURCE, retained.
pub fn caps8(caps9: &[u32], caps_switch: bool) -> [u32; CAPS8_DWORDS] {
    let mut c = [0u32; CAPS8_DWORDS];
    c.copy_from_slice(&caps9[..CAPS8_DWORDS]);
    c[caps8_field::VERTEX_SHADER_VERSION] = c[caps8_field::VERTEX_SHADER_VERSION].min(0xfffe_0101);
    c[caps8_field::PIXEL_SHADER_VERSION] = c[caps8_field::PIXEL_SHADER_VERSION].min(0xffff_0104);
    if !caps_switch {
        c[caps8_field::PRESENTATION_INTERVALS] = 0x8000_0001;
        return c;
    }
    use caps8_field::*;
    // (field, bits cleared, bits set)
    for (f, clear, set) in [
        (CAPS2, 0xc000_0000, 0x8_0000),
        (CAPS3, 0x300, 0),
        (DEV_CAPS, 0, 0x1000),
        (PRIMITIVE_MISC_CAPS, 0x2f_c000, 0),
        (RASTER_CAPS, 0xf00_0000, 0),
        (SRC_BLEND_CAPS, 0xe000, 0),
        (DEST_BLEND_CAPS, 0xe000, 0),
        (LINE_CAPS, 0x20, 0),
        (STENCIL_CAPS, 0x100, 0),
        (VERTEX_PROCESSING_CAPS, 0x100, 0),
    ] {
        c[f] = (c[f] & !clear) | set;
    }
    c
}

/// The D3DCAPS8 dwords CP-5 changes, by their index (D3DCAPS9's order).
pub mod caps8_field {
    pub const CAPS2: usize = 3;
    pub const CAPS3: usize = 4;
    pub const PRESENTATION_INTERVALS: usize = 5;
    pub const DEV_CAPS: usize = 7;
    pub const PRIMITIVE_MISC_CAPS: usize = 8;
    pub const RASTER_CAPS: usize = 9;
    pub const SRC_BLEND_CAPS: usize = 11;
    pub const DEST_BLEND_CAPS: usize = 12;
    pub const LINE_CAPS: usize = 21;
    pub const STENCIL_CAPS: usize = 34;
    pub const VERTEX_PROCESSING_CAPS: usize = 39;
    pub const VERTEX_SHADER_VERSION: usize = 49;
    pub const PIXEL_SHADER_VERSION: usize = 51;
}

/// D3DSURFACE_DESC8.Size / D3DVOLUME_DESC8.Size: the bytes of one level as D3D8 runtimes
/// report them (row pitch x block rows x depth).
pub fn level_size(format: u32, width: u32, height: u32, depth: u32) -> u32 {
    match crate::format::info(format) {
        Some(f) => u32::try_from(f.surface_bytes(width, height))
            .unwrap_or(u32::MAX)
            .saturating_mul(depth.max(1)),
        None => width
            .saturating_mul(height)
            .saturating_mul(depth.max(1))
            .saturating_mul(4),
    }
}

/// Display formats enumerated for D3D8's format-less `GetAdapterModeCount` /
/// `EnumAdapterModes` (D3D8 lists every mode of every display format).
pub const MODE_FORMATS: [u32; 2] = [22 /* X8R8G8B8 */, 23 /* R5G6B5 */];

#[cfg(test)]
mod tests {
    use super::*;

    /// CP-5 on any D3DCAPS9 prefix: each listed field loses and gains exactly its bits, the
    /// versions are clamped, and every other dword is copied.
    #[test]
    fn cp5_changes_exactly_the_listed_bits() {
        use caps8_field::*;
        let changed = [
            (CAPS2, 0xc000_0000u32, 0x8_0000u32),
            (CAPS3, 0x300, 0),
            (DEV_CAPS, 0, 0x1000),
            (PRIMITIVE_MISC_CAPS, 0x2f_c000, 0),
            (RASTER_CAPS, 0xf00_0000, 0),
            (SRC_BLEND_CAPS, 0xe000, 0),
            (DEST_BLEND_CAPS, 0xe000, 0),
            (LINE_CAPS, 0x20, 0),
            (STENCIL_CAPS, 0x100, 0),
            (VERTEX_PROCESSING_CAPS, 0x100, 0),
        ];
        for fill in [0u32, u32::MAX, 0x5a5a_5a5a] {
            let mut c9 = vec![fill; 80];
            c9[VERTEX_SHADER_VERSION] = 0xfffe_0300;
            c9[PIXEL_SHADER_VERSION] = 0xffff_0300;
            for on in [false, true] {
                let c8 = caps8(&c9, on);
                for (i, &v) in c8.iter().enumerate() {
                    let want = match (i, changed.iter().find(|c| c.0 == i)) {
                        (VERTEX_SHADER_VERSION, _) => 0xfffe_0101,
                        (PIXEL_SHADER_VERSION, _) => 0xffff_0104,
                        (PRESENTATION_INTERVALS, _) if !on => 0x8000_0001,
                        (_, Some(&(_, clear, set))) if on => (fill & !clear) | set,
                        _ => fill,
                    };
                    assert_eq!(v, want, "fill {fill:#x}, switch {on}, dword {i}");
                }
            }
        }
        // lower versions are kept
        let mut c9 = vec![0u32; 80];
        c9[VERTEX_SHADER_VERSION] = 0xfffe_0100;
        c9[PIXEL_SHADER_VERSION] = 0xffff_0101;
        for on in [false, true] {
            let c8 = caps8(&c9, on);
            assert_eq!(
                (c8[VERTEX_SHADER_VERSION], c8[PIXEL_SHADER_VERSION]),
                (0xfffe_0100, 0xffff_0101)
            );
        }
        assert_eq!(CAPS8_DWORDS, 53);
    }

    /// D3DSURFACE_DESC8.Size saturates: 4 GiB was cast to 0.
    #[test]
    fn level_size_saturates() {
        assert_eq!(level_size(116, 16384, 16384, 1), u32::MAX);
        assert_eq!(level_size(116, 16384, 8192, 1), 1 << 31);
        assert_eq!(level_size(116, 1024, 1024, 4096), u32::MAX);
        assert_eq!(level_size(21, 4, 4, 2), 128);
    }

    const INTERVALS: [u32; 6] = [
        D3DPRESENT_INTERVAL_DEFAULT,
        D3DPRESENT_INTERVAL_ONE,
        D3DPRESENT_INTERVAL_TWO,
        D3DPRESENT_INTERVAL_THREE,
        D3DPRESENT_INTERVAL_FOUR,
        D3DPRESENT_INTERVAL_IMMEDIATE,
    ];

    /// F8-T, F8-6 pacing: full screen presents at the given interval; windowed at ONE with
    /// COPY_VSYNC or the switch, else IMMEDIATE, whatever the interval field says.
    #[test]
    fn windowed_d3d8_presents_unsynchronised_unless_copy_vsync() {
        for swap in 1..=4 {
            for i in INTERVALS {
                for vsync in [false, true] {
                    let w = present_params(true, swap, 1, i, vsync).unwrap();
                    let want = if swap == D3DSWAPEFFECT_COPY_VSYNC || vsync {
                        D3DPRESENT_INTERVAL_ONE
                    } else {
                        D3DPRESENT_INTERVAL_IMMEDIATE
                    };
                    assert_eq!(
                        w.interval, want,
                        "windowed swap {swap} interval {i:#x} vsync {vsync}"
                    );
                    let f = present_params(false, swap, 1, i, vsync).unwrap();
                    assert_eq!(
                        f.interval, i,
                        "full screen swap {swap} interval {i:#x} vsync {vsync}"
                    );
                }
            }
        }
    }

    /// F8-T, F8-6 checks per field: swap effect, back buffer count, interval (windowed too), and
    /// what Direct3D 9 gets.
    #[test]
    fn present_parameter_checks_follow_d3d8() {
        let bad = Err(D3DERR_INVALIDCALL);
        for windowed in [false, true] {
            let pp = |swap, count, i| present_params(windowed, swap, count, i, false);
            // swap effect: 1 to 4 only
            for swap in [0, 5, 6, 0x10, u32::MAX] {
                assert_eq!(pp(swap, 1, 0), bad, "swap {swap}");
            }
            // back buffers: 0 means 1, at most 3; exactly 1 with COPY and COPY_VSYNC
            for swap in [D3DSWAPEFFECT_DISCARD, D3DSWAPEFFECT_FLIP] {
                for count in 0..=3 {
                    assert_eq!(pp(swap, count, 0).unwrap().back_buffers, count.max(1));
                }
                for count in [4, 5, 0x100, u32::MAX] {
                    assert_eq!(pp(swap, count, 0), bad, "swap {swap} count {count}");
                }
            }
            for swap in [D3DSWAPEFFECT_COPY, D3DSWAPEFFECT_COPY_VSYNC] {
                assert_eq!(pp(swap, 0, 0).unwrap().back_buffers, 1);
                assert_eq!(pp(swap, 1, 0).unwrap().back_buffers, 1);
                for count in [2, 3, 4, u32::MAX] {
                    assert_eq!(pp(swap, count, 0), bad, "swap {swap} count {count}");
                }
            }
            // interval: DEFAULT, ONE, TWO, THREE (4), FOUR (8), IMMEDIATE; anything else refused
            for i in INTERVALS {
                assert!(pp(D3DSWAPEFFECT_DISCARD, 1, i).is_ok(), "interval {i:#x}");
            }
            for i in [3, 5, 6, 7, 9, 16, 0x8000_0001, 0x4000_0000, u32::MAX] {
                assert_eq!(pp(D3DSWAPEFFECT_DISCARD, 1, i), bad, "interval {i:#x}");
            }
            // Direct3D 9 gets COPY for COPY_VSYNC, the others unchanged
            assert_eq!(
                pp(D3DSWAPEFFECT_COPY_VSYNC, 1, 0).unwrap().swap_effect,
                D3DSWAPEFFECT_COPY
            );
            for swap in 1..=3 {
                assert_eq!(pp(swap, 1, 0).unwrap().swap_effect, swap);
            }
        }
        // the answer back to the app keeps COPY_VSYNC
        assert_eq!(
            swap_effect_back(D3DSWAPEFFECT_COPY, true),
            D3DSWAPEFFECT_COPY_VSYNC
        );
        assert_eq!(
            swap_effect_back(D3DSWAPEFFECT_COPY, false),
            D3DSWAPEFFECT_COPY
        );
    }

    /// CheckDeviceType format pairing: the five directed RGB pairs only.
    #[test]
    fn device_types_need_matching_formats() {
        assert!(device_type_ok(24, 24));
        assert!(device_type_ok(24, 25));
        assert!(!device_type_ok(24, 23));
        assert!(!device_type_ok(25, 24));
        assert!(!device_type_ok(25, 25));
        let pairs = [(22, 22), (22, 21), (23, 23), (24, 24), (24, 25)];
        let values = (0..=102).chain([21 + 1000, u32::MAX, u32::from_le_bytes(*b"DXT1")]);
        for display in values.clone() {
            for back in values.clone() {
                assert_eq!(
                    device_type_ok(display, back),
                    pairs.contains(&(display, back)),
                    "{display} => {back}"
                );
            }
        }
    }

    /// F8-T, F8-3 per refused rectangle.
    #[test]
    fn lock_rectangles_follow_d3d8() {
        let ok = |r| lock_rect_ok(r, 64, 64);
        assert!(
            ok([0, 0, 64, 64]) && ok([0, 0, 1, 1]) && ok([63, 63, 64, 64]) && ok([10, 20, 30, 40])
        );
        // negative left or top
        assert!(!ok([-1, 0, 4, 4]) && !ok([0, -1, 4, 4]) && !ok([i32::MIN, i32::MIN, 4, 4]));
        // empty: left >= right or top >= bottom
        assert!(!ok([0, 0, 0, 0]) && !ok([10, 10, 5, 5]) && !ok([4, 0, 4, 4]) && !ok([0, 4, 4, 4]));
        // past the width or height
        assert!(!ok([60, 60, 70, 70]) && !ok([0, 0, 65, 64]) && !ok([0, 0, 64, 65]));
        assert!(!ok([0, 0, i32::MAX, i32::MAX]));
        assert!(!lock_rect_ok([0, 0, 1, 1], 0, 0));
        assert!(lock_rect_ok([0, 0, i32::MAX, 1], u32::MAX, 1));
    }

    /// F8-T, F8-4 refusals by rectangle and point.
    #[test]
    fn copy_rects_stay_inside_both_surfaces() {
        let (s, d) = ([64, 32], [16, 16]);
        let big = [u32::MAX, u32::MAX];
        assert_eq!(
            copy_rect_dest([0, 0, 16, 16], [0, 0], s, d, false),
            Some([0, 0, 16, 16])
        );
        assert_eq!(
            copy_rect_dest([48, 16, 64, 32], [0, 0], s, d, false),
            Some([0, 0, 16, 16])
        );
        assert_eq!(
            copy_rect_dest([4, 4, 8, 8], [12, 12], s, d, false),
            Some([12, 12, 16, 16])
        );
        // the source past its surface, or negative, or inverted
        assert_eq!(copy_rect_dest([0, 0, 65, 1], [0, 0], s, big, false), None);
        assert_eq!(copy_rect_dest([0, 0, 1, 33], [0, 0], s, big, false), None);
        assert_eq!(copy_rect_dest([-1, 0, 1, 1], [0, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([0, -1, 1, 1], [0, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([8, 8, 4, 4], [0, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([8, 0, 4, 4], [8, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([0, 8, 4, 4], [0, 8], s, d, false), None);
        assert_eq!(
            copy_rect_dest([i32::MIN, 0, i32::MAX, 1], [0, 0], big, big, false),
            None
        );
        // the destination past its surface or negative
        assert_eq!(copy_rect_dest([0, 0, 8, 8], [9, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([0, 0, 8, 8], [0, 9], s, d, false), None);
        assert_eq!(copy_rect_dest([0, 0, 8, 8], [-1, 0], s, d, false), None);
        assert_eq!(copy_rect_dest([0, 0, 8, 8], [0, -1], s, d, false), None);
        assert_eq!(
            copy_rect_dest([0, 0, 8, 8], [i32::MAX, 0], s, big, false),
            None
        );
        // empty rectangles are refused, also at the surface's edges (WP-20 step 7: {4, 4, 4, 8})
        assert_eq!(copy_rect_dest([4, 4, 4, 8], [2, 2], s, d, false), None);
        assert_eq!(copy_rect_dest([4, 4, 8, 4], [2, 2], s, d, false), None);
        assert_eq!(copy_rect_dest([64, 0, 64, 32], [0, 0], s, big, false), None);
        assert_eq!(copy_rect_dest([0, 0, 0, 0], [0, 0], s, d, false), None);
    }

    /// F8-T, F8-4a per refusal: off-grid left, top, point, right and bottom; edges allowed.
    #[test]
    fn copy_rects_of_block_formats_stay_on_the_grid() {
        use crate::format::d3dfmt as f;
        for b in [
            f::DXT1,
            f::DXT2,
            f::DXT3,
            f::DXT4,
            f::DXT5,
            f::ATI1,
            f::ATI2,
        ] {
            assert!(copies_blocks(b), "{b:#x}");
        }
        for b in [21, 22, f::YUY2, f::UYVY, f::INTZ] {
            assert!(!copies_blocks(b), "{b:#x}");
        }
        let (s, d) = ([16, 16], [16, 16]);
        let ok = |sr, dr| copy_rect_on_grid(sr, dr, s, d);
        assert!(ok([0, 0, 16, 16], [0, 0, 16, 16]));
        assert!(ok([4, 8, 12, 16], [8, 0, 16, 8]));
        assert!(!ok([1, 0, 8, 8], [1, 0, 8, 8]), "left off the grid");
        assert!(!ok([0, 2, 8, 8], [0, 2, 8, 8]), "top off the grid");
        assert!(
            !ok([1, 0, 9, 8], [0, 0, 8, 8]),
            "source left off the grid only"
        );
        assert!(
            !ok([0, 3, 8, 11], [0, 0, 8, 8]),
            "source top off the grid only"
        );
        assert!(
            !ok([0, 0, 14, 8], [0, 0, 14, 8]),
            "right 2 short of the edge"
        );
        assert!(ok([0, 0, 8, 8], [0, 0, 8, 8]), "on the grid");
        assert!(!ok([0, 0, 15, 15], [0, 0, 15, 15]), "1 short of both edges");
        // WP-20 step 11 (run 21, DXT1 16 x 16): copied, then refused
        let step11 = |sr: [i32; 4], at: [i32; 2]| copy_rect_dest(sr, at, s, d, true);
        assert_eq!(step11([4, 4, 8, 8], [8, 8]), Some([8, 8, 12, 12]));
        assert_eq!(step11([12, 12, 16, 16], [0, 0]), Some([0, 0, 4, 4]));
        assert_eq!(step11([0, 0, 8, 4], [4, 8]), Some([4, 8, 12, 12]));
        assert_eq!(step11([2, 2, 6, 6], [8, 8]), None);
        assert_eq!(step11([4, 4, 8, 8], [6, 6]), None);
        assert_eq!(step11([4, 4, 7, 7], [8, 8]), None);
        assert!(!ok([0, 0, 8, 8], [2, 0, 10, 8]), "point x off the grid");
        assert!(!ok([0, 0, 8, 8], [0, 6, 8, 14]), "point y off the grid");
        assert!(
            !ok([0, 0, 6, 8], [0, 0, 6, 8]),
            "right neither on the grid nor the edge"
        );
        assert!(
            !ok([0, 0, 8, 7], [0, 0, 8, 7]),
            "bottom neither on the grid nor the edge"
        );
        // a 6 x 6 source: its edges end the rectangle; the destination's end must be its own edge
        let small = [6, 6];
        assert!(copy_rect_on_grid([0, 0, 6, 6], [0, 0, 6, 6], small, small));
        assert!(copy_rect_on_grid(
            [4, 4, 6, 6],
            [8, 12, 10, 14],
            small,
            [10, 14]
        ));
        assert!(
            !copy_rect_on_grid([0, 0, 6, 6], [0, 0, 6, 6], small, d),
            "ends inside the destination"
        );
        assert!(!copy_rect_on_grid([0, 0, 6, 6], [4, 4, 10, 10], small, d));
        // through copy_rect_dest: the grid only with `blocks`, after the containment checks
        let (s, d) = ([16, 16], [16, 16]);
        assert_eq!(
            copy_rect_dest([4, 4, 12, 12], [0, 8], s, d, true),
            Some([0, 8, 8, 16])
        );
        assert_eq!(copy_rect_dest([1, 0, 8, 8], [0, 0], s, d, true), None);
        assert_eq!(
            copy_rect_dest([1, 0, 8, 8], [0, 0], s, d, false),
            Some([0, 0, 7, 8])
        );
        assert_eq!(copy_rect_dest([0, 0, 8, 8], [2, 0], s, d, true), None);
        assert_eq!(copy_rect_dest([0, 0, 6, 8], [0, 0], s, d, true), None);
        assert_eq!(
            copy_rect_dest([0, 0, 16, 16], [0, 0], s, d, true),
            Some([0, 0, 16, 16])
        );
        assert_eq!(
            copy_rect_dest([0, 0, 0, 4], [0, 0], s, d, true),
            None,
            "empty"
        );
    }

    /// F8-4a: the CPU block copy moves whole blocks in the block layout, and refuses (copying
    /// nothing) a span past either slice.
    #[test]
    fn block_copies_move_whole_blocks() {
        // 16 x 8 texels of 8-byte blocks: 4 x 2 blocks, pitch 32; each block's bytes its index
        let src: Vec<u8> = (0..64u8).map(|i| i / 8).collect();
        let mut dst = vec![0xEEu8; 64];
        // the blocks (1, 0) and (2, 0)..(1, 1) and (2, 1) to blocks (0, 0)..(1, 1)
        assert!(copy_blocks(
            &src,
            32,
            [4, 0, 12, 8],
            &mut dst,
            32,
            [0, 0],
            8
        ));
        let block = |v: &[u8], bx: usize, by: usize| v[by * 32 + bx * 8];
        assert_eq!(
            [
                block(&dst, 0, 0),
                block(&dst, 1, 0),
                block(&dst, 0, 1),
                block(&dst, 1, 1)
            ],
            [1, 2, 5, 6]
        );
        assert_eq!(block(&dst, 2, 0), 0xEE, "nothing past the rectangle");
        // a 6-texel right edge covers two blocks
        let mut d2 = vec![0u8; 64];
        assert!(copy_blocks(&src, 32, [0, 0, 6, 6], &mut d2, 32, [8, 0], 8));
        assert_eq!(
            [block(&d2, 2, 0), block(&d2, 3, 0), block(&d2, 2, 1)],
            [0, 1, 4]
        );
        assert_eq!(block(&d2, 1, 0), 0);
        // past either slice: refused, nothing copied
        let mut d3 = vec![0u8; 64];
        assert!(!copy_blocks(
            &src,
            32,
            [0, 0, 16, 12],
            &mut d3,
            32,
            [0, 0],
            8
        ));
        assert!(!copy_blocks(
            &src,
            32,
            [0, 0, 8, 8],
            &mut d3,
            32,
            [12, 0],
            8
        ));
        assert!(!copy_blocks(
            &src,
            32,
            [0, 0, 8, 8],
            &mut d3,
            32,
            [0, u32::MAX - 3],
            8
        ));
        assert!(d3.iter().all(|&b| b == 0));
        // an empty rectangle copies nothing and fits
        assert!(copy_blocks(&src, 32, [4, 4, 4, 4], &mut d3, 32, [0, 0], 8));
    }

    /// LK-4: the debug unlock's span of every rectangle inside a level ends inside it, ATI1N and
    /// ATI2N (per-texel lock, AT-2) included: on an 8 x 8 ATI1N level, (4, 7, 8, 8) starts at byte
    /// 60 and spans 4 bytes, to the level's end at 64 (block rows and row bytes read 8, past it).
    #[test]
    fn lock_spans_stay_inside_the_level() {
        use crate::format::{self, Ext, d3dfmt as d};
        let ati1 = format::info_ext(d::ATI1, Ext::ati(true)).unwrap();
        let (rows, last) = lock_span(&ati1, [4, 7, 8, 8]);
        assert_eq!((rows, last), (1, 4));
        let off = level_lock_offset([4, 7, 8, 8], ati1.lock_pitch(8) as i32, [1, 1], 1);
        assert_eq!(off, 60);
        assert_eq!(ati1.level_bytes(8, 8), 64);
        assert_eq!(off as usize + (rows - 1) * 8 + last.min(8), 64);
        assert_eq!(
            lock_span(&ati1, [0, 0, 8, 8]),
            (8, 8),
            "the whole level, per texel"
        );
        assert_eq!(lock_span(&ati1, [4, 4, 4, 8]), (0, 0), "empty");
        let dxt1 = format::info(d::DXT1).unwrap();
        assert_eq!(lock_span(&dxt1, [0, 0, 8, 8]), (2, 16));
        assert_eq!(
            lock_span(&dxt1, [3, 3, 5, 5]),
            (2, 16),
            "off the grid: every block touched"
        );
        for (fm, ext) in [
            (d::ATI1, Ext::ati(true)),
            (d::ATI2, Ext::ati(true)),
            (d::DXT1, Ext::default()),
            (d::DXT5, Ext::default()),
            (21, Ext::default()),
            (23, Ext::default()),
            (d::YUY2, Ext::default()),
        ] {
            let f = format::info_ext(fm, ext).unwrap();
            for (w, h) in [(8u32, 8u32), (6, 6), (13, 5), (1, 1), (4, 9)] {
                let pitch = f.lock_pitch(w) as usize;
                let (block, bytes) = if f.broken_pitch() {
                    ([1, 1], 1)
                } else {
                    ([f.block_w, f.block_h], f.block_bytes)
                };
                for (l, t, r, b) in
                    (0..w)
                        .flat_map(|l| (0..h).map(move |t| (l, t)))
                        .flat_map(|(l, t)| {
                            (l + 1..=w).flat_map(move |r| (t + 1..=h).map(move |b| (l, t, r, b)))
                        })
                {
                    let rect = [l, t, r, b];
                    let (rows, last) = lock_span(&f, rect);
                    let off = level_lock_offset(rect.map(|v| v as i32), pitch as i32, block, bytes);
                    let end = off as usize + (rows - 1) * pitch + last.min(pitch);
                    assert!(
                        end <= f.level_bytes(w, h),
                        "{fm:#x} {w}x{h} {rect:?}: {end}"
                    );
                }
            }
        }
    }

    /// F8-T, F8-3: the texture level rectangles handed to Direct3D 9 as they are, and the pointer
    /// offset of every other one (WP-20 step 6: (60, 60) +15600, (-1, 0) -4 at pitch 256; table
    /// L-1's DXT1 column; AT-2's per-texel offsets).
    #[test]
    fn texture_level_locks_take_any_rectangle() {
        let one = [1, 1];
        assert!(level_rect_direct([0, 0, 64, 64], 64, 64, one));
        assert!(level_rect_direct([1, 1, 7, 9], 64, 64, one));
        for r in [
            [60, 60, 70, 70],
            [10, 10, 5, 5],
            [0, 0, 0, 0],
            [-1, 0, 4, 4],
            [70, 70, 80, 80],
        ] {
            assert!(!level_rect_direct(r, 64, 64, one), "{r:?}");
        }
        let dxt = [4, 4];
        assert!(level_rect_direct([4, 4, 12, 12], 64, 64, dxt));
        assert!(
            level_rect_direct([60, 60, 62, 62], 62, 62, dxt),
            "ends at the level's edge"
        );
        assert!(!level_rect_direct([1, 1, 8, 8], 64, 64, dxt));
        assert!(!level_rect_direct([1, 0, 8, 8], 64, 64, dxt), "left only");
        assert!(!level_rect_direct([0, 2, 8, 8], 64, 64, dxt), "top only");
        assert!(!level_rect_direct([0, 0, 8, 6], 64, 64, dxt), "bottom only");
        assert!(!level_rect_direct([0, 0, 6, 6], 64, 64, dxt));
        let off = |r| level_lock_offset(r, 256, one, 4);
        assert_eq!(off([60, 60, 70, 70]), 15600);
        assert_eq!(off([-1, 0, 4, 4]), -4);
        assert_eq!(off([10, 10, 5, 5]), 2600);
        assert_eq!(off([8, 8, 8, 8]), 2080);
        let dxt1 = |r| level_lock_offset(r, 128, dxt, 8);
        assert_eq!(
            [
                dxt1([8, 8, 16, 16]),
                dxt1([60, 60, 70, 70]),
                dxt1([70, 70, 80, 80]),
                dxt1([-4, 0, 4, 4]),
                dxt1([1, 1, 8, 8])
            ],
            [272, 2040, 2312, -8, 0]
        );
        // floor rounds down: a left or top of -1 is one block before the level
        assert_eq!(
            (
                dxt1([-1, 0, 4, 4]),
                dxt1([0, -1, 4, 4]),
                dxt1([-5, -5, 0, 0])
            ),
            (-8, -128, -16 - 256)
        );
        let ati = |r| level_lock_offset(r, 128, one, 1);
        assert_eq!((ati([60, 60, 64, 64]), ati([1, 1, 2, 2])), (7740, 129));
        assert_eq!(
            level_lock_offset([i32::MIN, i32::MIN, 0, 0], i32::MAX, one, 16),
            i64::from(i32::MIN) * i64::from(i32::MAX) + i64::from(i32::MIN) * 16
        );
    }

    /// F8-T, F8-8: only POINTSIZE_MIN differs, at 0.0.
    #[test]
    fn d3d8_default_states() {
        assert_eq!(DEFAULT_STATES, [(155, 0)]);
        assert_eq!(f32::from_bits(DEFAULT_STATES[0].1), 0.0);
        // CP-1b: POINTSIZE_MAX follows MaxPointSize, 256.0 without the switch and 511.0 with it
        for (max, bits) in [(256.0f32, 0x4380_0000), (511.0, 0x43FF_8000)] {
            let mut caps = [0u32; 80];
            caps[44] = max.to_bits();
            assert_eq!(point_size_max_default(&caps), Some((166, bits)));
        }
        assert_eq!(point_size_max_default(&[0; 44]), None);
    }

    /// Candidate shader handles (bits 31 and 0 set, 30-bit slot in bits 1..=30) and checked slot
    /// boundaries, disjoint from even FVF words and low odd words.
    #[test]
    fn shader_handles_above_the_fvf_range() {
        let last = (1usize << 30) - 1;
        for non_handle in [0, 1, 3, 0x0000_0142, 0x8000_0000, 0xffff_0802, 0xffff_fffe] {
            assert_eq!(shader_slot(non_handle), None, "{non_handle:#x}");
        }
        assert_eq!(shader_handle(0), Some(0x8000_0001));
        assert_eq!(shader_handle(1), Some(0x8000_0003));
        assert_eq!(shader_handle(last), Some(u32::MAX));
        assert_eq!(shader_slot(u32::MAX), Some(last));
        for slot in [0, 1, 2, 7, 1000, 32767, 65536, last - 1, last] {
            let token = shader_handle(slot).unwrap();
            assert_eq!(token & 0x8000_0001, 0x8000_0001);
            assert_eq!(shader_slot(token), Some(slot));
            assert!(!valid_fvf(token));
            assert_ne!(shader_handle(slot + 1), Some(token));
        }
        for bad in [last + 1, 1usize << 31, u32::MAX as usize, usize::MAX] {
            assert_eq!(shader_handle(bad), None, "bad slot {bad:#x}");
        }
        #[cfg(target_pointer_width = "64")]
        for bad in [1usize << 32, (1usize << 32) | 1, (1usize << 32) | last] {
            assert_eq!(shader_handle(bad), None, "bad 64-bit slot {bad:#x}");
        }
    }

    #[test]
    fn every_coordinate_dimension_including_bit_31_is_fixed_function() {
        for count in 0..=8 {
            for fields in 0..(1u32 << (count * 2)) {
                let word = 0x52 | (count << 8) | (fields << 16);
                assert!(valid_fvf(word));
                assert_eq!(shader_slot(word), None);
            }
        }
    }

    #[test]
    fn position_blending_and_optional_attributes() {
        for word in [0x42, 0x12, 0x202, 0x204, 0x2d2, 0xe4] {
            assert!(valid_fvf(word));
        }
        for blend in 1..=5 {
            let word = 4 + blend * 2;
            assert!(valid_fvf(word));
            assert!(valid_fvf(word | 0x1000));
        }
        for malformed in [
            0,
            0x40,
            0x14,
            0x1002,
            0x1004,
            0x2002,
            0x4002,
            0x8002,
            0x902,
            0xf02,
            0x0001_0002,
            0x0004_0102,
            0x8000_0702,
        ] {
            assert!(!valid_fvf(malformed), "{malformed:#x}");
        }
    }

    /// ZB-T1 (F8-9 with ZB-1 to ZB-3): ZBIAS n in 0 to 16 sets DEPTHBIAS to -n * 2^-15 (ZB-2) and a
    /// Get returns n.
    #[test]
    fn zbias_round_trips() {
        // ZB-2: s = 2^-15 = 0.000030517578125; -0.00048828125 at n = 16
        assert_eq!(f64::from(ZBIAS_SCALE), -0.000_030_517_578_125);
        assert_eq!(ZBIAS_SCALE.to_bits(), (-(2f32.powi(-15))).to_bits());
        let Rs::DepthBias(b16) = render_state(D3DRS_ZBIAS, 16) else {
            panic!()
        };
        assert_eq!(f64::from(f32::from_bits(b16)), -0.000_488_281_25);
        for n in 0..=16u32 {
            let Rs::DepthBias(b) = render_state(D3DRS_ZBIAS, n) else {
                panic!()
            };
            assert_eq!(f32::from_bits(b), n as f32 * ZBIAS_SCALE, "zbias {n}");
            assert_eq!(zbias_from_depth_bias(b), n, "zbias {n}");
        }
        assert_eq!(zbias_from_depth_bias(0), 0);
        assert_eq!(zbias_from_depth_bias(f32::NAN.to_bits()), 0);
        assert_eq!(zbias_from_depth_bias(1.0f32.to_bits()), 0);
    }

    /// ZB-T1 and ZB-3: a Get returns the value set, out of range too (17, 0xFFFFFFFF, and one
    /// an f32 cannot hold), and after another depth bias (a state block) the one it stands for.
    #[test]
    fn zbias_get_returns_the_value_set() {
        let bits = |n| match render_state(D3DRS_ZBIAS, n) {
            Rs::DepthBias(b) => b,
            _ => panic!(),
        };
        for n in [
            0,
            1,
            7,
            16,
            17,
            1000,
            16_777_217,
            0x7FFF_FFFF,
            0xFFFF_FFFE,
            0xFFFF_FFFF,
        ] {
            assert_eq!(zbias_get(n, bits(n)), n, "zbias {n}");
        }
        assert_eq!(zbias_get(0, 0), 0, "after creation");
        assert_eq!(zbias_get(17, bits(3)), 3, "a state block restored 3");
        assert_eq!(zbias_get(5, bits(0)), 0);
    }

    /// F8-T, F8-8: the four Direct3D 8-only states start at MS8's defaults, ZVISIBLE at 0.
    #[test]
    fn d3d8_only_states_start_at_their_defaults() {
        assert_eq!(
            D3D8_ONLY_DEFAULTS,
            [(10, 0), (30, 0), (40, 0), (164, 1.0f32.to_bits())]
        );
        for (s, _) in D3D8_ONLY_DEFAULTS {
            assert_eq!(render_state(s, 0), Rs::Kept, "state {s}");
        }
    }

    #[test]
    fn render_states() {
        assert_eq!(render_state(7, 1), Rs::Same(7, 1));
        let Rs::DepthBias(b) = render_state(D3DRS_ZBIAS, 16) else {
            panic!()
        };
        assert!((f32::from_bits(b) - 16.0 * ZBIAS_SCALE).abs() < 1e-9);
        assert_eq!(zbias_from_depth_bias(b), 16);
        assert_eq!(
            render_state(D3DRS_SOFTWAREVERTEXPROCESSING, 1),
            Rs::SoftwareVp(true)
        );
        assert_eq!(render_state(D3DRS_LINEPATTERN, 5), Rs::Kept);
        assert_eq!(texture_stage_state(13), Tss::Sampler(1));
        assert_eq!(texture_stage_state(25), Tss::Sampler(3));
        assert_eq!(texture_stage_state(17), Tss::Sampler(6));
        assert_eq!(texture_stage_state(1), Tss::Stage(1));
        assert_eq!(texture_stage_state(24), Tss::Stage(24));
    }

    const fn stream(n: u32) -> u32 {
        1 << 29 | n
    }
    const fn reg(r: u32, t: u32) -> u32 {
        2 << 29 | t << 16 | r
    }

    #[test]
    fn declarations_become_d3d9_elements() {
        let decl = [
            stream(0),
            reg(0, 2),                       // position float3
            2 << 29 | 0x1000_0000 | 1 << 16, // skip 1 dword
            reg(5, 4),                       // diffuse D3DCOLOR
            stream(1),
            reg(7, 1),             // texcoord0 float2
            4 << 29 | 1 << 25 | 3, // CONST c3, one register
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            3.0f32.to_bits(),
            4.0f32.to_bits(),
            0xFFFF_FFFF,
        ];
        let d = parse_declaration(&decl).unwrap();
        assert_eq!(d.tokens, decl.len());
        assert_eq!(
            d.elements,
            vec![
                Element {
                    stream: 0,
                    offset: 0,
                    ty: 2,
                    method: 0,
                    usage: 0,
                    usage_index: 0
                },
                Element {
                    stream: 0,
                    offset: 16,
                    ty: 4,
                    method: 0,
                    usage: 10,
                    usage_index: 0
                },
                Element {
                    stream: 1,
                    offset: 0,
                    ty: 1,
                    method: 0,
                    usage: 5,
                    usage_index: 0
                },
            ]
        );
        assert_eq!(d.constants, vec![(3, vec![1.0, 2.0, 3.0, 4.0])]);
        let e = elements9(&d);
        assert_eq!(e.len(), 32);
        assert_eq!(&e[8..16], &[0, 0, 16, 0, 4, 0, 10, 0]);
        assert_eq!(&e[24..32], &[0xFF, 0, 0, 0, 17, 0, 0, 0]);
        assert!(parse_declaration(&[stream(0), reg(31, 2)]).is_err()); // no END, bad register
    }

    /// D8-T (docs/specs/d3d9-tables.md D8-1, D8-2): every `D3DVSDE_*` register's usage and index,
    /// and registers past 16 refused.
    #[test]
    fn d8_t_register_usages() {
        let table: [(u32, u8, u8); 17] = [
            (0, 0, 0),
            (1, 1, 0),
            (2, 2, 0),
            (3, 3, 0),
            (4, 4, 0),
            (5, 10, 0),
            (6, 10, 1),
            (7, 5, 0),
            (8, 5, 1),
            (9, 5, 2),
            (10, 5, 3),
            (11, 5, 4),
            (12, 5, 5),
            (13, 5, 6),
            (14, 5, 7),
            (15, 0, 1),
            (16, 3, 1),
        ];
        for (r, usage, index) in table {
            assert_eq!(register_usage(r), Some((usage, index)), "register {r}");
            let d = parse_declaration(&[stream(0), reg(r, 2), 0xFFFF_FFFF]).unwrap();
            assert_eq!(d.registers, vec![(r, usage, index)]);
            assert_eq!(
                (d.elements[0].usage, d.elements[0].usage_index),
                (usage, index)
            );
        }
        for r in [17, 31] {
            assert_eq!(register_usage(r), None, "register {r}");
            assert_eq!(
                parse_declaration(&[stream(0), reg(r, 2), 0xFFFF_FFFF]),
                Err(D3DERR_INVALIDCALL)
            );
        }
        assert_eq!(register_usage(u32::MAX), None);
    }

    /// D8-T, D8-3 at the parse level: one register bound twice (register 0 twice on stream 0,
    /// register 5 on streams 0 and 1) parses, and the converted declaration keeps both elements in
    /// token order. `CreateVertexShader` refuses such a declaration (D8-3, WP-20 step 10); that
    /// refusal is section Q's code, not this function's.
    #[test]
    fn d8_3_a_register_bound_twice_keeps_both_elements() {
        let el = |stream, offset, ty, usage| Element {
            stream,
            offset,
            ty,
            method: 0,
            usage,
            usage_index: 0,
        };
        let d = parse_declaration(&[stream(0), reg(0, 2), reg(0, 2), 0xFFFF_FFFF]).unwrap();
        assert_eq!(d.elements, vec![el(0, 0, 2, 0), el(0, 12, 2, 0)]);
        assert_eq!(d.registers, vec![(0, 0, 0), (0, 0, 0)]);
        assert_eq!(elements9(&d).len(), 3 * 8, "both elements and the end");
        let d =
            parse_declaration(&[stream(0), reg(5, 4), stream(1), reg(5, 4), 0xFFFF_FFFF]).unwrap();
        assert_eq!(d.elements, vec![el(0, 0, 4, 10), el(1, 0, 4, 10)]);
        assert_eq!(elements9(&d).len(), 3 * 8);
    }

    /// A 0xFFFFFFFF constant value is not the declaration's END; offsets past u16 fail.
    #[test]
    fn declaration_len_by_token_structure() {
        let decl = [
            stream(0),
            reg(0, 2),
            4 << 29 | 1 << 25, // CONST c0, one register: a NaN-pattern value of all ones
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0,
            0,
            5 << 29 | 2 << 24, // extension with two data dwords, one of them all ones
            0xFFFF_FFFF,
            7,
            0xFFFF_FFFF,
        ];
        let read = |i: usize| {
            assert!(i < decl.len(), "read past END at {i}");
            decl[i]
        };
        assert_eq!(declaration_len(read, 4096), Some(decl.len()));
        let d = parse_declaration(&decl).unwrap();
        assert_eq!(d.tokens, decl.len());
        let bits: Vec<u32> = d.constants[0].1.iter().map(|v| v.to_bits()).collect();
        assert_eq!((d.constants[0].0, bits), (0, vec![!0, !0, 0, 0]));
        // no END within max; an unknown token type
        assert_eq!(declaration_len(|_| stream(0), 64), None);
        assert_eq!(declaration_len(|_| 6 << 29, 64), None);
        // 16-dword skips overflow a u16 offset after 1024 of them
        let mut big = vec![stream(0)];
        big.extend(std::iter::repeat_n(2 << 29 | 0x1000_0000 | 15 << 16, 1200));
        big.push(0xFFFF_FFFF);
        assert!(parse_declaration(&big).is_err());
    }

    /// The shader's END is found by instruction structure (D3D9 re-measures it that way): a
    /// 0x0000FFFF inside a comment or a `def` constant is not the end.
    #[test]
    fn function_len_skips_comments_and_def_values() {
        let code = [
            0xFFFF_0101_u32,
            0x0002_FFFE, // comment, two dwords
            0x0000_FFFF,
            0x1234_5678,
            0x0000_0051, // def c0, 0x0000FFFF, 0, 0, 0
            0xA00F_0000,
            0x0000_FFFF,
            0,
            0,
            0,
            0x0000_0001, // mov r0, c0
            0x800F_0000,
            0xA0E4_0000,
            0x0000_FFFF,
        ];
        let read = |i: usize| {
            assert!(i < code.len(), "read past END at {i}");
            code[i]
        };
        assert_eq!(function_len(read, 1 << 16), Some(code.len()));
        assert_eq!(function_len(|i| code[i], 3), None);
    }

    #[test]
    fn vs_bytecode_gets_dcls() {
        let d = parse_declaration(&[stream(0), reg(0, 2), reg(7, 1), 0xFFFF_FFFF]).unwrap();
        let code = [
            0xFFFE_0100,
            0x0000_0001,
            0xC00F_0000,
            0x90E4_0000,
            0x0000_FFFF,
        ]; // mov oPos, v0
        let out = vs_bytecode9(&code, &d).unwrap();
        assert_eq!(out[0], 0xFFFE_0101);
        assert_eq!(&out[1..4], &[0x1F, 0x8000_0000, 0x900F_0000]);
        assert_eq!(&out[4..7], &[0x1F, 0x8000_0005, 0x900F_0007]);
        assert_eq!(&out[7..], &code[1..]);
        assert_eq!(function_len(|i| out[i], out.len()), Some(out.len()));
        assert!(vs_bytecode9(&[0xFFFF_0101], &d).is_none());
        // the translator accepts the result
        crate::sm::parse(&out).unwrap();
        assert!(ps_version_ok(0xFFFF_0104) && !ps_version_ok(0xFFFF_0200));
    }

    #[test]
    fn caps_and_sizes() {
        assert_eq!(level_size(21, 4, 4, 1), 64); // A8R8G8B8
        assert_eq!(level_size(0x3154_5844, 8, 8, 1), 32); // DXT1: 4 blocks x 8 bytes
    }
}

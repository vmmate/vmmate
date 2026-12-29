//! Vertex formats: FVF codes and D3DVERTEXELEMENT9 declarations, and the input layout
//! (wire input elements) a declaration gives a vertex shader.
//!
//! Semantics follow [`crate::abi`]: element (usage, usage index) feeds the shader input of
//! the same D3DDECLUSAGE name and index. Inputs the shader reads but the declaration lacks
//! read zero from a 16-byte zero buffer bound at [`ZERO_SLOT`] (D3D9 leaves them
//! undefined; Metal needs every attribute fed).

use crate::abi::{Semantic, usage};
use crate::resource::D3DERR_INVALIDCALL;

/// The vertex-buffer slot of the zero buffer missing inputs read.
pub const ZERO_SLOT: u32 = 15;

/// D3DDECLTYPE values.
pub mod decltype {
    pub const FLOAT1: u8 = 0;
    pub const FLOAT2: u8 = 1;
    pub const FLOAT3: u8 = 2;
    pub const FLOAT4: u8 = 3;
    pub const D3DCOLOR: u8 = 4;
    pub const UBYTE4: u8 = 5;
    pub const SHORT2: u8 = 6;
    pub const SHORT4: u8 = 7;
    pub const UBYTE4N: u8 = 8;
    pub const SHORT2N: u8 = 9;
    pub const SHORT4N: u8 = 10;
    pub const USHORT2N: u8 = 11;
    pub const USHORT4N: u8 = 12;
    pub const UDEC3: u8 = 13;
    pub const DEC3N: u8 = 14;
    pub const FLOAT16_2: u8 = 15;
    pub const FLOAT16_4: u8 = 16;
    pub const UNUSED: u8 = 17;
}

/// D3DDECLMETHOD values FV-5 names.
pub mod method {
    pub const DEFAULT: u8 = 0;
    pub const CROSSUV: u8 = 3;
    pub const LOOKUPPRESAMPLED: u8 = 6;
}

/// D3DFVF bits.
pub mod d3dfvf {
    pub const POSITION_MASK: u32 = 0x400e;
    pub const XYZ: u32 = 0x2;
    pub const XYZRHW: u32 = 0x4;
    pub const XYZB1: u32 = 0x6;
    pub const XYZB2: u32 = 0x8;
    pub const XYZB5: u32 = 0xe;
    pub const XYZW: u32 = 0x4002;
    pub const NORMAL: u32 = 0x10;
    pub const PSIZE: u32 = 0x20;
    pub const DIFFUSE: u32 = 0x40;
    pub const SPECULAR: u32 = 0x80;
    pub const TEXCOUNT_MASK: u32 = 0xf00;
    pub const TEXCOUNT_SHIFT: u32 = 8;
    pub const LASTBETA_UBYTE4: u32 = 0x1000;
    pub const LASTBETA_D3DCOLOR: u32 = 0x8000;
    /// RESERVED2's bit outside the position mask (FV-1, FV-3 item 2).
    pub const RESERVED2_LOW: u32 = 0x2000;
}

/// D3DVERTEXELEMENT9.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct VertexElement {
    pub stream: u16,
    pub offset: u16,
    pub ty: u8,
    pub method: u8,
    pub usage: u8,
    pub usage_index: u8,
}

impl VertexElement {
    /// From the 8 bytes of a D3DVERTEXELEMENT9.
    pub fn from_bytes(b: [u8; 8]) -> Self {
        VertexElement {
            stream: u16::from_le_bytes([b[0], b[1]]),
            offset: u16::from_le_bytes([b[2], b[3]]),
            ty: b[4],
            method: b[5],
            usage: b[6],
            usage_index: b[7],
        }
    }

    pub fn to_bytes(self) -> [u8; 8] {
        let [s0, s1] = self.stream.to_le_bytes();
        let [o0, o1] = self.offset.to_le_bytes();
        [
            s0,
            s1,
            o0,
            o1,
            self.ty,
            self.method,
            self.usage,
            self.usage_index,
        ]
    }

    /// D3DDECL_END().
    pub const END: VertexElement = VertexElement {
        stream: 0xff,
        offset: 0,
        ty: decltype::UNUSED,
        method: 0,
        usage: 0,
        usage_index: 0,
    };

    pub fn semantic(&self) -> Semantic {
        Semantic::new(self.usage, self.usage_index)
    }
}

/// Bytes of one element of a D3DDECLTYPE.
pub fn type_size(ty: u8) -> u32 {
    use decltype::*;
    match ty {
        FLOAT1 | D3DCOLOR | UBYTE4 | SHORT2 | UBYTE4N | SHORT2N | USHORT2N | UDEC3 | DEC3N
        | FLOAT16_2 => 4,
        FLOAT2 | SHORT4 | SHORT4N | USHORT4N | FLOAT16_4 => 8,
        FLOAT3 => 12,
        FLOAT4 => 16,
        _ => 0,
    }
}

/// D3DDECLTYPE -> the executor's (DXGI) vertex format (the D3D9 shader inputs are float4).
/// The integer types (UBYTE4, SHORT2, SHORT4) fetch integers: a programmable vertex shader
/// converts them at entry ([`int_kind`], `VsVariant::uint_inputs`/`sint_inputs`). UDEC3 and
/// DEC3N fetch their one 32-bit word, which the shader unpacks to (x, y, z, 1) at entry
/// ([`packed_kind`], `sm::PackedInputs`): no DXGI or Metal vertex format gives w = 1. The
/// device offers them only with VMMATE_D3D9_CAPS (D3DCAPS9.DeclTypes).
pub fn dxgi_format(ty: u8) -> Option<u32> {
    use decltype::*;
    Some(match ty {
        FLOAT1 => 41,
        FLOAT2 => 16,
        FLOAT3 => 6,
        FLOAT4 => 2,
        D3DCOLOR => 87, // B8G8R8A8_UNORM: D3DCOLOR's bytes are b, g, r, a
        UBYTE4 => 30,   // R8G8B8A8_UINT
        SHORT2 => 38,   // R16G16_SINT
        SHORT4 => 14,   // R16G16B16A16_SINT
        UBYTE4N => 28,
        SHORT2N => 37,  // R16G16_SNORM
        SHORT4N => 13,  // R16G16B16A16_SNORM
        USHORT2N => 35, // R16G16_UNORM
        USHORT4N => 11,
        FLOAT16_2 => 34,
        FLOAT16_4 => 10,
        UDEC3 | DEC3N => 42, // R32_UINT
        _ => return None,
    })
}

/// An integer D3DDECLTYPE the shader must convert to float: Some(signed).
pub fn int_kind(ty: u8) -> Option<bool> {
    use decltype::*;
    match ty {
        UBYTE4 => Some(false),
        SHORT2 | SHORT4 => Some(true),
        _ => None,
    }
}

/// A packed 10:10:10 D3DDECLTYPE the shader must unpack: Some(signed), i.e. Some(false) for
/// UDEC3 ((x, y, z, 1), unnormalized) and Some(true) for DEC3N ((x, y, z) / 511 clamped
/// to -1, w = 1).
pub fn packed_kind(ty: u8) -> Option<bool> {
    use decltype::*;
    match ty {
        UDEC3 => Some(false),
        DEC3N => Some(true),
        _ => None,
    }
}

/// Whether a draw refuses a UDEC3/DEC3N element its vertex shader reads: without the caps
/// (D3DCAPS9.DeclTypes does not offer them), in a fixed-function draw (its shaders read
/// float inputs and have no unpack prologue yet), or at an offset that is not a multiple of
/// 4 (the R32_UINT fetch; Metal needs 4-byte aligned vertex attributes).
pub fn refused_packed(e: &VertexElement, caps: bool, fixed_function: bool) -> bool {
    packed_kind(e.ty).is_some() && (!caps || fixed_function || !e.offset.is_multiple_of(4))
}

/// The declaration an FVF code stands for (stream 0; d3d9-tables.md section Q, FV-2 and FV-3).
/// Every code has one, possibly with no elements (FV-3 item 1).
pub fn from_fvf(fvf: u32) -> Vec<VertexElement> {
    use d3dfvf::*;
    use decltype::*;
    let mut d = Vec::with_capacity(8);
    let mut offset = 0u16;
    let mut push = |ty: u8, usage: u8, usage_index: u8| {
        d.push(VertexElement {
            stream: 0,
            offset,
            ty,
            method: 0,
            usage,
            usage_index,
        });
        offset += type_size(ty) as u16;
    };
    // FV-1 position field, FV-2 item 1: no position bits give no position element, and the
    // first element present starts at offset 0. FV-3 item 1: 0x4000 itself and 0x4004 to 0x400E
    // make no position element and no betas, and the other fields still make theirs.
    let betas = match fvf & POSITION_MASK {
        0 => 0,
        XYZ => {
            push(FLOAT3, usage::POSITION, 0);
            0
        }
        XYZRHW => {
            push(FLOAT4, usage::POSITIONT, 0);
            0
        }
        XYZW => {
            push(FLOAT4, usage::POSITION, 0);
            0
        }
        p @ XYZB1..=XYZB5 => {
            push(FLOAT3, usage::POSITION, 0);
            ((p - XYZB1) / 2 + 1) as u8
        }
        _ => 0,
    };
    // FV-2a. Both LASTBETA flags at once take the UBYTE4 form (WIN, run 18).
    let last = if fvf & LASTBETA_UBYTE4 != 0 {
        Some(UBYTE4)
    } else if fvf & LASTBETA_D3DCOLOR != 0 {
        Some(D3DCOLOR)
    } else {
        None
    };
    match (betas, last) {
        // FV-2b: a LASTBETA flag without XYZBn is ignored.
        (0, _) => {}
        // FV-2a exception (NEEDS-SOURCE, retained): XYZB2 | LASTBETA_D3DCOLOR.
        (2, Some(D3DCOLOR)) => {
            push(D3DCOLOR, usage::BLENDWEIGHT, 0);
            push(UBYTE4, usage::BLENDINDICES, 0);
        }
        (n, Some(ty)) => {
            if n > 1 {
                push(FLOAT1 + n - 2, usage::BLENDWEIGHT, 0);
            }
            push(ty, usage::BLENDINDICES, 0);
        }
        (5, None) => {
            push(FLOAT4, usage::BLENDWEIGHT, 0);
            push(FLOAT1, usage::BLENDINDICES, 0);
        }
        (n, None) => push(FLOAT1 + n - 1, usage::BLENDWEIGHT, 0),
    }
    // FV-2 items 2 to 5; PSIZE after NORMAL (WIN, run 18).
    if fvf & NORMAL != 0 {
        push(FLOAT3, usage::NORMAL, 0);
    }
    if fvf & PSIZE != 0 {
        push(FLOAT1, usage::PSIZE, 0);
    }
    if fvf & DIFFUSE != 0 {
        push(D3DCOLOR, usage::COLOR, 0);
    }
    if fvf & SPECULAR != 0 {
        push(D3DCOLOR, usage::COLOR, 1);
    }
    // FV-3 item 2: the 0x2000 bit adds FLOAT1 FOG 0, after the colours and before the texture
    // sets (WIN, run 18)
    if fvf & RESERVED2_LOW != 0 {
        push(FLOAT1, usage::FOG, 0);
    }
    // FV-2 item 6 with FV-1's size bits; FV-3: sets beyond eight have none and are two floats.
    for n in 0..(fvf & TEXCOUNT_MASK) >> TEXCOUNT_SHIFT {
        let size = if n < 8 { (fvf >> (16 + 2 * n)) & 3 } else { 0 };
        let ty = match size {
            0 => FLOAT2,
            1 => FLOAT3,
            2 => FLOAT4,
            _ => FLOAT1,
        };
        push(ty, usage::TEXCOORD, n as u8);
    }
    d
}

/// The stride of an FVF's vertices.
pub fn fvf_stride(fvf: u32) -> u32 {
    from_fvf(fvf).iter().map(|e| type_size(e.ty)).sum()
}

/// CreateVertexDeclaration's answer to a refused D3DVERTEXELEMENT9 array: E_FAIL, and no
/// declaration (d3d9-tables.md section Q, FV-5 item 1).
pub const E_FAIL: i32 = 0x8000_4005_u32 as i32;

/// FV-5: what CreateVertexDeclaration reads at most, 64 elements and the end; an array with
/// no end within 65 elements is refused.
pub const DECL_READ_MAX: usize = 65;

/// Reads a D3DVERTEXELEMENT9 array up to D3DDECL_END (`read(i)` = element i's bytes), at
/// most `max` elements with the end, and gives the elements before it (d3d9-tables.md
/// section Q, FV-5).
pub fn parse_decl(read: impl Fn(usize) -> [u8; 8], max: usize) -> Result<Vec<VertexElement>, i32> {
    read_decl(read, max, true)
}

/// Reads the D3DVERTEXELEMENT9 array the Direct3D 8 face converted from a D3D8 declaration
/// (d3d9-tables.md section T, D8-3): FV-5 is not applied, and the face refuses a register bound
/// twice, a repeated (usage, usage index) pair (D8-3, WIN, run 19). Every value later code reads
/// as a size, an offset, a stream number or a table index is still bounded as [`parse_decl`]
/// bounds it: the end within `max`, offsets, streams, types, methods, usages and usage indices.
/// Those refusals are D3DERR_INVALIDCALL, the face's answer (D8-2, D8-3).
pub fn parse_converted_decl(
    read: impl Fn(usize) -> [u8; 8],
    max: usize,
) -> Result<Vec<VertexElement>, i32> {
    read_decl(read, max, false)
}

fn read_decl(
    read: impl Fn(usize) -> [u8; 8],
    max: usize,
    fv5: bool,
) -> Result<Vec<VertexElement>, i32> {
    let refused_hr = if fv5 { E_FAIL } else { D3DERR_INVALIDCALL };
    let mut out: Vec<VertexElement> = Vec::new();
    for i in 0..max {
        let e = VertexElement::from_bytes(read(i));
        // FV-5: D3DDECL_END() ends the array; any other stream 0xFF element is refused, also one
        // at offset 0 with type UNUSED whose method, usage or usage index is not 0 (item 1)
        if e.stream == 0xff {
            return if e == VertexElement::END {
                Ok(out)
            } else {
                Err(refused_hr)
            };
        }
        // FV-5 item 1: a type of UNUSED or above, an offset that is not a multiple of 4, a
        // stream of 16 or more, a method above LOOKUPPRESAMPLED (6), a usage above SAMPLE (13) and
        // a usage index above 15, a (usage, usage index) pair listed twice (also D8-3's register
        // bound twice); with `fv5` also every method other than DEFAULT (item 3) and the usage
        // SAMPLE (D8-3: not for converted D3D8 elements). Every refusal is E_FAIL, so the order of
        // the checks is not visible.
        let refused = e.ty >= decltype::UNUSED
            || !e.offset.is_multiple_of(4)
            || e.stream >= 16
            || e.method > method::LOOKUPPRESAMPLED
            || e.usage > usage::SAMPLE
            || e.usage_index > 15
            || out
                .iter()
                .any(|o| (o.usage, o.usage_index) == (e.usage, e.usage_index))
            || fv5 && (e.method != method::DEFAULT || e.usage == usage::SAMPLE);
        if refused {
            return Err(refused_hr);
        }
        // FV-5 item 2: accepted as they are: offsets out of order, gaps, any stream below 16,
        // POSITION 1 and NORMAL 1
        out.push(e);
    }
    // FV-5 item 1: no end within `max` elements (65 elements before the end)
    Err(refused_hr)
}

/// The FVF code of a declaration (GetFVF after SetVertexDeclaration), 0 when it has none
/// (d3d9-tables.md section Q, FV-4).
pub fn to_fvf(decl: &[VertexElement]) -> u32 {
    use d3dfvf::*;
    use decltype::*;
    let (mut position, mut weights, mut indices) = (0, 0u32, 0);
    let (mut fvf, mut sets, mut end) = (0, [None; 8], 0u32);
    for e in decl {
        // FV-4 item 5: an element on a stream other than 0 gives 0; item 6 (OWN): so does a
        // method other than DEFAULT. Item 3: the order of the elements is not compared, but each must start
        // where the previous one in the array ends, the first at 0.
        if e.stream != 0 || e.method != method::DEFAULT || u32::from(e.offset) != end {
            return 0;
        }
        end += type_size(e.ty);
        match (e.usage, e.usage_index, e.ty) {
            (usage::POSITION, 0, FLOAT3) => position = XYZ,
            (usage::POSITIONT, 0, FLOAT4) => position = XYZRHW,
            // FV-4 item 2: FLOATn weights give XYZBn, and indices add one beta and their
            // LASTBETA flag
            (usage::BLENDWEIGHT, 0, FLOAT1..=FLOAT4) => weights = u32::from(e.ty - FLOAT1) + 1,
            (usage::BLENDINDICES, 0, UBYTE4) => indices = LASTBETA_UBYTE4,
            (usage::BLENDINDICES, 0, D3DCOLOR) => indices = LASTBETA_D3DCOLOR,
            (usage::NORMAL, 0, FLOAT3) => fvf |= NORMAL,
            (usage::PSIZE, 0, FLOAT1) => fvf |= PSIZE,
            (usage::COLOR, 0, D3DCOLOR) => fvf |= DIFFUSE,
            (usage::COLOR, 1, D3DCOLOR) => fvf |= SPECULAR,
            // FV-1's size bits; item 5: a set of index 8 or more has none, and the answer is 0,
            // as it is when the set is already taken (WIN, run 21: COLOR 2 then TEXCOORD 0)
            (usage::TEXCOORD, i @ 0..8, FLOAT1..=FLOAT4) => {
                let set = &mut sets[usize::from(i)];
                if set.is_some() {
                    return 0;
                }
                *set = Some(match e.ty {
                    FLOAT2 => 0,
                    FLOAT3 => 1,
                    FLOAT4 => 2,
                    _ => 3,
                })
            }
            // FV-4 item 4: POSITION 1 and NORMAL 1 ("N/A") are left out
            (usage::POSITION | usage::NORMAL, 1, _) => {}
            // FV-4 item 5: an element of a (usage, usage index) outside Microsoft's table takes
            // the set after the highest set taken so far (set 0 when none is), sized by its type
            // in floats (WIN, runs 18, 21 and 23: the last set taken, after a position, after
            // TEXCOORD 0 and as three or four of them; NEEDS-SOURCE, retained, after a set of
            // higher index than the sets before it)
            (u, i, _) if !in_table(u, i) => {
                let next = sets.iter().rposition(Option::is_some).map_or(0, |n| n + 1);
                let Some(set) = sets.get_mut(next) else {
                    return 0;
                };
                *set = Some(match type_size(e.ty) / 4 {
                    1 => 3,
                    2 => 0,
                    3 => 1,
                    _ => 2,
                });
            }
            // FV-4 item 5: FLOAT4 POSITION 0 and a type outside Microsoft's table give 0, and so
            // does FV-2a's D3DCOLOR weight (item 2)
            _ => return 0,
        }
    }
    // FV-4 item 5: no code without a position element. Betas beside an XYZRHW position are not
    // in Microsoft's table: 0 [NEEDS-SOURCE; questions.md FV-4]
    let betas = weights + u32::from(indices != 0);
    match (position, betas) {
        (0, _) | (XYZRHW, 1..) => return 0,
        (XYZ, 1..) => fvf |= (XYZB1 + 2 * (betas - 1)) | indices,
        _ => fvf |= position,
    }
    // FV-4 item 4: a texture set after a missing one is left out
    let count = sets.iter().take_while(|s| s.is_some()).count();
    fvf |= (count as u32) << TEXCOUNT_SHIFT;
    for (n, size) in sets.iter().take(count).enumerate() {
        fvf |= size.unwrap_or(0) << (16 + 2 * n);
    }
    fvf
}

/// A (usage, usage index) in Microsoft's table of declarations and FVF codes (FV-4).
fn in_table(u: u8, i: u8) -> bool {
    matches!(
        (u, i),
        (usage::POSITION | usage::NORMAL | usage::COLOR, 0 | 1)
            | (
                usage::POSITIONT | usage::BLENDWEIGHT | usage::BLENDINDICES | usage::PSIZE,
                0
            )
            | (usage::TEXCOORD, _)
    )
}

/// One wire input element (owning its semantic name).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InputElement {
    pub semantic: &'static str,
    pub semantic_index: u32,
    pub format: u32,
    pub slot: u32,
    pub offset: u32,
}

/// The input layout for a declaration and the vertex shader's inputs (in signature
/// order). Shader inputs the declaration lacks are fed from [`ZERO_SLOT`]; the second
/// value says whether that slot is needed. Elements of unsupported types are reported as
/// Err(the D3DDECLTYPE).
pub fn input_layout(
    decl: &[VertexElement],
    shader_inputs: &[(Semantic, u32)],
) -> Result<(Vec<InputElement>, bool), u8> {
    let mut out = Vec::new();
    let mut zero = false;
    for (sem, _reg) in shader_inputs {
        let name = crate::abi::usage_name(sem.usage);
        match decl.iter().find(|e| e.semantic() == *sem) {
            Some(e) => out.push(InputElement {
                semantic: name,
                semantic_index: u32::from(sem.index),
                format: dxgi_format(e.ty).ok_or(e.ty)?,
                slot: u32::from(e.stream),
                offset: u32::from(e.offset),
            }),
            None => {
                zero = true;
                out.push(InputElement {
                    semantic: name,
                    semantic_index: u32::from(sem.index),
                    format: 2, // R32G32B32A32_FLOAT
                    slot: ZERO_SLOT,
                    offset: 0,
                });
            }
        }
    }
    Ok((out, zero))
}

/// The vertex-shader inputs of the fixed-function pipeline for a declaration: each
/// element the generated shader can consume, in declaration order.
pub fn ff_inputs(decl: &[VertexElement]) -> Vec<(Semantic, u32)> {
    decl.iter()
        .filter(|e| {
            matches!(
                e.usage,
                usage::POSITION
                    | usage::POSITIONT
                    | usage::NORMAL
                    | usage::COLOR
                    | usage::TEXCOORD
                    | usage::PSIZE
                    | usage::BLENDWEIGHT
            ) && e.usage_index < 8
        })
        .enumerate()
        .map(|(i, e)| (e.semantic(), i as u32))
        .collect()
}

/// Vertex count of `count` primitives of D3DPRIMITIVETYPE `pt` (1 points, 2 line list,
/// 3 line strip, 4 triangle list, 5 strip, 6 fan); 0 for unknown types.
pub fn vertex_count(pt: u32, count: u32) -> u32 {
    match pt {
        1 => count,
        2 => count.saturating_mul(2),
        3 => count.saturating_add(1),
        4 => count.saturating_mul(3),
        5 | 6 => count.saturating_add(2),
        _ => 0,
    }
}

/// D3DPRIMITIVETYPE -> D3D11 topology (fans are drawn as lists of generated indices).
pub fn topology(pt: u32) -> Option<u32> {
    match pt {
        1 => Some(1),
        2 => Some(2),
        3 => Some(3),
        4 | 6 => Some(4),
        5 => Some(5),
        _ => None,
    }
}

/// Triangle-list indices for a fan of `count` triangles over `fan` (vertex indices).
pub fn fan_to_list(fan: impl Fn(u32) -> u32, count: u32, out: &mut Vec<u32>) {
    out.clear();
    out.reserve(count as usize * 3);
    for i in 0..count {
        out.extend_from_slice(&[fan(i.wrapping_add(1)), fan(i.wrapping_add(2)), fan(0)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(fvf: u32) -> Vec<(u16, u8, u8)> {
        from_fvf(fvf)
            .iter()
            .map(|e| (e.offset, e.ty, e.usage))
            .collect()
    }

    /// FV-2a and FV-2b: the betas of XYZB1 to XYZB5 with no flag and with each LASTBETA.
    #[test]
    fn blend_parts_follow_windows() {
        use decltype::*;
        use usage::{BLENDINDICES as BI, BLENDWEIGHT as BW, POSITION as P};
        let xyzb = |n: u32| d3dfvf::XYZB1 + 2 * (n - 1);
        let ub = d3dfvf::LASTBETA_UBYTE4;
        let col = d3dfvf::LASTBETA_D3DCOLOR;
        for n in 1..=4 {
            let w = FLOAT1 + n as u8 - 1;
            assert_eq!(parts(xyzb(n)), [(0, FLOAT3, P), (12, w, BW)], "XYZB{n}");
        }
        assert_eq!(
            parts(d3dfvf::XYZB5),
            [(0, FLOAT3, P), (12, FLOAT4, BW), (28, FLOAT1, BI)]
        );
        assert_eq!(parts(xyzb(1) | ub), [(0, FLOAT3, P), (12, UBYTE4, BI)]);
        assert_eq!(parts(xyzb(1) | col), [(0, FLOAT3, P), (12, D3DCOLOR, BI)]);
        for n in 2..=5 {
            let w = FLOAT1 + n as u8 - 2;
            let end = 12 + 4 * (n as u16 - 1);
            assert_eq!(
                parts(xyzb(n) | ub),
                [(0, FLOAT3, P), (12, w, BW), (end, UBYTE4, BI)],
                "XYZB{n} | LASTBETA_UBYTE4"
            );
            if n != 2 {
                assert_eq!(
                    parts(xyzb(n) | col),
                    [(0, FLOAT3, P), (12, w, BW), (end, D3DCOLOR, BI)],
                    "XYZB{n} | LASTBETA_D3DCOLOR"
                );
            }
        }
        assert_eq!(
            parts(xyzb(2) | col),
            [(0, FLOAT3, P), (12, D3DCOLOR, BW), (16, UBYTE4, BI)]
        );
        assert_eq!(fvf_stride(xyzb(2) | col), 20);
        assert_eq!(parts(d3dfvf::XYZ | ub), [(0, FLOAT3, P)]);
        assert_eq!(parts(d3dfvf::XYZW | col), [(0, FLOAT4, P)]);
    }

    fn el(offset: u16, ty: u8, usage: u8, usage_index: u8) -> VertexElement {
        VertexElement {
            stream: 0,
            offset,
            ty,
            method: 0,
            usage,
            usage_index,
        }
    }

    /// FV-1 and FV-2: every position kind, every component bit in FV-2's order on stream 0
    /// with method DEFAULT, eight texture sets of each size, and the stride.
    #[test]
    fn fv2_order_offsets_sizes_and_stride() {
        use d3dfvf::*;
        use decltype::*;
        let pos = el(0, FLOAT3, usage::POSITION, 0);
        assert_eq!(from_fvf(XYZ), [pos]);
        assert_eq!(from_fvf(XYZRHW), [el(0, FLOAT4, usage::POSITIONT, 0)]);
        assert_eq!(from_fvf(XYZW), [el(0, FLOAT4, usage::POSITION, 0)]);
        assert_eq!(
            [fvf_stride(XYZ), fvf_stride(XYZRHW), fvf_stride(XYZW)],
            [12, 16, 16]
        );
        for (bit, e) in [
            (NORMAL, el(12, FLOAT3, usage::NORMAL, 0)),
            (PSIZE, el(12, FLOAT1, usage::PSIZE, 0)),
            (DIFFUSE, el(12, D3DCOLOR, usage::COLOR, 0)),
            (SPECULAR, el(12, D3DCOLOR, usage::COLOR, 1)),
        ] {
            assert_eq!(from_fvf(XYZ | bit), [pos, e], "{bit:#x}");
            assert_eq!(fvf_stride(XYZ | bit), 12 + type_size(e.ty));
        }
        let all = XYZB1 | NORMAL | PSIZE | DIFFUSE | SPECULAR | (2 << TEXCOUNT_SHIFT);
        assert_eq!(
            from_fvf(all),
            [
                pos,
                el(12, FLOAT1, usage::BLENDWEIGHT, 0),
                el(16, FLOAT3, usage::NORMAL, 0),
                el(28, FLOAT1, usage::PSIZE, 0),
                el(32, D3DCOLOR, usage::COLOR, 0),
                el(36, D3DCOLOR, usage::COLOR, 1),
                el(40, FLOAT2, usage::TEXCOORD, 0),
                el(48, FLOAT2, usage::TEXCOORD, 1),
            ]
        );
        assert_eq!(fvf_stride(all), 56);
        // FV-1: size 0 is two floats, 1 three, 2 four, 3 one
        for (size, ty) in [(0, FLOAT2), (1, FLOAT3), (2, FLOAT4), (3, FLOAT1)] {
            let bits = (0..8).fold(0, |a, n| a | size << (16 + 2 * n));
            let d = from_fvf(XYZ | (8 << TEXCOUNT_SHIFT) | bits);
            let bytes = type_size(ty) as u16;
            assert_eq!(d.len(), 9);
            for n in 0..8u8 {
                let want = el(12 + bytes * u16::from(n), ty, usage::TEXCOORD, n);
                assert_eq!(d[1 + usize::from(n)], want, "size {size}, set {n}");
            }
            assert_eq!(
                fvf_stride(XYZ | (8 << TEXCOUNT_SHIFT) | bits),
                12 + 8 * u32::from(bytes)
            );
        }
        // set n's size bits are at 16 + 2n
        assert_eq!(
            from_fvf(XYZ | (3 << TEXCOUNT_SHIFT) | (1 << 16) | (2 << 18) | (3 << 20)),
            [
                pos,
                el(12, FLOAT3, usage::TEXCOORD, 0),
                el(24, FLOAT4, usage::TEXCOORD, 1),
                el(40, FLOAT1, usage::TEXCOORD, 2),
            ]
        );
    }

    /// FV-2 item 1: a code with no position bits has no position element, and the first
    /// element present starts at offset 0.
    #[test]
    fn fv2_no_position_bits() {
        use d3dfvf::*;
        use decltype::*;
        assert_eq!(from_fvf(0), []);
        assert_eq!(from_fvf(DIFFUSE), [el(0, D3DCOLOR, usage::COLOR, 0)]);
        assert_eq!(
            from_fvf(NORMAL | (1 << TEXCOUNT_SHIFT)),
            [
                el(0, FLOAT3, usage::NORMAL, 0),
                el(12, FLOAT2, usage::TEXCOORD, 0)
            ]
        );
        assert_eq!(fvf_stride(NORMAL | (1 << TEXCOUNT_SHIFT)), 20);
        // FV-2b: a LASTBETA flag without XYZBn is ignored here too
        assert_eq!(from_fvf(DIFFUSE | LASTBETA_UBYTE4), from_fvf(DIFFUSE));
        // FV-4: no code without a position element
        assert_eq!(to_fvf(&from_fvf(DIFFUSE)), 0);
    }

    /// FV-2a: both LASTBETA flags at once take the UBYTE4 form, as LASTBETA_UBYTE4 alone.
    #[test]
    fn fv2a_both_lastbeta_flags() {
        use d3dfvf::*;
        for code in [XYZB1, XYZB2, 0xa, 0xc, XYZB5] {
            let both = from_fvf(code | LASTBETA_UBYTE4 | LASTBETA_D3DCOLOR);
            assert_eq!(both, from_fvf(code | LASTBETA_UBYTE4));
            let last = both.last().unwrap();
            assert_eq!(
                (last.ty, last.usage),
                (decltype::UBYTE4, usage::BLENDINDICES),
                "{code:#x}"
            );
        }
    }

    /// FV-3: the codes Microsoft does not allow, case by case as WP-29 records them (SetFVF
    /// D3D_OK and GetFVF the code are FV-6's, at the device).
    #[test]
    fn fv3_codes_microsoft_does_not_allow() {
        use d3dfvf::*;
        use decltype::*;
        use usage::{BLENDINDICES as BI, COLOR, FOG, NORMAL as N, POSITION as P, TEXCOORD as T};
        let pos = el(0, FLOAT3, P, 0);
        // item 1: a position field of 0x4000 itself or 0x4004 to 0x400E makes no position element
        // and no betas; the other fields make theirs from offset 0
        for code in std::iter::once(0x4000).chain((0x4004..=0x400e).step_by(2)) {
            assert_eq!(from_fvf(code), [], "{code:#x}");
            assert_eq!(fvf_stride(code), 0, "{code:#x}");
            assert_eq!(from_fvf(code | LASTBETA_UBYTE4), [], "{code:#x}");
            assert_eq!(
                from_fvf(code | DIFFUSE),
                [el(0, D3DCOLOR, COLOR, 0)],
                "{code:#x}"
            );
            // with fields other than DIFFUSE (WIN, run 18: 0x4014, 0x410E)
            let rest = NORMAL | SPECULAR | (2 << TEXCOUNT_SHIFT);
            assert_eq!(from_fvf(code | rest), from_fvf(rest), "{code:#x}");
        }
        assert_eq!(from_fvf(0x4040), [el(0, D3DCOLOR, COLOR, 0)]);
        assert_eq!(from_fvf(0x4014), [el(0, FLOAT3, N, 0)]);
        assert_eq!(from_fvf(0x410e), [el(0, FLOAT2, T, 0)]);
        // item 2: the 0x2000 bit adds FLOAT1 FOG 0 after the colours and before the texture sets
        assert_eq!(from_fvf(0x2002), [pos, el(12, FLOAT1, FOG, 0)]);
        assert_eq!(fvf_stride(0x2002), 16);
        assert_eq!(
            from_fvf(0x6002),
            [el(0, FLOAT4, P, 0), el(16, FLOAT1, FOG, 0)]
        );
        assert_eq!(
            from_fvf(0x21f2),
            [
                pos,
                el(12, FLOAT3, N, 0),
                el(24, FLOAT1, usage::PSIZE, 0),
                el(28, D3DCOLOR, COLOR, 0),
                el(32, D3DCOLOR, COLOR, 1),
                el(36, FLOAT1, FOG, 0),
                el(40, FLOAT2, T, 0),
            ]
        );
        assert_eq!(fvf_stride(0x21f2), 48);
        assert_eq!(
            from_fvf(0x2008),
            [
                pos,
                el(12, FLOAT2, usage::BLENDWEIGHT, 0),
                el(20, FLOAT1, FOG, 0)
            ]
        );
        assert_eq!(
            from_fvf(XYZB1 | LASTBETA_UBYTE4 | 0x2000 | NORMAL | (1 << TEXCOUNT_SHIFT)),
            [
                pos,
                el(12, UBYTE4, BI, 0),
                el(16, FLOAT3, N, 0),
                el(28, FLOAT1, FOG, 0),
                el(32, FLOAT2, T, 0),
            ]
        );
        assert_eq!(from_fvf(0x6000), [el(0, FLOAT1, FOG, 0)]);
        // item 3: XYZRHW with NORMAL gives both elements
        assert_eq!(
            from_fvf(XYZRHW | NORMAL),
            [el(0, FLOAT4, usage::POSITIONT, 0), el(16, FLOAT3, N, 0)]
        );
        // item 4: a count above 8 gives that many sets, the sets beyond eight two floats each
        // whatever the size bits (here one float for sets 0 to 7)
        for count in [9u8, 15] {
            let code = XYZ | (u32::from(count) << TEXCOUNT_SHIFT) | 0xffff_0000;
            let d = from_fvf(code);
            assert_eq!(d.len(), 1 + usize::from(count));
            for n in 0..count {
                let want = if n < 8 {
                    el(12 + 4 * u16::from(n), FLOAT1, T, n)
                } else {
                    el(44 + 8 * u16::from(n - 8), FLOAT2, T, n)
                };
                assert_eq!(d[1 + usize::from(n)], want, "count {count}, set {n}");
            }
            assert_eq!(fvf_stride(code), 44 + 8 * (u32::from(count) - 8));
        }
        // the records' counts 9 (0x0902) and 15: FLOAT2 sets at offsets 12 to 76 and 12 to 124
        for (code, count) in [(0x0902, 9u8), (XYZ | TEXCOUNT_MASK, 15)] {
            let d = from_fvf(code);
            let want: Vec<VertexElement> = std::iter::once(pos)
                .chain((0..count).map(|n| el(12 + 8 * u16::from(n), FLOAT2, T, n)))
                .collect();
            assert_eq!(d, want, "{code:#x}");
        }
        assert_eq!(fvf_stride(XYZ | TEXCOUNT_MASK), 132);
        // item 5: RESERVED0 is ignored, and so are the size bits of sets beyond the count
        assert_eq!(from_fvf(0x0003), [pos]);
        let base = XYZ | NORMAL | DIFFUSE | (1 << TEXCOUNT_SHIFT);
        assert_eq!(from_fvf(base | 1), from_fvf(base));
        assert_eq!(from_fvf(XYZ | 0x8000_0000), [pos]);
        assert_eq!(from_fvf(0x40102), [pos, el(12, FLOAT2, T, 0)]);
        assert_eq!(
            from_fvf(XYZ | (1 << TEXCOUNT_SHIFT) | 0xfffc_0000),
            from_fvf(XYZ | (1 << TEXCOUNT_SHIFT))
        );
    }

    /// FV-4: the FVF of a declaration, each declaration of items 1 to 5 with its recorded answer
    /// and each retained case with its retained answer.
    #[test]
    fn fv4_fvf_of_a_declaration() {
        use d3dfvf::*;
        use decltype::*;
        use usage::{
            BLENDINDICES as BI, BLENDWEIGHT as BW, COLOR, NORMAL as N, POSITION as P,
            POSITIONT as PT, PSIZE as PS, TEXCOORD as T,
        };
        let tex = |n: u32| n << TEXCOUNT_SHIFT;
        // an FVF's own declaration gives the code back
        for code in [
            XYZ,
            XYZRHW,
            XYZ | NORMAL,
            XYZ | PSIZE,
            XYZ | DIFFUSE,
            XYZ | SPECULAR,
            XYZRHW | DIFFUSE | SPECULAR | tex(1),
            XYZ | NORMAL | PSIZE | DIFFUSE | SPECULAR | tex(8),
            XYZ | tex(8) | 0xffff_0000,
            XYZ | tex(8) | 0x5555_0000,
            XYZ | tex(8) | 0xaaaa_0000,
            XYZ | tex(4) | (1 << 16) | (2 << 18) | (3 << 20),
            XYZRHW | NORMAL,
            XYZB2,
            XYZB2 | LASTBETA_UBYTE4,
            XYZB1 | LASTBETA_UBYTE4 | DIFFUSE,
        ] {
            assert_eq!(to_fvf(&from_fvf(code)), code, "{code:#x}");
        }
        let pos = el(0, FLOAT3, P, 0);
        let fvf =
            |decl: &[VertexElement], want: u32, why: &str| assert_eq!(to_fvf(decl), want, "{why}");
        // item 1: Microsoft's table, the codes OR'd with the count of texture sets
        fvf(&[pos, el(12, FLOAT3, N, 0)], 0x012, "normal");
        fvf(
            &[
                pos,
                el(12, FLOAT1, PS, 0),
                el(16, D3DCOLOR, COLOR, 0),
                el(20, D3DCOLOR, COLOR, 1),
            ],
            0x0e2,
            "point size and colours",
        );
        fvf(
            &[pos, el(12, FLOAT2, T, 0), el(20, FLOAT2, T, 1)],
            0x202,
            "two sets",
        );
        fvf(
            &[pos, el(12, FLOAT1, T, 0), el(16, FLOAT4, T, 1)],
            0xb_0202,
            "set sizes",
        );
        fvf(
            &[el(0, FLOAT4, PT, 0), el(16, FLOAT3, N, 0)],
            0x014,
            "XYZRHW | NORMAL",
        );
        // item 2: the betas; a BLENDINDICES element counts as one more beta and sets its flag
        fvf(&[pos, el(12, FLOAT2, BW, 0)], 0x008, "FLOAT2 weights");
        fvf(
            &[pos, el(12, FLOAT1, BW, 0), el(16, UBYTE4, BI, 0)],
            0x1008,
            "UBYTE4 indices",
        );
        fvf(
            &[pos, el(12, FLOAT1, BW, 0), el(16, D3DCOLOR, BI, 0)],
            0x8008,
            "D3DCOLOR indices",
        );
        fvf(&[pos, el(12, UBYTE4, BI, 0)], 0x1006, "indices alone");
        // NEEDS-SOURCE, retained: FLOATn weights give XYZBn, indices add one beta and their flag
        fvf(&[pos, el(12, FLOAT1, BW, 0)], 0x006, "FLOAT1 weights");
        fvf(&[pos, el(12, FLOAT3, BW, 0)], 0x00a, "FLOAT3 weights");
        fvf(&[pos, el(12, FLOAT4, BW, 0)], 0x00c, "FLOAT4 weights");
        fvf(
            &[pos, el(12, FLOAT4, BW, 0), el(28, UBYTE4, BI, 0)],
            0x100e,
            "FLOAT4 weights with indices",
        );
        fvf(
            &[pos, el(12, D3DCOLOR, BW, 0), el(16, UBYTE4, BI, 0)],
            0,
            "FV-2a's exception declaration",
        );
        fvf(
            &[pos, el(12, FLOAT4, BW, 0), el(28, FLOAT1, BI, 0)],
            0,
            "FLOAT1 indices",
        );
        // WIN, run 21: a weight, indices, or both beside POSITIONT
        fvf(
            &[el(0, FLOAT4, PT, 0), el(16, FLOAT1, BW, 0)],
            0,
            "betas beside XYZRHW",
        );
        fvf(
            &[el(0, FLOAT4, PT, 0), el(16, UBYTE4, BI, 0)],
            0,
            "indices beside XYZRHW",
        );
        fvf(
            &[
                el(0, FLOAT4, PT, 0),
                el(16, FLOAT1, BW, 0),
                el(20, UBYTE4, BI, 0),
            ],
            0,
            "a weight and indices beside XYZRHW",
        );
        // item 3: the order is not compared, but each element starts where the previous one ends
        fvf(
            &[pos, el(12, D3DCOLOR, COLOR, 0), el(16, FLOAT3, N, 0)],
            0x052,
            "any order",
        );
        fvf(&[pos, el(16, FLOAT3, N, 0)], 0, "a gap");
        fvf(
            &[pos, el(16, D3DCOLOR, COLOR, 0), el(12, FLOAT1, PS, 0)],
            0,
            "offsets out of order",
        );
        fvf(&[el(4, FLOAT3, P, 0)], 0, "the first not at 0");
        // WIN, run 18: the position anywhere, texture sets in any index order
        fvf(
            &[el(0, FLOAT3, N, 0), el(12, FLOAT3, P, 0)],
            0x012,
            "position second",
        );
        fvf(
            &[pos, el(12, FLOAT2, T, 1), el(20, FLOAT2, T, 0)],
            0x202,
            "sets out of index order",
        );
        // item 4: "N/A" elements and a set after a missing one are left out
        fvf(&[pos, el(12, FLOAT3, P, 1)], 0x002, "POSITION 1");
        fvf(&[pos, el(12, FLOAT3, N, 1)], 0x002, "NORMAL 1");
        fvf(&[pos, el(12, FLOAT2, T, 1)], 0x002, "set 1 without set 0");
        fvf(
            &[pos, el(12, FLOAT2, T, 0), el(20, FLOAT3, T, 2)],
            0x102,
            "set 2 without set 1",
        );
        // item 5: 0 for no position, FLOAT4 POSITION 0, a position on another stream, sets 0 to
        // 8, and 64 FLOAT1 elements
        let on = |stream: u16, e: VertexElement| VertexElement { stream, ..e };
        for (d, why) in [
            (vec![], "no element"),
            (vec![el(0, FLOAT3, N, 0)], "normal alone"),
            (vec![el(0, D3DCOLOR, COLOR, 0)], "colour alone"),
            (from_fvf(XYZW), "FLOAT4 POSITION 0"),
            (from_fvf(XYZW | DIFFUSE), "FLOAT4 POSITION 0"),
            (vec![on(1, pos)], "position on stream 1"),
            (vec![on(15, pos)], "position on stream 15"),
            (from_fvf(0x0902), "sets 0 to 8"),
            (from_fvf(XYZ | tex(15)), "fifteen sets"),
            (
                (0..64)
                    .map(|i| el(4 * i, FLOAT1, (i / 16) as u8, (i % 16) as u8))
                    .collect(),
                "64 FLOAT1 elements",
            ),
            // another stream beside a position (WIN, run 18), and types outside the table
            (vec![pos, on(1, el(12, FLOAT3, N, 0))], "another stream"),
            (vec![pos, on(1, el(0, FLOAT3, N, 0))], "another stream"),
            (vec![el(0, FLOAT3, PT, 0)], "FLOAT3 POSITIONT 0"),
            (vec![el(0, FLOAT3, P, 1)], "POSITION 1 alone"),
            (vec![pos, el(12, FLOAT4, N, 0)], "a type outside the table"),
            (vec![pos, el(12, FLOAT2, PS, 0)], "a type outside the table"),
            (
                vec![pos, el(12, FLOAT4, COLOR, 0)],
                "a type outside the table",
            ),
            (
                vec![pos, el(12, UBYTE4, COLOR, 1)],
                "a type outside the table",
            ),
            (
                vec![pos, el(12, D3DCOLOR, T, 0)],
                "a type outside the table",
            ),
            (vec![pos, el(12, SHORT2, T, 0)], "a type outside the table"),
        ] {
            fvf(&d, 0, why);
        }
        // item 5: a (usage, usage index) outside the table counts as a texture set of its size in
        // dwords (WIN, run 18: COLOR 2, FOG 0, TANGENT 0)
        for (d, want, why) in [
            (vec![pos, el(12, D3DCOLOR, COLOR, 2)], 0x30102, "COLOR 2"),
            (from_fvf(0x2002), 0x30102, "FOG"),
            (
                vec![pos, el(12, FLOAT3, usage::TANGENT, 0)],
                0x10102,
                "TANGENT",
            ),
            (vec![pos, el(12, FLOAT1, PS, 1)], 0x30102, "PSIZE 1"),
            (vec![pos, el(12, FLOAT1, BW, 1)], 0x30102, "BLENDWEIGHT 1"),
            (
                vec![pos, el(12, FLOAT2, usage::BINORMAL, 0)],
                0x102,
                "BINORMAL",
            ),
            (vec![pos, el(12, FLOAT4, usage::DEPTH, 0)], 0x20102, "DEPTH"),
            (
                vec![pos, el(12, SHORT4, usage::TESSFACTOR, 0)],
                0x102,
                "SHORT4",
            ),
            // WIN, run 21: two of them are consecutive sets in array order, and one beside
            // TEXCOORD 0 gives 0
            (
                vec![
                    pos,
                    el(12, FLOAT1, usage::FOG, 0),
                    el(16, FLOAT3, usage::TANGENT, 0),
                ],
                0x70202,
                "FOG 0 then TANGENT 0",
            ),
            (
                vec![pos, el(12, D3DCOLOR, COLOR, 2), el(16, FLOAT2, T, 0)],
                0,
                "COLOR 2 beside TEXCOORD 0",
            ),
            (
                vec![
                    pos,
                    el(12, FLOAT3, usage::TANGENT, 0),
                    el(24, D3DCOLOR, COLOR, 2),
                ],
                0xd0202,
                "two outside the table",
            ),
            // WIN, run 23: after TEXCOORD 0 the next set
            (
                vec![pos, el(12, FLOAT2, T, 0), el(20, D3DCOLOR, COLOR, 2)],
                0xc0202,
                "TEXCOORD 0 then COLOR 2",
            ),
            (
                vec![pos, el(12, FLOAT2, T, 0), el(20, FLOAT1, usage::FOG, 0)],
                0xc0202,
                "TEXCOORD 0 then FOG 0",
            ),
            (
                vec![pos, el(12, FLOAT2, T, 0), el(20, FLOAT3, usage::TANGENT, 0)],
                0x40202,
                "TEXCOORD 0 then TANGENT 0",
            ),
            // NEEDS-SOURCE, retained: after a set of higher index, the set after the highest
            // (TEXCOORD 1 then FOG 0 take sets 1 and 2, which item 4 leaves out without a set 0)
            (
                vec![pos, el(12, FLOAT2, T, 1), el(20, FLOAT1, usage::FOG, 0)],
                0x002,
                "TEXCOORD 1 then FOG 0",
            ),
            (
                vec![
                    pos,
                    el(12, FLOAT2, T, 0),
                    el(20, FLOAT2, T, 2),
                    el(28, FLOAT1, usage::FOG, 0),
                ],
                0x102,
                "TEXCOORD 0 and 2 then FOG 0 (set 3, left out after the missing set 1)",
            ),
            // two elements on one set
            (
                vec![
                    pos,
                    el(12, FLOAT1, usage::FOG, 0),
                    el(16, FLOAT1, T, 1),
                    el(20, FLOAT1, T, 1),
                ],
                0,
                "TEXCOORD 1 twice",
            ),
            (
                vec![
                    pos,
                    el(12, FLOAT1, usage::FOG, 0),
                    el(16, FLOAT3, usage::TANGENT, 0),
                    el(28, D3DCOLOR, COLOR, 2),
                ],
                0x37_0302,
                "three outside the table",
            ),
            (
                vec![
                    pos,
                    el(12, FLOAT1, usage::FOG, 0),
                    el(16, FLOAT3, usage::TANGENT, 0),
                    el(28, D3DCOLOR, COLOR, 2),
                    el(32, FLOAT3, usage::BINORMAL, 0),
                ],
                0x77_0402,
                "four outside the table",
            ),
        ] {
            fvf(&d, want, why);
        }
        let nine: Vec<VertexElement> = std::iter::once(pos)
            .chain((0..9).map(|i| el(12 + 4 * i, FLOAT1, usage::TANGENT, i as u8)))
            .collect();
        fvf(&nine, 0, "nine sets");
        // item 6 (OWN): a method other than DEFAULT
        fvf(
            &[VertexElement { method: 1, ..pos }],
            0,
            "a method other than DEFAULT",
        );
        let crossuv = VertexElement {
            method: method::CROSSUV,
            ..el(12, FLOAT2, N, 0)
        };
        fvf(&[pos, crossuv], 0, "a method other than DEFAULT");
    }

    /// FV-5: what CreateVertexDeclaration reads and accepts: each refused case of items 1 and 3
    /// (E_FAIL) and each accepted case of item 2.
    #[test]
    fn fv5_elements_up_to_the_end() {
        use decltype::*;
        // reading past the array panics, so every case also shows where reading stops
        let parse = |elems: &[VertexElement]| parse_decl(|i| elems[i].to_bytes(), DECL_READ_MAX);
        let pos = el(0, FLOAT3, usage::POSITION, 0);
        let norm = el(12, FLOAT3, usage::NORMAL, 0);
        let end = VertexElement::END;
        assert_eq!(E_FAIL as u32, 0x8000_4005, "item 1's E_FAIL");
        assert_eq!(parse(&[end]), Ok(vec![]));
        assert_eq!(parse(&[pos, norm, end]), Ok(vec![pos, norm]));
        // nothing after the end is read, valid or not
        let bad = VertexElement { ty: 99, ..pos };
        assert_eq!(parse(&[pos, end, bad, norm, end]), Ok(vec![pos]));
        // item 2: 64 FLOAT1 elements at offsets 0 to 252, usages POSITION to NORMAL, indices 0
        // to 15
        let many: Vec<VertexElement> = (0..64)
            .map(|i| el(4 * i, FLOAT1, (i / 16) as u8, (i % 16) as u8))
            .collect();
        let with_end = |d: &[VertexElement]| [d, &[end]].concat();
        assert_eq!(parse(&with_end(&many)), Ok(many.clone()));
        // item 1: 65 elements before the end, and no end within 65 elements
        let mut sixty_five = many.clone();
        sixty_five.push(el(256, FLOAT1, usage::PSIZE, 0));
        assert_eq!(parse(&with_end(&sixty_five)), Err(E_FAIL));
        assert_eq!(parse(&sixty_five), Err(E_FAIL));
        // item 1: each refused element, first and after a position
        let refused = [
            VertexElement {
                ty: UNUSED + 1,
                ..norm
            },
            VertexElement { ty: 0x7f, ..norm },
            VertexElement { ty: 0xff, ..norm },
            VertexElement { ty: UNUSED, ..norm },
            VertexElement { offset: 2, ..norm },
            VertexElement { offset: 1, ..norm },
            VertexElement {
                offset: 0xffff,
                ..norm
            },
            VertexElement { stream: 16, ..norm },
            VertexElement {
                stream: 0xfe,
                ..norm
            },
            VertexElement {
                stream: 0x100,
                ..norm
            },
            VertexElement {
                stream: 0xffff,
                ..norm
            },
            el(12, FLOAT3, usage::TEXCOORD, 16),
            el(12, FLOAT3, usage::TEXCOORD, 255),
            VertexElement { method: 7, ..norm },
            VertexElement {
                method: 0xff,
                ..norm
            },
            el(12, FLOAT3, 14, 0),
            el(12, FLOAT3, 0xff, 0),
            VertexElement {
                method: method::CROSSUV,
                ..norm
            },
        ];
        for e in refused {
            assert_eq!(parse(&[e, end]), Err(E_FAIL), "{e:?}");
            assert_eq!(parse(&[pos, e, end]), Err(E_FAIL), "{e:?}");
        }
        // item 1: a (usage, usage index) pair listed twice
        assert_eq!(
            parse(&[pos, el(12, FLOAT3, usage::POSITION, 0), end]),
            Err(E_FAIL)
        );
        assert_eq!(
            parse(&[pos, VertexElement { stream: 1, ..pos }, end]),
            Err(E_FAIL)
        );
        // item 1: a stream 0xFF element that is not D3DDECL_END(), after a position and before a
        // NORMAL element and the end
        let ff_float3 = VertexElement { ty: FLOAT3, ..end };
        let ff_offset4 = VertexElement { offset: 4, ..end };
        for e in [
            ff_float3,
            ff_offset4,
            VertexElement { method: 1, ..end },
            VertexElement { usage: 1, ..end },
            VertexElement {
                usage_index: 1,
                ..end
            },
        ] {
            assert_eq!(parse(&[pos, e, norm, end]), Err(E_FAIL), "{e:?}");
        }
        // item 1 and item 3: every method other than DEFAULT, with the inputs Microsoft's
        // "D3DDECLMETHOD" page allows, and SAMPLE with DEFAULT, each after a position
        let with = |m: u8, e: VertexElement| VertexElement { method: m, ..e };
        for e in [
            with(1, el(0, UNUSED, usage::TEXCOORD, 0)),
            with(2, el(12, FLOAT3, usage::TANGENT, 0)),
            with(5, el(12, FLOAT2, usage::SAMPLE, 0)),
            with(6, el(0, UNUSED, usage::SAMPLE, 0)),
            with(method::CROSSUV, el(0, UNUSED, usage::NORMAL, 0)),
            el(12, FLOAT1, usage::SAMPLE, 0),
            // WIN, run 21: CROSSUV with the other types on NORMAL 0, on NORMAL 1 and on TANGENT 0
            with(method::CROSSUV, el(12, D3DCOLOR, usage::NORMAL, 0)),
            with(method::CROSSUV, el(12, FLOAT4, usage::NORMAL, 0)),
            with(method::CROSSUV, el(12, SHORT4, usage::NORMAL, 0)),
            with(method::CROSSUV, el(12, UBYTE4, usage::NORMAL, 0)),
            with(method::CROSSUV, el(12, FLOAT3, usage::NORMAL, 1)),
            with(method::CROSSUV, el(12, FLOAT3, usage::TANGENT, 0)),
            // NEEDS-SOURCE, retained: the other methods' types and usages
            with(method::CROSSUV, el(12, FLOAT2, usage::NORMAL, 0)),
            with(4, el(12, FLOAT3, usage::NORMAL, 0)),
            with(2, el(12, FLOAT2, usage::TEXCOORD, 0)),
        ] {
            assert_eq!(parse(&[pos, e, end]), Err(E_FAIL), "{e:?}");
        }
        // item 1: two refused fields at once, in one element or in two
        let unaligned = VertexElement { offset: 2, ..pos };
        let type18 = VertexElement {
            ty: UNUSED + 1,
            ..pos
        };
        for d in [
            vec![
                VertexElement {
                    stream: 16,
                    offset: 2,
                    ..pos
                },
                end,
            ],
            vec![
                VertexElement {
                    stream: 16,
                    ty: UNUSED,
                    ..pos
                },
                end,
            ],
            vec![type18, VertexElement { offset: 6, ..norm }, end],
            vec![unaligned, type18, end],
        ] {
            assert_eq!(parse(&d), Err(E_FAIL), "{d:?}");
        }
        let mut no_end = vec![pos; 66];
        no_end[0] = unaligned;
        assert_eq!(parse(&no_end), Err(E_FAIL));
        // item 2: accepted as they are
        let on = |stream: u16, e: VertexElement| VertexElement { stream, ..e };
        for d in [
            vec![
                VertexElement { offset: 12, ..pos },
                VertexElement { offset: 0, ..norm },
            ],
            vec![pos, VertexElement { offset: 16, ..norm }],
            vec![on(15, pos)],
            vec![on(1, pos)],
            vec![pos, el(12, FLOAT3, usage::POSITION, 1)],
            vec![pos, el(12, FLOAT3, usage::NORMAL, 1)],
            vec![el(0xfffc, FLOAT4, usage::POSITION, 0)],
            vec![pos, el(12, FLOAT1, usage::DEPTH, 0)],
        ] {
            assert_eq!(parse(&with_end(&d)), Ok(d.clone()), "{d:?}");
        }
        for ty in FLOAT1..UNUSED {
            let e = VertexElement { ty, ..pos };
            assert_eq!(parse(&[e, end]), Ok(vec![e]), "type {ty}");
        }
    }

    /// D8-3: the Direct3D 8 face refuses a repeated (usage, usage index) pair with
    /// D3DERR_INVALIDCALL, is not given FV-5's other refusals, and is still bounded as FV-5 bounds
    /// the elements.
    #[test]
    fn d8_3_converted_elements() {
        use decltype::*;
        let parse =
            |elems: &[VertexElement]| parse_converted_decl(|i| elems[i].to_bytes(), DECL_READ_MAX);
        let pos = el(0, FLOAT3, usage::POSITION, 0);
        let norm = el(12, FLOAT3, usage::NORMAL, 0);
        let color = el(0, D3DCOLOR, usage::COLOR, 0);
        let end = VertexElement::END;
        let with_end = |d: &[VertexElement]| [d, &[end]].concat();
        for d in [
            vec![pos, el(12, FLOAT3, usage::POSITION, 0)],
            vec![color, VertexElement { stream: 1, ..color }],
        ] {
            assert_eq!(parse(&with_end(&d)), Err(D3DERR_INVALIDCALL), "{d:?}");
        }
        for d in [
            vec![pos, el(12, FLOAT1, usage::SAMPLE, 0)],
            vec![
                pos,
                VertexElement {
                    method: method::CROSSUV,
                    ..norm
                },
            ],
        ] {
            assert_eq!(parse(&with_end(&d)), Ok(d.clone()), "{d:?}");
            assert_eq!(
                parse_decl(|i| with_end(&d)[i].to_bytes(), DECL_READ_MAX),
                Err(E_FAIL),
                "{d:?}"
            );
        }
        for e in [
            VertexElement { ty: UNUSED, ..norm },
            VertexElement { ty: 0xff, ..norm },
            VertexElement { offset: 2, ..norm },
            VertexElement { stream: 16, ..norm },
            VertexElement {
                stream: 0xffff,
                ..norm
            },
            VertexElement { method: 7, ..norm },
            el(12, FLOAT3, 14, 0),
            el(12, FLOAT3, usage::TEXCOORD, 16),
            VertexElement { offset: 4, ..end },
        ] {
            assert_eq!(parse(&[pos, e, end]), Err(D3DERR_INVALIDCALL), "{e:?}");
        }
        let many: Vec<_> = (0..64u8).map(|i| el(0, FLOAT3, i / 16, i % 16)).collect();
        assert_eq!(parse(&with_end(&many)), Ok(many.clone()));
        assert_eq!(
            parse(&with_end(
                &[many.as_slice(), &[el(0, FLOAT3, 4, 0)]].concat()
            )),
            Err(D3DERR_INVALIDCALL)
        );
        assert_eq!(parse(&[pos; 65]), Err(D3DERR_INVALIDCALL));
    }

    #[test]
    fn sdl2_fvf() {
        let fvf = d3dfvf::XYZ | d3dfvf::DIFFUSE | (1 << d3dfvf::TEXCOUNT_SHIFT);
        let d = from_fvf(fvf);
        assert_eq!(d.len(), 3);
        assert_eq!(
            (d[1].offset, d[1].ty, d[1].usage),
            (12, decltype::D3DCOLOR, usage::COLOR)
        );
        assert_eq!(
            (d[2].offset, d[2].ty, d[2].usage),
            (16, decltype::FLOAT2, usage::TEXCOORD)
        );
        assert_eq!(fvf_stride(fvf), 24);
        assert_eq!(to_fvf(&d), fvf);
    }

    #[test]
    fn fvf_variants() {
        let d = from_fvf(d3dfvf::XYZRHW | d3dfvf::SPECULAR | (2 << 8) | (1 << 18));
        assert_eq!(d[0].usage, usage::POSITIONT);
        assert_eq!((d[1].usage, d[1].usage_index), (usage::COLOR, 1));
        assert_eq!(d[3].ty, decltype::FLOAT3); // texcoord 1: size bits 1 = FLOAT3
        let d = from_fvf(0x8 | d3dfvf::LASTBETA_UBYTE4); // XYZB2, last beta indices
        assert_eq!(d[1].ty, decltype::FLOAT1);
        assert_eq!(d[2].usage, usage::BLENDINDICES);
        assert_eq!(from_fvf(0x400c), []);
    }

    #[test]
    fn layouts_feed_missing_inputs_from_the_zero_slot() {
        let d = from_fvf(d3dfvf::XYZ | d3dfvf::DIFFUSE);
        let ins = [
            (Semantic::new(usage::POSITION, 0), 0),
            (Semantic::new(usage::TEXCOORD, 0), 1),
        ];
        let (l, zero) = input_layout(&d, &ins).unwrap();
        assert!(zero);
        assert_eq!(l[0].format, 6);
        assert_eq!((l[1].slot, l[1].semantic), (ZERO_SLOT, "TEXCOORD"));
        let mut bad = d.clone();
        bad[0].ty = decltype::UNUSED;
        assert_eq!(input_layout(&bad, &ins), Err(decltype::UNUSED));
    }

    #[test]
    fn declarations_parse_to_end() {
        let elems = [
            VertexElement {
                stream: 0,
                offset: 0,
                ty: decltype::FLOAT3,
                method: 0,
                usage: 0,
                usage_index: 0,
            },
            VertexElement::END,
        ];
        let d = parse_decl(|i| elems[i].to_bytes(), 64).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(parse_decl(|_| elems[0].to_bytes(), 64), Err(E_FAIL));
    }

    #[test]
    fn primitive_counts_and_fans() {
        assert_eq!(vertex_count(4, 2), 6);
        assert_eq!(vertex_count(6, 2), 4);
        assert_eq!(vertex_count(3, 1), 2);
        let mut out = Vec::new();
        fan_to_list(|i| i + 10, 2, &mut out);
        assert_eq!(out, [11, 12, 10, 12, 13, 10]);
    }

    /// D3DCAPS9.DeclTypes with VMMATE_D3D9_CAPS advertises every type: each one has a
    /// layout format of its size, and the ones the shader converts are exactly the integer
    /// and packed types.
    #[test]
    fn every_decl_type_is_fetched() {
        use decltype::*;
        for ty in FLOAT1..UNUSED {
            let f = dxgi_format(ty).unwrap_or_else(|| panic!("type {ty} has no fetch"));
            assert!(type_size(ty) >= 4, "type {ty}");
            let converted = int_kind(ty).is_some() || packed_kind(ty).is_some();
            assert_eq!(
                converted,
                matches!(ty, UBYTE4 | SHORT2 | SHORT4 | UDEC3 | DEC3N),
                "type {ty}"
            );
            assert!(int_kind(ty).is_none() || packed_kind(ty).is_none());
            if packed_kind(ty).is_some() {
                assert_eq!((f, type_size(ty)), (42, 4));
            }
        }
        assert_eq!(dxgi_format(UNUSED), None);
    }

    #[test]
    fn packed_elements_need_caps_shaders_and_alignment() {
        use decltype::*;
        let e = |ty, offset| VertexElement {
            stream: 0,
            offset,
            ty,
            method: 0,
            usage: 0,
            usage_index: 0,
        };
        for ty in [UDEC3, DEC3N] {
            assert!(refused_packed(&e(ty, 12), false, false), "no caps");
            assert!(refused_packed(&e(ty, 12), true, true), "fixed function");
            assert!(refused_packed(&e(ty, 14), true, false), "unaligned");
            assert!(!refused_packed(&e(ty, 12), true, false));
            assert!(!refused_packed(&e(ty, 0), true, false));
        }
        for ty in [FLOAT3, UBYTE4, SHORT2, D3DCOLOR, FLOAT16_2] {
            for (caps, ff) in [(false, false), (true, true), (false, true)] {
                assert!(!refused_packed(&e(ty, 2), caps, ff));
            }
        }
    }

    #[test]
    fn integer_and_normalized_types_have_layout_formats() {
        use decltype::*;
        // Source's models: UBYTE4 bone indices, SHORT2/SHORT4 compressed data
        assert_eq!(dxgi_format(UBYTE4), Some(30));
        assert_eq!(dxgi_format(SHORT2), Some(38));
        assert_eq!(dxgi_format(SHORT4), Some(14));
        assert_eq!(dxgi_format(SHORT2N), Some(37));
        assert_eq!(dxgi_format(SHORT4N), Some(13));
        assert_eq!(dxgi_format(USHORT2N), Some(35));
        assert_eq!(dxgi_format(UDEC3), Some(42));
        assert_eq!(dxgi_format(DEC3N), Some(42));
        assert_eq!(packed_kind(UDEC3), Some(false));
        assert_eq!(packed_kind(DEC3N), Some(true));
        assert_eq!(packed_kind(UBYTE4), None);
        assert_eq!(int_kind(UDEC3), None);
        assert_eq!(int_kind(UBYTE4), Some(false));
        assert_eq!(int_kind(SHORT2), Some(true));
        assert_eq!(int_kind(SHORT4), Some(true));
        assert_eq!(int_kind(SHORT4N), None);
        assert_eq!(int_kind(FLOAT3), None);
    }
}

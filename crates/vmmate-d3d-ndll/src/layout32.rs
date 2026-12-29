//! i686 argument layouts (A' items 7 and 10; B6): what an i386 caller pushes and points at, decoded
//! from bytes the call copied in. Every struct here is the 32-bit Windows layout (4-byte pointers,
//! 8-byte u64 alignment as MSVC and mingw lay it out), sized by an assert, so a decoder can never
//! read past what validate copied. Decoders are pure: they take byte arrays and never touch guest
//! memory, so they fuzz and test on any host.

/// One 4-byte stack slot.
pub const SLOT: u32 = 4;

/// Reads little-endian word `i` of `b` (0 past the end: a short copy is a validate bug, never UB).
#[inline]
pub fn word(b: &[u8], i: usize) -> u32 {
    match b.get(i * 4..i * 4 + 4) {
        Some(w) => u32::from_le_bytes([w[0], w[1], w[2], w[3]]),
        None => 0,
    }
}

#[inline]
pub fn f32_at(b: &[u8], i: usize) -> f32 {
    f32::from_bits(word(b, i))
}

/// D3D11_VIEWPORT: TopLeftX, TopLeftY, Width, Height, MinDepth, MaxDepth.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Viewport {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub min_depth: f32,
    pub max_depth: f32,
}
impl Viewport {
    pub const SIZE: u32 = 24;
    pub fn decode(b: &[u8]) -> Viewport {
        Viewport {
            x: f32_at(b, 0),
            y: f32_at(b, 1),
            w: f32_at(b, 2),
            h: f32_at(b, 3),
            min_depth: f32_at(b, 4),
            max_depth: f32_at(b, 5),
        }
    }
}

/// RECT (D3D11_RECT): left, top, right, bottom, as i32.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
impl Rect {
    pub const SIZE: u32 = 16;
    pub fn decode(b: &[u8]) -> Rect {
        Rect {
            left: word(b, 0) as i32,
            top: word(b, 1) as i32,
            right: word(b, 2) as i32,
            bottom: word(b, 3) as i32,
        }
    }
}

/// D3D11_BOX: left, top, front, right, bottom, back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Box3 {
    pub left: u32,
    pub top: u32,
    pub front: u32,
    pub right: u32,
    pub bottom: u32,
    pub back: u32,
}
impl Box3 {
    pub const SIZE: u32 = 24;
    pub fn decode(b: &[u8]) -> Box3 {
        Box3 {
            left: word(b, 0),
            top: word(b, 1),
            front: word(b, 2),
            right: word(b, 3),
            bottom: word(b, 4),
            back: word(b, 5),
        }
    }
}

/// D3D11_MAPPED_SUBRESOURCE as an i686 caller sees it: a 32-bit pData, RowPitch, DepthPitch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mapped {
    pub data: u32,
    pub row_pitch: u32,
    pub depth_pitch: u32,
}
impl Mapped {
    pub const SIZE: u32 = 12;
    pub fn encode(&self) -> [u8; 12] {
        let mut o = [0u8; 12];
        o[0..4].copy_from_slice(&self.data.to_le_bytes());
        o[4..8].copy_from_slice(&self.row_pitch.to_le_bytes());
        o[8..12].copy_from_slice(&self.depth_pitch.to_le_bytes());
        o
    }
}

/// D3D11_TILED_RESOURCE_COORDINATE: X, Y, Z, Subresource.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileCoord {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub subresource: u32,
}
impl TileCoord {
    pub const SIZE: u32 = 16;
    pub fn decode(b: &[u8]) -> TileCoord {
        TileCoord {
            x: word(b, 0),
            y: word(b, 1),
            z: word(b, 2),
            subresource: word(b, 3),
        }
    }
}

/// D3D11_TILE_REGION_SIZE: NumTiles, bUseBox (BOOL), Width, Height (u16), Depth (u16).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TileRegion {
    pub tiles: u32,
    pub use_box: bool,
    pub width: u32,
    pub height: u16,
    pub depth: u16,
}
impl TileRegion {
    pub const SIZE: u32 = 16;
    pub fn decode(b: &[u8]) -> TileRegion {
        let hd = word(b, 3);
        TileRegion {
            tiles: word(b, 0),
            use_box: word(b, 1) != 0,
            width: word(b, 2),
            height: hd as u16,
            depth: (hd >> 16) as u16,
        }
    }
}

/// Four f32 by pointer (ClearRenderTargetView's colour, OMSetBlendState's factor, ClearView, the
/// float UAV clear).
pub fn f32x4(b: &[u8]) -> [f32; 4] {
    [f32_at(b, 0), f32_at(b, 1), f32_at(b, 2), f32_at(b, 3)]
}

/// Four u32 by pointer (ClearUnorderedAccessViewUint).
pub fn u32x4(b: &[u8]) -> [u32; 4] {
    [word(b, 0), word(b, 1), word(b, 2), word(b, 3)]
}

/// Bytes `n` elements of `size` take (None: the product does not fit the 32-bit space, which a
/// 32-bit caller cannot have passed).
#[inline]
pub fn array_bytes(n: u32, size: u32) -> Option<u32> {
    n.checked_mul(size)
}

/// The end of a guest range `addr..addr + len` inside the 32-bit space (None: it wraps).
#[inline]
pub fn range_end(addr: u32, len: u32) -> Option<u32> {
    addr.checked_add(len)
}

/// GetData's result sizes on i686 (D3D11_QUERY_DATA_*; the u64 members are 8-aligned).
pub mod query_size {
    /// EVENT, OCCLUSION_PREDICATE, SO_OVERFLOW_PREDICATE*: BOOL.
    pub const BOOL: u32 = 4;
    /// OCCLUSION, TIMESTAMP: u64.
    pub const U64: u32 = 8;
    /// TIMESTAMP_DISJOINT: u64 Frequency, BOOL Disjoint, padded to 16.
    pub const TIMESTAMP_DISJOINT: u32 = 16;
    /// PIPELINE_STATISTICS: 11 u64.
    pub const PIPELINE_STATISTICS: u32 = 88;
    /// SO_STATISTICS*: 2 u64.
    pub const SO_STATISTICS: u32 = 16;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn sizes_are_the_i686_ones() {
        assert_eq!(Viewport::SIZE, 6 * SLOT);
        assert_eq!(Rect::SIZE, 4 * SLOT);
        assert_eq!(Box3::SIZE, 6 * SLOT);
        assert_eq!(Mapped::SIZE, 3 * SLOT);
        assert_eq!(TileCoord::SIZE, 4 * SLOT);
        assert_eq!(TileRegion::SIZE, 4 * SLOT);
        assert_eq!(Mapped::default().encode().len() as u32, Mapped::SIZE);
    }

    #[test]
    fn decoders_read_fields_in_declaration_order() {
        let v = Viewport::decode(&le(&[1.0f32, 2.0, 3.0, 4.0, 0.25, 0.75].map(f32::to_bits)));
        assert_eq!(
            (v.x, v.y, v.w, v.h, v.min_depth, v.max_depth),
            (1.0, 2.0, 3.0, 4.0, 0.25, 0.75)
        );
        let r = Rect::decode(&le(&[-1i32 as u32, 2, 30, 40]));
        assert_eq!((r.left, r.top, r.right, r.bottom), (-1, 2, 30, 40));
        let b = Box3::decode(&le(&[1, 2, 3, 4, 5, 6]));
        assert_eq!(
            (b.left, b.top, b.front, b.right, b.bottom, b.back),
            (1, 2, 3, 4, 5, 6)
        );
        let t = TileRegion::decode(&le(&[7, 1, 8, 0x0002_0009]));
        assert_eq!(
            (t.tiles, t.use_box, t.width, t.height, t.depth),
            (7, true, 8, 9, 2)
        );
        let m = Mapped {
            data: 0x1000,
            row_pitch: 256,
            depth_pitch: 4096,
        }
        .encode();
        assert_eq!(m, le(&[0x1000, 256, 4096])[..]);
    }

    #[test]
    fn short_input_reads_zero_never_past_the_end() {
        assert_eq!(word(&[1, 2, 3], 0), 0);
        assert_eq!(
            Box3::decode(&le(&[1, 2])),
            Box3 {
                left: 1,
                top: 2,
                ..Box3::default()
            }
        );
    }

    #[test]
    fn sizes_and_ranges_never_wrap() {
        assert_eq!(array_bytes(u32::MAX / 4 + 1, 4), None);
        assert_eq!(array_bytes(3, Viewport::SIZE), Some(72));
        assert_eq!(range_end(u32::MAX - 3, 4), None);
        assert_eq!(range_end(u32::MAX - 4, 4), Some(u32::MAX));
    }
}

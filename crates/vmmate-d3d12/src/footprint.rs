//! `ID3D12Device::GetCopyableFootprints`: where each subresource of a texture lives when it is
//! placed in a buffer (upload and readback heaps), with D3D12's alignments: rows at 256 bytes
//! (`D3D12_TEXTURE_DATA_PITCH_ALIGNMENT`), subresources at 512 (`..._PLACEMENT_ALIGNMENT`).

pub const PITCH_ALIGN: u64 = 256;
pub const PLACEMENT_ALIGN: u64 = 512;

/// A format's block shape: `w` x `h` texels per block of `bytes` (1 x 1 for plain formats).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub w: u32,
    pub h: u32,
    pub bytes: u32,
}

/// What a texture's description contributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TexShape {
    pub width: u64,
    pub height: u32,
    /// Depth for 3D textures, array size otherwise.
    pub depth_or_array: u32,
    pub mips: u32,
    pub is_3d: bool,
    pub block: Block,
}

/// One subresource's placed footprint (D3D12_PLACED_SUBRESOURCE_FOOTPRINT + rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Footprint {
    pub offset: u64,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub row_pitch: u32,
    pub rows: u32,
    pub row_bytes: u64,
}

/// D3D12's largest texture: 16384 texels wide or high (2048 deep for 3D), 2048 array slices,
/// 15 mips (`D3D12_REQ_*`). Descriptions beyond these are refused.
pub const MAX_DIM: u64 = 16384;
pub const MAX_DEPTH_OR_ARRAY: u32 = 2048;
pub const MAX_MIPS: u32 = 15;

fn align(v: u64, a: u64) -> Option<u64> {
    v.div_ceil(a).checked_mul(a)
}

impl TexShape {
    pub fn subresources(&self) -> u32 {
        self.mips.max(1).saturating_mul(if self.is_3d {
            1
        } else {
            self.depth_or_array.max(1)
        })
    }

    /// Within D3D12's limits, with a sane block shape.
    pub fn valid(&self) -> bool {
        let b = self.block;
        (1..=MAX_DIM).contains(&self.width)
            && (1..=MAX_DIM as u32).contains(&self.height)
            && (1..=MAX_DEPTH_OR_ARRAY).contains(&self.depth_or_array)
            && (1..=MAX_MIPS).contains(&self.mips)
            && (1..=16).contains(&b.w)
            && (1..=16).contains(&b.h)
            && (1..=16).contains(&b.bytes)
    }

    /// Footprints of `count` subresources from `first`, placed from `base`; and the total
    /// bytes they span (D3D12's: from the first offset to the last subresource's last byte).
    /// None when the range is out of bounds, the description is invalid, or the sizes overflow.
    pub fn footprints(&self, first: u32, count: u32, base: u64) -> Option<(Vec<Footprint>, u64)> {
        if !self.valid() || first.checked_add(count)? > self.subresources() {
            return None;
        }
        let mips = self.mips;
        let b = self.block;
        let mut out = Vec::with_capacity(count as usize);
        let mut off = base;
        let mut end = base;
        for s in first..first + count {
            let mip = s % mips; // < 15
            let w = (self.width >> mip).max(1);
            let h = (self.height >> mip).max(1);
            let d = if self.is_3d {
                (self.depth_or_array >> mip).max(1)
            } else {
                1
            };
            // block-compressed footprints are whole blocks
            let wb = w.div_ceil(u64::from(b.w));
            let rows = h.div_ceil(b.h);
            let row_bytes = wb.checked_mul(u64::from(b.bytes))?;
            let pitch = align(row_bytes, PITCH_ALIGN)?;
            off = align(off, PLACEMENT_ALIGN)?;
            let slab = pitch.checked_mul(u64::from(rows) * u64::from(d))?;
            let size = slab - pitch + row_bytes;
            out.push(Footprint {
                offset: off,
                width: u32::try_from(wb * u64::from(b.w)).ok()?,
                height: rows * b.h,
                depth: d,
                row_pitch: u32::try_from(pitch).ok()?,
                rows,
                row_bytes,
            });
            end = off.checked_add(size)?;
            off = off.checked_add(slab)?;
        }
        Some((out, end - base))
    }
}

/// The bytes a copy of the texel box `[x0, y0, z0, x1, y1, z1)` touches in a placed footprint at
/// `offset` with `row_pitch` and `rows_high` texel rows per slice, for a texture of block shape
/// `b` (the texture's format, which is what the copy reads or writes, whatever the footprint
/// says): `(start, span)`, both in bytes from the buffer's start. None for an empty or
/// inverted box, a box outside the footprint's `extent` (width, height, depth), or overflow.
pub fn placed_span(
    offset: u64,
    row_pitch: u32,
    extent: [u32; 3],
    b: Block,
    bx: [u32; 6],
) -> Option<(u64, u64)> {
    let [x0, y0, z0, x1, y1, z1] = bx;
    if x1 <= x0 || y1 <= y0 || z1 <= z0 || x1 > extent[0] || y1 > extent[1] || z1 > extent[2] {
        return None;
    }
    if b.w == 0 || b.h == 0 || b.bytes == 0 {
        return None;
    }
    let pitch = u64::from(row_pitch);
    let rows_per_slice = u64::from(extent[1].div_ceil(b.h));
    let slice = rows_per_slice.checked_mul(pitch)?;
    let row_bytes = u64::from((x1 - x0).div_ceil(b.w)).checked_mul(u64::from(b.bytes))?;
    if row_bytes > pitch {
        return None; // rows would overlap: the pitch is too small for the texture's format
    }
    let start = offset
        .checked_add(u64::from(z0).checked_mul(slice)?)?
        .checked_add(u64::from(y0 / b.h).checked_mul(pitch)?)?
        .checked_add(u64::from(x0 / b.w).checked_mul(u64::from(b.bytes))?)?;
    let last_rows = u64::from((y1 - y0).div_ceil(b.h));
    let span = u64::from(z1 - z0 - 1)
        .checked_mul(slice)?
        .checked_add((last_rows - 1).checked_mul(pitch)?)?
        .checked_add(row_bytes)?;
    start.checked_add(span)?;
    Some((start, span))
}

/// The mip level of subresource `sub` of a texture with `mips` levels and `array` slices (one
/// plane), or None past its last subresource.
pub fn sub_mip(sub: u32, mips: u32, array: u32) -> Option<u32> {
    let mips = mips.max(1);
    (u64::from(sub) < u64::from(mips) * u64::from(array.max(1))).then_some(sub % mips)
}

/// The extent (width, height, depth) of mip `level` of a texture of `width` x `height` x `depth`
/// (`depth` 1 unless 3D), in texels, block-compressed levels rounded up to whole blocks of `b`.
pub fn mip_extent(width: u64, height: u32, depth: u32, level: u32, b: Block) -> [u32; 3] {
    let level = level.min(31);
    let w = u32::try_from((width >> level).max(1)).unwrap_or(u32::MAX);
    let h = (height >> level).max(1);
    [
        w.checked_next_multiple_of(b.w.max(1)).unwrap_or(u32::MAX),
        h.checked_next_multiple_of(b.h.max(1)).unwrap_or(u32::MAX),
        (depth >> level).max(1),
    ]
}

/// A texture-to-texture copy of the source box `bx` (`[x0, y0, z0, x1, y1, z1)`) is not empty,
/// lies inside the source subresource's `src` extent, and placed at `at` inside the
/// destination's `dst` extent.
pub fn copy_fits(bx: [u32; 6], src: [u32; 3], at: [u32; 3], dst: [u32; 3]) -> bool {
    let [x0, y0, z0, x1, y1, z1] = bx;
    if x1 <= x0 || y1 <= y0 || z1 <= z0 || x1 > src[0] || y1 > src[1] || z1 > src[2] {
        return false;
    }
    [
        (at[0], x1 - x0, dst[0]),
        (at[1], y1 - y0, dst[1]),
        (at[2], z1 - z0, dst[2]),
    ]
    .iter()
    .all(|&(a, n, lim)| a.checked_add(n).is_some_and(|e| e <= lim))
}

/// The constant window (first constant, number of constants; 16-byte units) a root constant
/// buffer view at byte `off` of a buffer of `len` bytes binds: at most D3D12's 4,096 constants
/// (64 KiB), never past the buffer's end. None for an offset that is not a whole constant or
/// fewer than 16 bytes left.
pub fn root_cbv_window(off: u64, len: u64) -> Option<(u32, u32)> {
    if !off.is_multiple_of(16) || off >= len {
        return None;
    }
    let n = ((len - off) / 16).min(4096);
    (n > 0).then(|| u32::try_from(off / 16).ok().map(|f| (f, n as u32)))?
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGBA8: Block = Block {
        w: 1,
        h: 1,
        bytes: 4,
    };

    #[test]
    fn hello_texture() {
        // HelloTexture: 256x256 R8G8B8A8, one mip
        let t = TexShape {
            width: 256,
            height: 256,
            depth_or_array: 1,
            mips: 1,
            is_3d: false,
            block: RGBA8,
        };
        let (f, total) = t.footprints(0, 1, 0).unwrap();
        assert_eq!(f[0].row_pitch, 1024);
        assert_eq!(f[0].rows, 256);
        assert_eq!(total, 1024 * 256);
    }

    #[test]
    fn mips_and_bc() {
        let t = TexShape {
            width: 100,
            height: 30,
            depth_or_array: 2,
            mips: 2,
            is_3d: false,
            block: RGBA8,
        };
        assert_eq!(t.subresources(), 4);
        let (f, total) = t.footprints(0, 4, 0).unwrap();
        assert_eq!(f[0].row_pitch, 512);
        assert_eq!(f[1].offset, align(512 * 30, 512).unwrap());
        assert_eq!((f[1].width, f[1].height), (50, 15));
        assert_eq!(f[2].width, 100); // slice 1, mip 0
        assert_eq!(total, f[3].offset + 256 * 14 + 200);
        assert!(t.footprints(3, 2, 0).is_none());
        // BC1 13x5: 4x2 blocks of 8 bytes
        let bc = TexShape {
            width: 13,
            height: 5,
            depth_or_array: 1,
            mips: 1,
            is_3d: false,
            block: Block {
                w: 4,
                h: 4,
                bytes: 8,
            },
        };
        let (f, total) = bc.footprints(0, 1, 0).unwrap();
        assert_eq!(
            (f[0].width, f[0].height, f[0].rows, f[0].row_bytes),
            (16, 8, 2, 32)
        );
        assert_eq!(total, 256 + 32);
        // 3D: depth slices are rows * pitch apart
        let v = TexShape {
            width: 4,
            height: 4,
            depth_or_array: 4,
            mips: 1,
            is_3d: true,
            block: RGBA8,
        };
        assert_eq!(v.footprints(0, 1, 0).unwrap().1, 256 * 15 + 16);
    }

    #[test]
    fn limits_and_overflow_refused() {
        let ok = TexShape {
            width: 256,
            height: 256,
            depth_or_array: 1,
            mips: 1,
            is_3d: false,
            block: RGBA8,
        };
        for bad in [
            TexShape {
                width: 1 << 40,
                ..ok
            },
            TexShape { width: 0, ..ok },
            TexShape {
                height: 1 << 20,
                ..ok
            },
            TexShape { mips: 64, ..ok },
            TexShape { mips: 200, ..ok },
            TexShape {
                depth_or_array: 1 << 20,
                ..ok
            },
            TexShape {
                block: Block {
                    w: 0,
                    h: 1,
                    bytes: 4,
                },
                ..ok
            },
        ] {
            assert!(bad.footprints(0, 1, 0).is_none(), "{bad:?}");
        }
        assert!(
            ok.footprints(0, 1, u64::MAX - 10).is_none(),
            "base offset overflow"
        );
        assert!(ok.footprints(0, u32::MAX, 0).is_none());
        // the largest valid texture still computes
        let big = TexShape {
            width: MAX_DIM,
            height: MAX_DIM as u32,
            depth_or_array: MAX_DEPTH_OR_ARRAY,
            mips: MAX_MIPS,
            is_3d: false,
            block: Block {
                w: 1,
                h: 1,
                bytes: 16,
            },
        };
        assert!(big.footprints(0, big.subresources(), 0).is_some());
    }

    #[test]
    fn placed_span_uses_the_texture_block_and_checks() {
        // 4x4 RGBA32F (16 bytes per texel) from a footprint with a 256-byte pitch
        let f32x4 = Block {
            w: 1,
            h: 1,
            bytes: 16,
        };
        assert_eq!(
            placed_span(512, 256, [4, 4, 1], f32x4, [0, 0, 0, 4, 4, 1]),
            Some((512, 3 * 256 + 64))
        );
        // R8 sizing would have said 4 bytes per row; the texture's format says 64
        assert_eq!(
            placed_span(0, 256, [4, 4, 1], RGBA8, [0, 0, 0, 4, 4, 1]),
            Some((0, 3 * 256 + 16))
        );
        // a pitch smaller than a row of the texture's format is refused
        assert!(placed_span(0, 32, [4, 4, 1], f32x4, [0, 0, 0, 4, 4, 1]).is_none());
        // boxes outside the footprint, empty or inverted
        assert!(placed_span(0, 256, [4, 4, 1], RGBA8, [0, 0, 0, 5, 4, 1]).is_none());
        assert!(placed_span(0, 256, [4, 4, 1], RGBA8, [2, 0, 0, 2, 4, 1]).is_none());
        assert!(placed_span(0, 256, [4, 4, 1], RGBA8, [3, 0, 0, 1, 4, 1]).is_none());
        // offsets and slices that overflow
        assert!(placed_span(u64::MAX - 8, 256, [4, 4, 1], RGBA8, [0, 0, 0, 4, 4, 1]).is_none());
        assert!(
            placed_span(
                0,
                u32::MAX,
                [4, u32::MAX, u32::MAX],
                RGBA8,
                [0, 0, u32::MAX - 1, 4, 4, u32::MAX]
            )
            .is_none()
        );
        // 3D: the second slice starts rows_per_slice * pitch in
        assert_eq!(
            placed_span(0, 256, [4, 4, 2], RGBA8, [0, 0, 1, 4, 4, 2]),
            Some((1024, 3 * 256 + 16))
        );
    }

    #[test]
    fn subresources_and_mip_extents() {
        assert_eq!(sub_mip(0, 3, 2), Some(0));
        assert_eq!(sub_mip(4, 3, 2), Some(1));
        assert_eq!(sub_mip(6, 3, 2), None);
        assert_eq!(sub_mip(u32::MAX, u32::MAX, u32::MAX), Some(0));
        assert_eq!(mip_extent(256, 64, 1, 2, RGBA8), [64, 16, 1]);
        assert_eq!(mip_extent(256, 64, 8, 9, RGBA8), [1, 1, 1]);
        let bc = Block {
            w: 4,
            h: 4,
            bytes: 8,
        };
        assert_eq!(mip_extent(256, 64, 1, 5, bc), [8, 4, 1]);
        assert_eq!(mip_extent(u64::MAX, 1, 1, 0, RGBA8)[0], u32::MAX);
    }

    #[test]
    fn copies_stay_inside_both_subresources() {
        let ext = [64, 32, 1];
        assert!(copy_fits([0, 0, 0, 64, 32, 1], ext, [0, 0, 0], ext));
        assert!(copy_fits([8, 8, 0, 16, 16, 1], ext, [48, 16, 0], ext));
        // empty, inverted, past the source, past the destination, wrapping
        assert!(!copy_fits([8, 8, 0, 8, 16, 1], ext, [0, 0, 0], ext));
        assert!(!copy_fits([0, 0, 1, 4, 4, 0], ext, [0, 0, 0], ext));
        assert!(!copy_fits([0, 0, 0, 65, 4, 1], ext, [0, 0, 0], ext));
        assert!(!copy_fits([0, 0, 0, 4, 4, 2], ext, [0, 0, 0], ext));
        assert!(!copy_fits([0, 0, 0, 4, 4, 1], ext, [61, 0, 0], ext));
        assert!(!copy_fits([0, 0, 0, 4, 4, 1], ext, [0, 0, 1], ext));
        assert!(!copy_fits([0, 0, 0, 4, 4, 1], ext, [u32::MAX, 0, 0], ext));
    }

    #[test]
    fn root_cbv_windows_end_inside_the_buffer() {
        assert_eq!(root_cbv_window(0, 256), Some((0, 16)));
        assert_eq!(root_cbv_window(256, 256 + 48), Some((16, 3)));
        assert_eq!(root_cbv_window(0, 1 << 20), Some((0, 4096)));
        assert_eq!(root_cbv_window(256, 256 + 8), None);
        assert_eq!(root_cbv_window(8, 1024), None);
        assert_eq!(root_cbv_window(1024, 1024), None);
        assert_eq!(root_cbv_window(u64::MAX - 15, u64::MAX), None);
    }
}

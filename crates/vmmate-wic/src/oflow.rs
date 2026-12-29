// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Overflow guard for files ours refuses and would otherwise hand to Wine's decoder.
//!
//! Wine's windowscodecs sizes a frame in 32-bit integers: it `malloc`s `bytesperrow * height` as a
//! `UINT` and then indexes the copy with a signed `INT` (`srcstride * row`, wincodecs_common.h:138).
//! Either overflows on a crafted header while the copy still walks the true width x height, reading
//! and writing far past the allocation. Reproduced on Wine 9.0 for BMP (RLE8 `BmpFrameDecode_ReadRLE8`
//! bmpdecode.c:568, and uncompressed `BmpFrameDecode_CopyPixels` :338), for ICO, and for DDS.
//!
//! THE RULE, in one place (`frame_too_big`) and applied to every BMP, every ICO entry and every
//! DDS before it reaches Wine's decoder: refuse the file when, computed in saturating `u64`,
//!   - `width * bits_per_pixel >= 2**31` (the per-row bit count Wine forms before the /32 or /8), or
//!   - `bytes_per_row * height >= 2**31` (the frame bytes Wine allocates and then signed-indexes), or
//!   - (DDS only) Wine derives a block size of 0 or one inconsistent with the format: a FOURCC
//!     (block-compressed) format that also sets a DDPF_RGB/ALPHA/LUMINANCE flag makes Wine take
//!     `bytes_per_block = rgbBitCount / 8` (ddsformat.c:594-595), 0 or wrong, and read past the frame, or
//!   - (DDS only) the mip count is above 32, or the frame count Wine forms in a `UINT` (mips or the
//!     volume's depth chain, times arraySize, times 6 for a cube map; ddsformat.c:490-511), computed in
//!     `u64`, is `>= 2**31`: a wrapped count of 0 makes GetFrame divide by zero (:521-523). Frames, not
//!     bytes, so an ordinary volume, array or cube map passes.
//!
//! The bound is `2**31`, below Wine's `UINT` wrap (`2**32`), because the signed copy index faults
//! first (reviewer's rley.bmp: a 3 GiB frame, no `UINT` wrap, a fault at row 32769). Wine cannot
//! correctly decode a frame that large, so refusing 2-4 GiB images costs no real file, and a frame
//! within the bound is forwarded and still decodes. The guard is on by default, no switch: a crash
//! fix, not a format feature. The guard is a conservative bound, not a model of Wine's every line;
//! the lasting fix for the whole class is our own decoders (VMMATE_WIC2), and a Wine decoder bug
//! outside this rule is a fuzz finding (class crash-oracle), not a gap in this guard.

use crate::codec::{Kind, le16, le32};

/// The conservative frame-size bound: `2**31`, below Wine's `UINT` wrap, because Wine indexes the
/// copy with a signed `INT`, so a 2 GiB frame already faults (wincodecs_common.h:138).
const LIMIT: u64 = 1 << 31;

/// Whether a `w` x `h` frame at `bpp` bits per pixel exceeds `LIMIT`: the per-row bit count Wine
/// forms as `width * bpp` (before its /32 or /8), the DWORD-aligned row bytes, or `row * height`.
/// Every product saturates, so a dimension that would overflow `u64` lands far above `LIMIT`, which
/// is the answer we want (refuse).
fn frame_too_big(w: u64, h: u64, bpp: u64) -> bool {
    let bits = w.saturating_mul(bpp);
    let row = bits.div_ceil(32).saturating_mul(4);
    bits >= LIMIT || row >= LIMIT || row.saturating_mul(h) >= LIMIT
}

/// The DIB (BITMAPCOREHEADER, BITMAPINFOHEADER, V4 or V5) at `dib[0..]`: Wine's frame-size `UINT`
/// for it wraps. `ico`: an ICO/CUR packed DIB, whose stored height counts the AND mask and whose
/// frame is 32bpp (Wine's icoframe halves the height and outputs BGRA), so the row stride is
/// width*4 whatever the stored bit count.
fn dib_overflows(dib: &[u8], ico: bool) -> bool {
    let Some(size) = le32(dib, 0) else {
        return false; // too short to form a frame: Wine fails it before allocating
    };
    // Wine's BmpDecoder_ReadHeaders fails any other header size with E_FAIL (no frame), as it does for
    // an ICO entry's DIB (ReadIcoDib's Initialize)
    if ![12, 40, 64, 108, 124].contains(&size) {
        return false;
    }
    let (w, h_raw, bpp) = if size == 12 {
        // BITMAPCOREHEADER: 16-bit width/height, always bottom-up
        let (Some(w), Some(h), Some(b)) = (le16(dib, 4), le16(dib, 6), le16(dib, 10)) else {
            return false;
        };
        (u64::from(w), u64::from(h), u64::from(b))
    } else {
        let (Some(w), Some(h), Some(b)) = (le32(dib, 4), le32(dib, 8), le16(dib, 14)) else {
            return false;
        };
        // bV5Width is signed but Wine uses it as UINT in the size; bV5Height is abs()'d
        (
            u64::from(w),
            u64::from((h as i32).unsigned_abs()),
            u64::from(b),
        )
    };
    let height = if ico { h_raw / 2 } else { h_raw };
    let compression = if size == 12 {
        0
    } else {
        le32(dib, 16).unwrap_or(0)
    };
    // Wine lays the frame out at the stored bpp for an uncompressed DIB (bmpdecode.c:386-387) and
    // at 32bpp BGRA for RLE (:509-510/:633-634) and for every ICO frame (icoframe re-emits BGRA
    // whatever the stored depth). frame_too_big applies the one rule to each.
    // a compression Wine reads with BmpFrameDecode_ReadUnsupported (any but BI_RGB, RLE8, RLE4 and
    // BI_BITFIELDS, or Huffman 1D in a BITMAPCOREHEADER2): its CopyPixels fails before any copy, and an
    // ICO frame's undefined pixel format fails ReadIcoDib's conversion before its copy, so no frame size
    // reaches a copy (wic seed 7 case 389: compression 443251276, Wine creates the decoder)
    if size != 12 && (compression > 3 || (size == 64 && compression == 3)) {
        return false;
    }
    let is_rle = compression == 1 || compression == 2;
    frame_too_big(w, height, if is_rle { 32 } else { bpp }) || (ico && frame_too_big(w, height, 32))
}

/// A PNG whose IHDR width x height x 4 wraps the `UINT` Wine's ICO frame `malloc`s (icoformat.c:250
/// / :415 `malloc(width * height * 4)`). The IHDR follows the 8-byte signature and a 4-byte length
/// and "IHDR"; width and height are big-endian u32.
fn png_overflows(png: &[u8]) -> bool {
    let be = |at: usize| -> Option<u64> {
        png.get(at..at + 4)
            .map(|b| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
    };
    let (Some(w), Some(h)) = (be(16), be(20)) else {
        return false;
    };
    frame_too_big(w, h, 32)
}

/// A BMP file (BITMAPFILEHEADER then DIB) whose frame size wraps Wine's `UINT`.
pub fn bmp_file_overflows(bytes: &[u8]) -> bool {
    bytes.starts_with(b"BM") && dib_overflows(bytes.get(14..).unwrap_or(&[]), false)
}

/// Whether an ICO/CUR entry's embedded image, given by its first bytes (a packed DIB or a PNG),
/// makes Wine's 32bpp frame wrap.
fn ico_image_overflows(img: &[u8]) -> bool {
    if img.starts_with(&[0x89, b'P', b'N', b'G']) {
        png_overflows(img)
    } else {
        dib_overflows(img, true)
    }
}

/// Whether ICO/CUR entry `index`'s embedded image (a packed DIB, or a PNG) makes Wine's 32bpp
/// frame `malloc(width * height * 4)` wrap (icoformat.c:250 / :415). Checked per frame, at the
/// point ours forwards a frame it did not decode to Wine's `GetFrame` (under VMMATE_WIC2).
pub fn ico_frame_overflows(bytes: &[u8], index: usize) -> bool {
    let e = 6 + index * 16;
    let Some(off) = le32(bytes, e + 12).map(|o| o as usize) else {
        return false;
    };
    ico_image_overflows(bytes.get(off..).unwrap_or(&[]))
}

/// Whether any ICO/CUR entry would wrap Wine's frame `UINT`. Checked at the factory, before a file
/// is handed to Wine's ICO decoder in the default configuration (ours does not decode ICO with the
/// switch off, but its factory still routes the file, so it refuses an overflowing one here).
fn ico_overflows(bytes: &[u8]) -> bool {
    ico_entries_overflow(bytes, &mut |off, len| Some(slice_at(bytes, off, len))) == Some(true)
}

/// The bytes a screen reads first: every field the rule judges for BMP and DDS lies in them.
pub const HEADER: usize = 64 << 10;

/// The bytes of an ICO entry's image the rule reads: a BITMAPINFOHEADER, or a PNG's signature and IHDR.
const ICO_IMAGE_HEADER: usize = 40;

/// The reads a screen makes of a file: the bytes from an offset (fewer at the end of the file, none past
/// it), None when the file cannot be read there.
pub type ReadAt<'a> = dyn FnMut(u64, usize) -> Option<Vec<u8>> + 'a;

/// At most len bytes of bytes from off.
pub fn slice_at(bytes: &[u8], off: u64, len: usize) -> Vec<u8> {
    usize::try_from(off)
        .ok()
        .and_then(|o| bytes.get(o..))
        .map_or_else(Vec::new, |b| b[..b.len().min(len)].to_vec())
}

/// Whether any ICO/CUR entry would wrap Wine's frame, with head the file's first bytes: every directory
/// slot and every entry's image header head does not hold is read through at, wherever it lies (an
/// entry past the first HEADER bytes is screened, never assumed harmless: Wine reads it at GetFrame).
/// None when a read failed.
fn ico_entries_overflow(head: &[u8], at: &mut ReadAt<'_>) -> Option<bool> {
    let count = le16(head, 4).map_or(0, usize::from);
    let mut get = |off: u64, len: usize| -> Option<Vec<u8>> {
        let held = usize::try_from(off)
            .ok()
            .and_then(|o| head.get(o..o.checked_add(len)?));
        match held {
            Some(b) => Some(b.to_vec()),
            None => at(off, len),
        }
    };
    // the whole directory in one read (at most 1 MiB): Wine's Initialize reads every slot (icoformat.c:552)
    let dir = get(6, 16 * count)?;
    for slot in dir.as_chunks::<16>().0 {
        let off = u32::from_le_bytes([slot[12], slot[13], slot[14], slot[15]]);
        if ico_image_overflows(&get(u64::from(off), ICO_IMAGE_HEADER)?) {
            return Some(true);
        }
    }
    // a short directory: Wine's Initialize fails it (icoformat.c:556-559), so the slots it has decide
    Some(false)
}

/// The crash guard over a file read through at: Some(true) when the rule refuses it, Some(false)
/// when it passes, None when a read the screen needed failed (the caller refuses: a file the screen
/// cannot read is never handed on unscreened). Reads the first HEADER bytes; for an ICO also every
/// directory slot and entry image header beyond them.
pub fn screen(at: &mut ReadAt<'_>) -> Option<bool> {
    let head = at(0, HEADER)?;
    if dds_overflows(&head) {
        return Some(true);
    }
    match Kind::sniff(&head) {
        Some(Kind::Ico) => ico_entries_overflow(&head, at),
        Some(k) if guards(k) => Some(overflows(k, &head)),
        _ => Some(false),
    }
}

/// Whether a DDS file would crash Wine's DdsFrameDecode (ddsformat.c). Two ways: the 32bpp frame
/// `frame_stride*height` overflows (`width*bpp/8`, :858-859, wraps at width >= 2**27; reproduced on
/// Wine 9.0 with DXT1 width 0x80000000, a write fault in rgb565_to_argb at :704), or Wine derives
/// an inconsistent block size -- a FOURCC (block-compressed) format that also sets DDPF_RGB/ALPHA/
/// LUMINANCE makes Wine take `bytes_per_block = rgbBitCount/8` (:594-595), 0 or wrong, and read past
/// the frame (reviewer's ddsbpb0.dds: FOURCC|RGB, rgbBitCount 0). DDS is never a Kind ours decodes;
/// the factory refuses a crashing one by magic bytes before forwarding, leaving every normal DDS to
/// Wine. Magic "DDS ", DDS_HEADER with height at 12 and width at 16, DDS_PIXELFORMAT flags at 80.
/// Third, the frame count (module rule): depth at 24, mips at 28, caps2 at 112, and with a DX10
/// header miscFlag at 136 and arraySize at 140; a count that wraps makes GetFrame divide by zero.
pub fn dds_overflows(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"DDS ") {
        return false;
    }
    let (Some(h), Some(w)) = (le32(bytes, 12), le32(bytes, 16)) else {
        return false;
    };
    // the 32bpp frame both the uncompressed and compressed paths size and copy
    if frame_too_big(u64::from(w), u64::from(h), 32) {
        return true;
    }
    // the block-size inconsistency: a FOURCC format with any uncompressed-family flag set
    const DDPF_FOURCC: u32 = 0x4;
    const DDPF_UNCOMPRESSED: u32 = 0x40 | 0x2 | 0x2_0000; // RGB | ALPHA | LUMINANCE
    let flags = le32(bytes, 80).unwrap_or(0);
    if flags & DDPF_FOURCC != 0 && flags & DDPF_UNCOMPRESSED != 0 {
        return true;
    }
    // Wine's get_dds_info/get_frame_count (:490-511): 0 depth, mips or arraySize count as 1;
    // arraySize and the cube flag come from the DX10 header (miscFlag TEXTURECUBE) when FOURCC is
    // "DX10", else the cube flag is caps2 DDSCAPS2_CUBEMAP. The mip cap also bounds the loop below.
    let mips = le32(bytes, 28).unwrap_or(0).max(1);
    if mips > 32 {
        return true;
    }
    let dx10 = flags & DDPF_FOURCC != 0 && bytes.get(84..88) == Some(b"DX10".as_slice());
    let (array, cube) = if dx10 {
        (
            le32(bytes, 140).unwrap_or(0).max(1),
            le32(bytes, 136).unwrap_or(0) & 0x4 != 0,
        )
    } else {
        (1, le32(bytes, 112).unwrap_or(0) & 0x200 != 0)
    };
    let mut depth = u64::from(le32(bytes, 24).unwrap_or(0).max(1));
    let mut chain = 0u64;
    for _ in 0..mips {
        chain = chain.saturating_add(depth);
        depth = (depth / 2).max(1);
    }
    let frames = chain
        .saturating_mul(u64::from(array))
        .saturating_mul(if cube { 6 } else { 1 });
    frames >= LIMIT
}

/// Whether forwarding `bytes` of kind `kind` to Wine would wrap Wine's frame-size `UINT`, so ours
/// must answer the failure instead of forwarding. Only the kinds ours forwards whose Wine size
/// arithmetic can wrap: BMP (every face, by default) and ICO (its embedded DIB or PNG, under
/// VMMATE_WIC2). GIF's dimensions are 16-bit and its oversize `malloc` fails safe; PNG and JPEG
/// size through libpng/libjpeg, which guard their own products; DDS is never intercepted by ours.
pub fn overflows(kind: Kind, bytes: &[u8]) -> bool {
    match kind {
        Kind::Bmp => bmp_file_overflows(bytes),
        Kind::Ico => ico_overflows(bytes),
        _ => false,
    }
}

/// Whether `overflows` can refuse this kind, so the factory reads and checks a file of it even when
/// ours does not decode the kind in this configuration (ICO with the switch off).
pub fn guards(kind: Kind) -> bool {
    matches!(kind, Kind::Bmp | Kind::Ico)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A BMP file (BITMAPFILEHEADER + BITMAPINFOHEADER) with the given geometry and `data` bytes.
    fn bmp(w: i32, h: i32, bpp: u16, compression: u32, data: &[u8]) -> Vec<u8> {
        let off = 14 + 40;
        let mut b = b"BM".to_vec();
        b.extend_from_slice(&((off + data.len()) as u32).to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&(off as u32).to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&bpp.to_le_bytes());
        b.extend_from_slice(&compression.to_le_bytes());
        b.extend_from_slice(&[0; 20]);
        b.extend_from_slice(data);
        b
    }

    #[test]
    fn uncompressed_frame_that_wraps_uint_is_refused() {
        // Wine's bytesperrow = width*4 = 0x400, datasize = bytesperrow*height = 0x100000000 -> UINT 0
        // (BmpFrameDecode_CopyPixels bmpdecode.c:338, reproduced on Wine 9.0).
        assert!(bmp_file_overflows(&bmp(0x100, 0x40_0000, 32, 0, &[0; 64])));
    }

    #[test]
    fn rle8_frame_that_wraps_uint_is_refused() {
        // width*4 = 0x100000000 -> UINT 0 (BmpFrameDecode_ReadRLE8 bmpdecode.c:568).
        assert!(bmp_file_overflows(&bmp(0x4000_0000, 1, 8, 1, &[0; 8])));
    }

    #[test]
    fn the_32bit_intermediate_wrap_is_caught() {
        // reviewer's 70-byte file: w*bpp = 0x08000001*32 = 0x100000020, +31 wraps the UINT before
        // the /32, so Wine's bytesperrow is 4 and reverse_bgr8 walks the true width (crash).
        assert!(bmp_file_overflows(&bmp(0x0800_0001, 1, 32, 3, &[0; 16])));
        // V4 header (BI_BITFIELDS, masks none of Wine's table matches: read uncompressed), same width
        // wraps the same way. BI_ALPHABITFIELDS (6) is not a case here: Wine reads it as unsupported.
        let mut v4 = bmp(0x0800_0001, 1, 32, 3, &[]);
        v4[14..18].copy_from_slice(&108u32.to_le_bytes());
        v4.resize(14 + 108 + 16, 0);
        // the ABGR masks of the crash path (R 0xff, G 0xff00, B 0xff0000, no alpha: Wine's ReadRGB8, whose
        // reverse_bgr8 walks the true width), at bV4RedMask..bV4AlphaMask
        for (k, m) in [0xffu32, 0xff00, 0xff_0000, 0].into_iter().enumerate() {
            v4[14 + 40 + 4 * k..14 + 44 + 4 * k].copy_from_slice(&m.to_le_bytes());
        }
        assert!(bmp_file_overflows(&v4));
        assert!(!bmp_file_overflows(&bmp(0x0800_0001, 1, 32, 6, &[0; 16])));
    }

    #[test]
    fn a_large_frame_within_the_bound_is_still_forwarded() {
        // 20000x20000x32: bytesperrow 80000, frame 1.6e9 < 2**31: Wine decodes it, ours forwards.
        assert!(!bmp_file_overflows(&bmp(20_000, 20_000, 32, 0, &[0; 64])));
        // just under the frame-bytes bound: bytesperrow 0x4000, height 0x1ffff -> 0x7fffc000 < 2**31
        assert!(!bmp_file_overflows(&bmp(0x4000, 0x1_ffff, 8, 0, &[0; 8])));
        // just over it: 0x4000 * 0x20000 = 0x80000000 = 2**31 -> refused (a 2 GiB frame Wine
        // allocates but then signed-indexes into a fault)
        assert!(bmp_file_overflows(&bmp(0x4000, 0x2_0000, 8, 0, &[0; 8])));
    }

    #[test]
    fn a_frame_between_2gib_and_4gib_is_refused_for_the_signed_index() {
        // reviewer's rley.bmp: RLE8 16384x49152. bytesperrow = w*4 = 0x10000, frame = 0xc0000000
        // (3 GiB): no UINT wrap, but copy_pixels' signed srcstride*row faults at row 32769.
        assert!(bmp_file_overflows(&bmp(16384, 49152, 8, 1, &[0; 8])));
        // the same geometry uncompressed is refused too
        assert!(bmp_file_overflows(&bmp(16384, 49152, 32, 0, &[0; 8])));
    }

    /// wic seed 7 case 389 (aarch64, minimised to 54 bytes): a BMP whose compression Wine reads as
    /// unsupported, and a DIB whose header size Wine's ReadHeaders rejects, lay out no frame in Wine, so
    /// the rule passes them however wide they claim to be (Wine creates the first and answers its own
    /// errors later; it fails the second at Initialize).
    #[test]
    fn a_dib_wine_lays_out_no_frame_for_is_not_size_guarded() {
        let case389 = "424df6000000000000003e00000028000000000017da0fa13be3560ff4e34c7a6b1a4100130b0000130b00000200000000000000ff00";
        let b: Vec<u8> = (0..case389.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&case389[i..i + 2], 16).unwrap())
            .collect();
        assert!(!bmp_file_overflows(&b));
        assert!(!bmp_file_overflows(&bmp(-16, 2, 32, 4, &[])), "BI_JPEG");
        assert!(!bmp_file_overflows(&bmp(-16, 2, 32, 443_251_276, &[])));
        let mut bad_size = bmp(-16, 2, 32, 0, &[]);
        bad_size[14..18].copy_from_slice(&41u32.to_le_bytes());
        assert!(!bmp_file_overflows(&bad_size));
        let mut bch2_huffman = bmp(-16, 2, 32, 3, &[]);
        bch2_huffman[14..18].copy_from_slice(&64u32.to_le_bytes());
        bch2_huffman.resize(14 + 64, 0);
        assert!(!bmp_file_overflows(&bch2_huffman));
        for compression in [0, 1, 2, 3] {
            assert!(
                bmp_file_overflows(&bmp(-16, 2, 32, compression, &[])),
                "{compression}"
            );
        }
        assert!(
            bmp_file_overflows(&bmp(-16, 2, 58_356, 0, &[])),
            "BI_RGB at any depth is copied"
        );
    }

    #[test]
    fn a_normal_bmp_is_never_refused() {
        assert!(!bmp_file_overflows(&bmp(4, 2, 8, 1, &[1, 0, 0, 2])));
        assert!(!bmp_file_overflows(&bmp(16, 16, 24, 0, &[0; 64])));
        assert!(!bmp_file_overflows(&bmp(256, 256, 32, 0, &[0; 64])));
        assert!(!overflows(Kind::Bmp, b"BM")); // truncated: no frame, Wine fails it itself
    }

    #[test]
    fn an_rle8_dib_inside_an_ico_is_caught() {
        // big.bmp's wrap as a packed DIB in an ICO entry: RLE8, width 0x40000000, w*4 wraps.
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&0x4000_0000i32.to_le_bytes());
        dib.extend_from_slice(&2i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&8u16.to_le_bytes());
        dib.extend_from_slice(&1u32.to_le_bytes()); // BI_RLE8
        dib.extend_from_slice(&[0; 20]);
        let mut ico = vec![0, 0, 1, 0, 1, 0];
        ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 8, 0]);
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&((6 + 16) as u32).to_le_bytes());
        ico.extend_from_slice(&dib);
        assert!(ico_frame_overflows(&ico, 0));
    }

    #[test]
    fn ico_with_an_oversize_embedded_dib_is_refused() {
        // one ICONDIRENTRY whose image is a 32bpp DIB (no "BM"): width 0x20000000, stored height 4
        // (icoframe halves it to 2); width * 32 bits = 0x400000000 and width*4 bytes = 0x80000000,
        // both past the 2**31 bound
        let mut dib = 40u32.to_le_bytes().to_vec();
        dib.extend_from_slice(&0x2000_0000i32.to_le_bytes()); // width
        dib.extend_from_slice(&0x4i32.to_le_bytes()); // stored height, halved to 2
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&32u16.to_le_bytes());
        dib.extend_from_slice(&[0; 24]);
        let mut ico = vec![0, 0, 1, 0, 1, 0]; // reserved, type=1, count=1
        let off = 6 + 16;
        ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 32, 0]); // entry dims/planes/bpp (unused here)
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(off as u32).to_le_bytes());
        ico.extend_from_slice(&dib);
        assert!(ico_frame_overflows(&ico, 0));
    }

    #[test]
    fn ico_with_an_oversize_embedded_png_is_refused() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&0x4000_0000u32.to_be_bytes()); // width*4 wraps
        png.extend_from_slice(&1u32.to_be_bytes());
        let mut ico = vec![0, 0, 1, 0, 1, 0];
        let off = 6 + 16;
        ico.extend_from_slice(&[0, 0, 0, 0, 1, 0, 32, 0]);
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(off as u32).to_le_bytes());
        ico.extend_from_slice(&png);
        assert!(ico_frame_overflows(&ico, 0));
    }

    /// A 128-byte DDS header: magic, dwSize, flags, height, width, then (at offset 76) the
    /// DDS_PIXELFORMAT dwSize, its flags, fourCC and rgbBitCount.
    fn dds(w: u32, h: u32, pf_flags: u32, fourcc: &[u8; 4], rgb_bits: u32) -> Vec<u8> {
        let mut d = b"DDS ".to_vec();
        d.extend_from_slice(&124u32.to_le_bytes()); // dwSize
        d.extend_from_slice(&0x1007u32.to_le_bytes()); // dwFlags
        d.extend_from_slice(&h.to_le_bytes());
        d.extend_from_slice(&w.to_le_bytes());
        d.resize(76, 0); // pitch, depth, mips, reserved[11]
        d.extend_from_slice(&32u32.to_le_bytes()); // DDS_PIXELFORMAT dwSize
        d.extend_from_slice(&pf_flags.to_le_bytes());
        d.extend_from_slice(fourcc);
        d.extend_from_slice(&rgb_bits.to_le_bytes());
        d.resize(128, 0); // masks + caps
        d
    }

    #[test]
    fn a_dds_whose_frame_is_too_big_is_refused() {
        const FOURCC: u32 = 0x4;
        const RGB: u32 = 0x40;
        // width 0x80000000: the reproduced DXT1 decode_block write fault (w*4 past the bound)
        assert!(dds_overflows(&dds(0x8000_0000, 1, FOURCC, b"DXT1", 0)));
        // reviewer's ddsw27.dds: width 2**27, height 4. Wine's width*32/8 stride wraps the UINT;
        // w*32 bits = 2**32 is past the 2**31 bound.
        assert!(dds_overflows(&dds(0x0800_0000, 4, FOURCC, b"DXT1", 0)));
        // a normal 256x256 DXT1 and a normal 256x256 BGRA DDS are left to Wine
        assert!(!dds_overflows(&dds(256, 256, FOURCC, b"DXT1", 0)));
        assert!(!dds_overflows(&dds(256, 256, RGB, b"\0\0\0\0", 32)));
        assert!(!dds_overflows(b"not a dds"));
    }

    #[test]
    fn a_dds_with_an_inconsistent_block_size_is_refused() {
        const FOURCC: u32 = 0x4;
        const RGB: u32 = 0x40;
        // reviewer's ddsbpb0.dds: a FOURCC (DXT1) format that also sets DDPF_RGB with rgbBitCount 0.
        // Wine matches DXT1 (compressed, 32bpp) but takes bytes_per_block = rgbBitCount/8 = 0, then
        // reads past malloc(0). The frame itself (4096x4096) is within the bound.
        assert!(dds_overflows(&dds(4096, 4096, FOURCC | RGB, b"DXT1", 0)));
        // a non-zero rgbBitCount with both flags is still inconsistent (FOURCC selected the format)
        assert!(dds_overflows(&dds(4096, 4096, FOURCC | RGB, b"DXT1", 32)));
        // a plain FOURCC format (no RGB flag) at a safe size is forwarded
        assert!(!dds_overflows(&dds(4096, 4096, FOURCC, b"DXT1", 0)));
    }

    /// A 4x4 DDS with the given depth, mip count and caps2, and, when `dx10` is (resourceDimension,
    /// miscFlag, arraySize), FOURCC "DX10" with that extension header (dxgiFormat BC1_UNORM).
    fn dds_frames(depth: u32, mips: u32, caps2: u32, dx10: Option<(u32, u32, u32)>) -> Vec<u8> {
        let mut d = match dx10 {
            Some(_) => dds(4, 4, 0x4, b"DX10", 0),
            None => dds(4, 4, 0x4, b"DXT1", 0),
        };
        d[24..28].copy_from_slice(&depth.to_le_bytes());
        d[28..32].copy_from_slice(&mips.to_le_bytes());
        d[112..116].copy_from_slice(&caps2.to_le_bytes());
        if let Some((dim, misc, array)) = dx10 {
            for v in [71, dim, misc, array, 0u32] {
                d.extend_from_slice(&v.to_le_bytes());
            }
        }
        d
    }

    #[test]
    fn a_dds_mip_count_above_32_is_refused() {
        assert!(!dds_overflows(&dds_frames(0, 32, 0, None)));
        assert!(dds_overflows(&dds_frames(0, 33, 0, None)));
        assert!(dds_overflows(&dds_frames(0, u32::MAX, 0, None)));
        // a volume with the reviewer's hang shape: depth > 1, mips near 2**32
        assert!(dds_overflows(&dds_frames(8, 0xffff_fff0, 0x20_0000, None)));
    }

    #[test]
    fn a_dds_frame_count_of_2_31_is_refused() {
        // TEXTURE2D (resourceDimension 3), mips 1: the frame count is arraySize
        assert!(!dds_overflows(&dds_frames(
            0,
            1,
            0,
            Some((3, 0, 0x7fff_ffff))
        )));
        assert!(dds_overflows(&dds_frames(
            0,
            1,
            0,
            Some((3, 0, 0x8000_0000))
        )));
        // the reviewer's ddsarrdiv0.dds: BC1 4x4, 2 mips, arraySize 0x80000000 (UINT count wraps to 0)
        assert!(dds_overflows(&dds_frames(
            0,
            2,
            0,
            Some((3, 0, 0x8000_0000))
        )));
        // a cube (miscFlag TEXTURECUBE) multiplies by 6: 0x15555555 * 6 = 0x7ffffffe passes, +1 not
        assert!(!dds_overflows(&dds_frames(
            0,
            1,
            0,
            Some((3, 4, 0x1555_5555))
        )));
        assert!(dds_overflows(&dds_frames(
            0,
            1,
            0,
            Some((3, 4, 0x1555_5556))
        )));
        // a legacy volume's depth chain: depth 2**31, 1 mip is 2**31 frames
        assert!(dds_overflows(&dds_frames(0x8000_0000, 1, 0x20_0000, None)));
        assert!(!dds_overflows(&dds_frames(0x7fff_ffff, 1, 0x20_0000, None)));
        // without the DX10 FOURCC, offset 140 is not read
        let mut legacy = dds_frames(0, 1, 0, None);
        legacy.resize(148, 0xff);
        assert!(!dds_overflows(&legacy));
    }

    #[test]
    fn ordinary_volume_array_and_cube_dds_pass() {
        // a 4x4 volume, depth 16, full mip chain (5): 16+8+4+2+1 = 31 frames
        assert!(!dds_overflows(&dds_frames(16, 5, 0x20_0000, None)));
        // a DX10 texture array of 64 slices, 3 mips: 192 frames
        assert!(!dds_overflows(&dds_frames(0, 3, 0, Some((3, 0, 64)))));
        // a legacy cube map (caps2 CUBEMAP|all faces), 3 mips: 18 frames
        assert!(!dds_overflows(&dds_frames(0, 3, 0xfe00, None)));
        // a DX10 cube array of 4 cubes, 3 mips: 72 frames
        assert!(!dds_overflows(&dds_frames(0, 3, 0, Some((3, 4, 4)))));
    }

    #[test]
    fn other_forwarded_kinds_are_not_size_guarded_here() {
        // GIF/PNG/JPEG/TIFF: documented in the module header (u16 dims or libpng/libjpeg guards).
        for k in [Kind::Gif, Kind::Png, Kind::Jpeg, Kind::Tiff] {
            assert!(!overflows(k, &[0; 64]));
        }
    }
}

/// Synthetic ICO files for the tests (nothing committed): the rule's crasher class in an entry the
/// first HEADER bytes do not hold, and a valid icon whose PNG entries lie past them.
#[cfg(test)]
pub(crate) mod testfiles {
    fn entry(w: u8, bpp: u16, size: usize, off: usize) -> Vec<u8> {
        let mut e = vec![w, w, 0, 0, 1, 0];
        e.extend_from_slice(&bpp.to_le_bytes());
        e.extend_from_slice(&(size as u32).to_le_bytes());
        e.extend_from_slice(&(off as u32).to_le_bytes());
        e
    }

    /// A packed DIB header (BITMAPINFOHEADER; stored height counts the AND mask), its palette, no bits.
    fn dib(w: i32, h_raw: i32, bpp: u16, colors: u32) -> Vec<u8> {
        let mut d = 40u32.to_le_bytes().to_vec();
        d.extend_from_slice(&w.to_le_bytes());
        d.extend_from_slice(&h_raw.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&bpp.to_le_bytes());
        d.extend_from_slice(&[0; 16]);
        d.extend_from_slice(&colors.to_le_bytes());
        d.extend_from_slice(&[0; 4]);
        d.extend(std::iter::repeat_n(0xffu8, 4 * colors as usize));
        d.extend_from_slice(&[0; 16]);
        d
    }

    /// The crasher: a 1bpp entry 0xFFFFFFF0 wide (Wine 9 x86_64 page-faults reading it at GetFrame:
    /// its data size wraps to 0, the 32bpp conversion copies a 512 MiB row out of it).
    pub(crate) fn wrap_dib() -> Vec<u8> {
        dib(-16, 2, 1, 2)
    }

    /// One entry, image at off (zero padding before it).
    pub(crate) fn one(img: &[u8], off: usize) -> Vec<u8> {
        let mut f = vec![0, 0, 1, 0, 1, 0];
        f.extend(entry(0, 1, img.len(), off));
        f.resize(off, 0);
        f.extend_from_slice(img);
        f
    }

    /// n entries: n-1 valid 1x1 32bpp DIBs, the last one img.
    pub(crate) fn last_of(n: usize, img: &[u8]) -> Vec<u8> {
        let good = dib(1, 2, 32, 0);
        let dir = 6 + 16 * n;
        let mut f = vec![0, 0, 1, 0];
        f.extend_from_slice(&(n as u16).to_le_bytes());
        for i in 0..n {
            f.extend(if i + 1 < n {
                entry(1, 32, good.len(), dir)
            } else {
                entry(0, 1, img.len(), dir + good.len())
            });
        }
        f.extend(good);
        f.extend_from_slice(img);
        f
    }

    /// A valid icon: a 16x16 DIB in the window and two 256x256 PNG entries far past it.
    pub(crate) fn big_png_icon() -> Vec<u8> {
        let small = dib(16, 32, 32, 0);
        let mut png = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&256u32.to_be_bytes());
        png.extend_from_slice(&256u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        let (a, b) = (0x2_0000, 0x3_0000);
        let mut f = vec![0, 0, 1, 0, 3, 0];
        f.extend(entry(16, 32, small.len(), 6 + 48));
        f.extend(entry(0, 32, png.len(), a));
        f.extend(entry(0, 32, png.len(), b));
        f.extend(small);
        f.resize(a, 0);
        f.extend_from_slice(&png);
        f.resize(b, 0);
        f.extend_from_slice(&png);
        f
    }
}

#[cfg(test)]
mod screen_tests {
    use super::testfiles::*;
    use super::*;

    fn screened(f: &[u8]) -> Option<bool> {
        screen(&mut |off, len| Some(slice_at(f, off, len)))
    }

    /// An ICO entry with a valid header and a compression above 3 (BI_JPEG) is the one
    /// skipped class that reaches ReadIcoDib; Wine gives it the Undefined format, the conversion fails before the
    /// copy, so the rule passes it however wide it is. The same entry with BI_BITFIELDS is still refused.
    #[test]
    fn an_ico_entry_wine_reads_as_unsupported_is_not_size_guarded() {
        for (compression, refused) in [(4u32, false), (5, false), (3, true)] {
            let mut d = 40u32.to_le_bytes().to_vec();
            d.extend_from_slice(&0x2000_0000i32.to_le_bytes());
            d.extend_from_slice(&4i32.to_le_bytes());
            d.extend_from_slice(&1u16.to_le_bytes());
            d.extend_from_slice(&32u16.to_le_bytes());
            d.extend_from_slice(&compression.to_le_bytes());
            d.extend_from_slice(&[0; 20]);
            let f = one(&d, 22);
            assert_eq!(ico_frame_overflows(&f, 0), refused, "{compression}");
            assert_eq!(screened(&f), Some(refused), "{compression}");
        }
    }

    #[test]
    fn an_ico_entry_past_the_window_is_screened() {
        let bad = wrap_dib();
        for (name, f) in [
            ("in the window", one(&bad, 22)),
            ("moved to 0x10000", one(&bad, 0x1_0000)),
            ("at index 4096", last_of(4097, &bad)),
        ] {
            assert_eq!(screened(&f), Some(true), "{name}");
            assert!(ico_overflows(&f), "{name}: the whole-file path agrees");
        }
        assert!(
            last_of(4097, &bad).len() > HEADER,
            "the slot lies past the window"
        );
    }

    #[test]
    fn a_valid_icon_with_entries_past_the_window_passes() {
        let f = big_png_icon();
        assert!(f.len() > 3 * HEADER);
        assert_eq!(screened(&f), Some(false));
        assert!(!ico_overflows(&f));
        assert_eq!(
            screened(&last_of(4097, &one(&[], 0)[..0])),
            Some(false),
            "4097 valid-ish entries"
        );
    }

    #[test]
    fn a_read_the_screen_needs_that_fails_is_none() {
        let f = one(&wrap_dib(), 0x1_0000);
        let mut first = true;
        let r = screen(&mut |off, len| {
            let ok = std::mem::replace(&mut first, false);
            ok.then(|| slice_at(&f, off, len))
        });
        assert_eq!(r, None);
        assert_eq!(screen(&mut |_, _| None), None);
    }
}

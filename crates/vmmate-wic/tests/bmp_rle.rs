// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/tests/bmpformat.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! BI_RLE8 / BI_RLE4 (codec/bmp.rs `Rle`): Wine's own conformance vectors (dlls/windowscodecs/tests/
//! bmpformat.c testbmp_rle8 and testbmp_rle4, whose expected pixels pass on Windows), then the walk's
//! edges as Wine's BmpFrameDecode_ReadRLE8/ReadRLE4 read them.

use vmmate_wic::codec::{self, Error, Kind};
use vmmate_wic::fmt::Fmt;

/// A BMP file: BITMAPINFOHEADER, `pal` as stored, then `bits`.
fn file(w: i32, h: i32, depth: u16, rle: u32, used: u32, pal: &[[u8; 4]], bits: &[u8]) -> Vec<u8> {
    let off = 14 + 40 + 4 * pal.len() as u32;
    let mut b = Vec::new();
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(off + bits.len() as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&off.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&w.to_le_bytes());
    b.extend_from_slice(&h.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&depth.to_le_bytes());
    b.extend_from_slice(&rle.to_le_bytes());
    b.extend_from_slice(&(bits.len() as u32).to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&used.to_le_bytes());
    b.extend_from_slice(&used.to_le_bytes());
    for p in pal {
        b.extend_from_slice(p);
    }
    b.extend_from_slice(bits);
    b
}

fn pixels(b: &[u8]) -> Vec<u32> {
    let f = codec::decode(Kind::Bmp, b).expect("decodes");
    assert_eq!(f.info.fmt, Fmt::Bgr32);
    f.pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

#[test]
fn wines_rle8_vector() {
    let pal = [
        [0, 0, 0, 0],
        [17, 17, 17, 0],
        [255, 0, 0, 0],
        [34, 34, 34, 0],
        [0, 0, 204, 0],
        [0, 0, 221, 0],
        [0, 0, 238, 0],
        [51, 51, 51, 0],
        [0, 0, 255, 0],
        [68, 68, 68, 0],
        [255, 0, 255, 0],
        [85, 85, 85, 0],
        [0, 204, 0, 0],
        [0, 221, 0, 0],
        [0, 238, 0, 0],
        [0, 255, 0, 0],
        [255, 255, 255, 0],
    ];
    let bits = [
        4, 15, 0, 4, 11, 9, 9, 0, 0, 0, 4, 14, 0, 4, 3, 10, 10, 7, 0, 0, 4, 13, 0, 4, 3, 10, 10, 7,
        0, 0, 4, 12, 0, 4, 0, 1, 1, 11, 0, 0, 0, 4, 16, 2, 16, 2, 4, 4, 0, 0, 0, 4, 2, 16, 2, 16,
        4, 5, 0, 0, 0, 4, 16, 2, 16, 2, 4, 6, 0, 0, 0, 4, 2, 16, 2, 16, 4, 8, 0, 1,
    ];
    let expected: [u32; 64] = [
        0x0000ff, 0xffffff, 0x0000ff, 0xffffff, 0xff0000, 0xff0000, 0xff0000, 0xff0000, 0xffffff,
        0x0000ff, 0xffffff, 0x0000ff, 0xee0000, 0xee0000, 0xee0000, 0xee0000, 0x0000ff, 0xffffff,
        0x0000ff, 0xffffff, 0xdd0000, 0xdd0000, 0xdd0000, 0xdd0000, 0xffffff, 0x0000ff, 0xffffff,
        0x0000ff, 0xcc0000, 0xcc0000, 0xcc0000, 0xcc0000, 0x00cc00, 0x00cc00, 0x00cc00, 0x00cc00,
        0x000000, 0x111111, 0x111111, 0x555555, 0x00dd00, 0x00dd00, 0x00dd00, 0x00dd00, 0x222222,
        0xff00ff, 0xff00ff, 0x333333, 0x00ee00, 0x00ee00, 0x00ee00, 0x00ee00, 0x222222, 0xff00ff,
        0xff00ff, 0x333333, 0x00ff00, 0x00ff00, 0x00ff00, 0x00ff00, 0x555555, 0x444444, 0x444444,
        0x000000,
    ];
    let b = file(8, 8, 8, 1, 17, &pal, &bits);
    assert!(codec::bmp::rle(&b));
    assert_eq!(pixels(&b), expected);
    let f = codec::decode(Kind::Bmp, &b).expect("decodes");
    let p = f.info.palette.expect("CopyPalette's entries");
    assert_eq!(p.len(), 17);
    assert_eq!((p[0], p[2], p[16]), (0xff00_0000, 0xff00_00ff, 0xffff_ffff));
}

#[test]
fn wines_rle4_vector() {
    let pal = [
        [0, 0, 0, 0],
        [255, 0, 0, 0],
        [0, 0, 255, 0],
        [255, 0, 255, 0],
        [0, 255, 0, 0],
        [255, 255, 255, 0],
    ];
    let bits = [
        0, 8, 68, 68, 0, 0, 0, 0, 0, 8, 68, 68, 3, 48, 0, 0, 0, 8, 68, 68, 3, 48, 0, 0, 0, 8, 68,
        68, 0, 0, 0, 0, 0, 8, 81, 81, 34, 34, 0, 0, 0, 8, 21, 21, 34, 34, 0, 0, 0, 8, 81, 81, 34,
        34, 0, 0, 0, 8, 21, 21, 34, 34, 0, 1,
    ];
    let expected: [u32; 64] = [
        0x0000ff, 0xffffff, 0x0000ff, 0xffffff, 0xff0000, 0xff0000, 0xff0000, 0xff0000, 0xffffff,
        0x0000ff, 0xffffff, 0x0000ff, 0xff0000, 0xff0000, 0xff0000, 0xff0000, 0x0000ff, 0xffffff,
        0x0000ff, 0xffffff, 0xff0000, 0xff0000, 0xff0000, 0xff0000, 0xffffff, 0x0000ff, 0xffffff,
        0x0000ff, 0xff0000, 0xff0000, 0xff0000, 0xff0000, 0x00ff00, 0x00ff00, 0x00ff00, 0x00ff00,
        0x000000, 0x000000, 0x000000, 0x000000, 0x00ff00, 0x00ff00, 0x00ff00, 0x00ff00, 0x000000,
        0xff00ff, 0xff00ff, 0x000000, 0x00ff00, 0x00ff00, 0x00ff00, 0x00ff00, 0x000000, 0xff00ff,
        0xff00ff, 0x000000, 0x00ff00, 0x00ff00, 0x00ff00, 0x00ff00, 0x000000, 0x000000, 0x000000,
        0x000000,
    ];
    assert_eq!(pixels(&file(8, 8, 4, 2, 6, &pal, &bits)), expected);
}

const PAL4: [[u8; 4]; 4] = [
    [1, 1, 1, 0xa1],
    [2, 2, 2, 0xa2],
    [3, 3, 3, 0xa3],
    [4, 4, 4, 0xa4],
];
const PAL3: [[u8; 4]; 3] = [[0, 0, 0, 0], [1, 1, 1, 0], [2, 2, 2, 0]];

fn rle8(w: i32, h: i32, bits: &[u8]) -> Vec<u32> {
    pixels(&file(w, h, 8, 1, 4, &PAL4, bits))
}

fn rle4(w: i32, bits: &[u8]) -> Vec<u32> {
    pixels(&file(w, 1, 4, 2, 3, &PAL3, bits))
}

// The expectations below are Wine 9.0's builtin decoder's pixels for the same files (Linux x86_64),
// with the pixels Wine never writes (its heap, or its palette array past ClrUsed) as 0.

#[test]
fn skipped_pixels_and_indices_past_the_palette_are_0() {
    // bottom row: one pixel, a delta of 2 right and 1 up, then index 9 (past ClrUsed 4) twice
    assert_eq!(
        rle8(4, 2, &[1, 0, 0, 2, 2, 1, 2, 9, 0, 1]),
        [0, 0, 0, 0, 0xa101_0101, 0, 0, 0]
    );
    // a delta of 1 right, then two pixels
    assert_eq!(
        rle8(4, 2, &[0, 2, 1, 0, 2, 1, 0, 1]),
        [0, 0, 0, 0, 0, 0xa202_0202, 0xa202_0202, 0]
    );
    // the stored fourth byte is kept (ReadRLE8 copies the entry as it is)
    assert_eq!(rle8(1, 1, &[1, 3, 0, 1]), [0xa404_0404]);
}

#[test]
fn an_absolute_run_stops_at_the_row_end_and_its_pad_byte_is_the_next() {
    // width 2: the absolute run of 3 writes 2 pixels; its odd length's pad read takes the third
    // index (3); then end of line, a run of two index-2 pixels, end of bitmap
    assert_eq!(
        rle8(2, 2, &[0, 3, 1, 2, 3, 0, 0, 2, 2, 0, 1]),
        [0xa303_0303, 0xa303_0303, 0xa202_0202, 0xa303_0303]
    );
    // without the pad the rest is misread and the data ends before the end of bitmap: Wine's
    // E_FAIL, the file is Wine's
    let b = file(2, 2, 8, 1, 4, &PAL4, &[0, 3, 0, 1, 1, 3, 0, 0, 2, 2, 0, 1]);
    assert_eq!(
        codec::decode(Kind::Bmp, &b).map(|_| ()),
        Err(Error::Corrupt)
    );
}

#[test]
fn rle4_pads_after_an_odd_count_of_bytes_read() {
    let (a, b) = (0x0001_0101, 0x0002_0202);
    // an absolute run of 3 pixels reads 2 bytes: no pad; then an encoded run alternating 1, 2
    assert_eq!(rle4(5, &[0, 3, 0x12, 0x10, 2, 0x12, 0, 1]), [a, b, a, a, b]);
    // 5 pixels read 3 bytes: one pad byte follows
    assert_eq!(
        rle4(5, &[0, 5, 0x12, 0x12, 0x10, 0xff, 0, 1]),
        [a, b, a, b, a]
    );
    // escape 1 is the end of bitmap, not a run of one
    assert_eq!(rle4(2, &[0, 1, 0x20, 0xff, 1, 0x11, 0, 1]), [0, 0]);
}

#[test]
fn the_walk_ends_past_the_last_row_and_fails_when_the_data_does() {
    // a delta past the last row ends the frame without an end of bitmap
    assert_eq!(rle8(1, 1, &[0, 2, 0, 1]), [0]);
    // data that ends before the end of bitmap: Wine's E_FAIL, the file is Wine's
    for bits in [&[1u8, 0][..], &[0], &[0, 2, 0], &[0, 3, 1, 2]] {
        let b = file(4, 4, 8, 1, 4, &PAL4, bits);
        assert_eq!(
            codec::decode(Kind::Bmp, &b).map(|_| ()),
            Err(Error::Corrupt),
            "{bits:?}"
        );
    }
    // a palette cut short: Wine's
    let mut b = file(1, 1, 8, 1, 4, &PAL4, &[]);
    b[10..14].copy_from_slice(&200u32.to_le_bytes());
    b[46..50].copy_from_slice(&40u32.to_le_bytes());
    assert_eq!(
        codec::decode(Kind::Bmp, &b).map(|_| ()),
        Err(Error::Corrupt)
    );
}

#[test]
fn other_layouts_and_huge_frames_are_wines() {
    for (w, h, depth, rle) in [
        (4, -4, 8, 1),
        (-4, 4, 8, 1),
        (0, 4, 8, 1),
        (4, 4, 4, 1),
        (4, 4, 8, 2),
    ] {
        let b = file(w, h, depth, rle, 4, &PAL4, &[0, 1]);
        assert!(codec::bmp::rle(&b));
        assert_eq!(
            codec::decode(Kind::Bmp, &b).map(|_| ()),
            Err(Error::Unsupported),
            "{w}x{h} {depth} {rle}"
        );
    }
    // Wine's u32 width * 4 * height wraps (0x40000000 * 4 = 0); ours refuses before allocating
    let b = file(0x4000_0000, 1, 8, 1, 4, &PAL4, &[0, 1]);
    assert_eq!(codec::decode(Kind::Bmp, &b).map(|_| ()), Err(Error::TooBig));
}

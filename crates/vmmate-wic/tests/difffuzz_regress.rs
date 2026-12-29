// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Files from tests/engine/difffuzz/regress/wic.cases (the case's bytes after its 4 parameter
//! bytes), decoded as the COM layer decodes them: a damaged JPEG fails our decode, so the factory
//! hands it to Wine's libjpeg decoder (the oracle's answer), never zune-jpeg's own recovery.
//!
//! jpeg-case3, -case4, -case8941, -s92-8820 and -s6-8935 are damaged copies of our own pictures:
//! tests/engine/wic/jpeg-corpus.c draws them and saves them with macOS's ImageIO, whose encoder
//! adds the "Photoshop 3.0" resource block that these files contain.

use vmmate_wic::codec::ico::Ico;
use vmmate_wic::codec::{self, Error, Kind};
use vmmate_wic::fmt::Fmt;

/// Case 1: the scan cut short after 25 bytes (and an APP1 longer than its data). Wine's decoder
/// fails it in Initialize (E_FAIL); zune-jpeg filled most of the frame with one colour.
#[test]
fn jpeg_case1_truncated_scan_is_wines() {
    let b = include_bytes!("difffuzz_regress/jpeg-case1.jpg");
    assert_eq!(
        codec::decode(Kind::Jpeg, b).map(|_| ()),
        Err(Error::Corrupt)
    );
}

/// Case 3: a duplicated run overran the chroma AC table into the DRI and SOS after it (23 and 29
/// bytes between segments). libjpeg and libjpeg-turbo give the same pixels (Wine's oracle);
/// zune-jpeg gave others.
#[test]
fn jpeg_case3_segment_overrun_is_wines() {
    let b = include_bytes!("difffuzz_regress/jpeg-case3.jpg");
    assert_eq!(
        codec::decode(Kind::Jpeg, b).map(|_| ()),
        Err(Error::Corrupt)
    );
}

/// Case 4 (wic-jpeg-lossy): a flipped quantization byte is still a well-formed file, and stays ours.
#[test]
fn jpeg_case4_well_formed_stays_ours() {
    let b = include_bytes!("difffuzz_regress/jpeg-case4.jpg");
    let f = codec::decode(Kind::Jpeg, b).expect("decodes");
    assert_eq!((f.info.width, f.info.height), (37, 23));
}

/// Seed-92 case 8820 (wic-jpeg-ijg-upsampling, WIC-S92-8820): a well-formed 37x23 4:2:0 JPEG with a
/// restart interval stays ours. Wine's IJG libjpeg upsamples chroma through the scaled IDCT, ours
/// follows libjpeg-turbo's triangle filter; on the fuzzer's 5x2 copy at (30, 21) ours is within 2
/// of libjpeg-turbo's djpeg (its RGB below), which the diff-fuzz rule's evidence relies on.
#[test]
fn jpeg_s92_8820_stays_ours_within_2_of_libjpeg_turbo() {
    let b = include_bytes!("difffuzz_regress/jpeg-s92-8820.jpg");
    let f = codec::decode(Kind::Jpeg, b).expect("decodes");
    assert_eq!((f.info.width, f.info.height), (37, 23));
    assert_eq!(f.info.fmt, Fmt::Bgr24);
    let turbo: [[[u8; 3]; 5]; 2] = [
        [
            [31, 0, 2],
            [31, 0, 11],
            [31, 0, 25],
            [31, 0, 34],
            [31, 0, 34],
        ],
        [
            [32, 0, 4],
            [32, 0, 11],
            [32, 0, 28],
            [32, 0, 35],
            [32, 0, 35],
        ],
    ];
    for (r, row) in turbo.iter().enumerate() {
        for (c, rgb) in row.iter().enumerate() {
            let q = (21 + r) * f.stride + (30 + c) * 3;
            let bgr = &f.pixels[q..q + 3];
            for k in 0..3 {
                assert!(
                    bgr[2 - k].abs_diff(rgb[k]) <= 2,
                    "({}, {}) channel {k}: ours {bgr:?} libjpeg-turbo {rgb:?}",
                    30 + c,
                    21 + r
                );
            }
        }
    }
}

/// fuzz32 (i686, block F1): a gray frame 37 x 65535 with a down-sampled component; zune-jpeg's
/// (height + 7) / 8 in u16 wrapped (a debug-assertion panic: an abort in the panic=abort DLL when
/// built with overflow checks). Such frames are Wine's decoder's.
#[test]
fn jpeg_gray_side_past_65528_is_wines() {
    let b = include_bytes!("difffuzz_regress/jpeg-gray-65535.jpg");
    assert_eq!(
        codec::decode(Kind::Jpeg, b).map(|_| ()),
        Err(Error::Unsupported)
    );
}

/// Seed-2 cases 171 and 1458: pHYs's type mutated to "p\xffYs" and "\tHYs" (bad CRC too, which
/// Wine's PNG_CRC_QUIET_USE ignores). libpng refuses the type in png_read_info, so Wine's
/// CreateDecoder answers WINCODEC_ERR_UNKNOWNIMAGEFORMAT; ours hands the file to it.
#[test]
fn png_case171_1458_invalid_chunk_type_is_wines() {
    for b in [
        &include_bytes!("difffuzz_regress/png-s2-171.png")[..],
        include_bytes!("difffuzz_regress/png-s2-1458.png"),
    ] {
        assert_eq!(codec::decode(Kind::Png, b).map(|_| ()), Err(Error::Corrupt));
    }
}

/// Seed-2 case 388: a 1x1 RGBA file whose IEND type became "IEN\xf2". libpng stops after the image
/// data, so Wine's CreateDecoder succeeds, but with WICDecodeMetadataCacheOnLoad its GetFrame walks
/// the chunks to IEND and fails at the end of the file (E_FAIL). Ours hands the file to Wine's
/// decoder, which answers both cache modes as Wine does.
#[test]
fn png_case388_no_iend_is_wines() {
    let b = include_bytes!("difffuzz_regress/png-s2-388.png");
    assert_eq!(codec::decode(Kind::Png, b).map(|_| ()), Err(Error::Corrupt));
}

/// Linux seed-2 case 3 (block PP1's reconstructed seeds: a mutated pil-dpi72.jpg): JFIF unit 1 at
/// 72 dpi. Wine's decoder answers 72; ours answered 96 for every JPEG (zune-jpeg 0.5.15 reports the
/// SOF precision as the density unit), now libjpeg's JFIF reading.
#[test]
fn jpeg_s2l_case3_jfif_density_is_libjpegs() {
    let b = include_bytes!("difffuzz_regress/jpeg-s2l-3.jpg");
    let f = codec::decode(Kind::Jpeg, b).expect("decodes");
    assert_eq!(f.info.dpi, (72.0, 72.0));
}

/// Block PP2's Linux seed-2 cases (reconstructed seeds from a scratch directory): files IJG
/// libjpeg 9e reads with a warning or a recovery, where zune-jpeg strict decoded its own way.
/// codec/jpegscan.rs walks the scans and sends them to Wine's decoder (records then identical).
/// 134 and 1199 (mutated pil-q30.jpg, pil422.jpg): "Corrupt JPEG data: premature end of data
/// segment". 1657 (pil444.jpg): a DC value past an 8-bit frame's range, so the scan ends early and
/// djpeg reports "21 extraneous bytes before marker 0xd9". 987 (pil-rst.jpg): chroma DQT steps
/// mutated to 255, dequantised values no 8-bit encoder writes (libjpeg wraps them in its IDCT
/// range limit, zune-jpeg clamps).
#[test]
fn jpeg_pp2_seed2_libjpeg_warned_files_are_wines() {
    for (case, b) in [
        (
            134,
            &include_bytes!("difffuzz_regress/jpeg-pp2-134.jpg")[..],
        ),
        (1199, include_bytes!("difffuzz_regress/jpeg-pp2-1199.jpg")),
        (1657, include_bytes!("difffuzz_regress/jpeg-pp2-1657.jpg")),
        (987, include_bytes!("difffuzz_regress/jpeg-pp2-987.jpg")),
    ] {
        assert!(codec::jpegscan::wines(b), "case {case}");
        assert_eq!(
            codec::decode(Kind::Jpeg, b).map(|_| ()),
            Err(Error::Corrupt),
            "case {case}"
        );
    }
}

/// Seed-3 case 3410 (both faces): a 1x1 RGBA file whose zlib stream runs into a second IDAT and
/// ends three bytes into that IDAT's CRC, with no IEND. libpng reads the CRC of the last IDAT it
/// read (png_read_finish_IDAT), the short read fails, and Wine's CreateDecoder answers
/// WINCODEC_ERR_UNKNOWNIMAGEFORMAT in both cache modes; ours decoded it with
/// WICDecodeMetadataCacheOnDemand. With the CRC whole (its value is not checked) it stays ours.
#[test]
fn png_s3_3410_idat_crc_cut_short_is_wines() {
    let b = include_bytes!("difffuzz_regress/png-s3-3410.png");
    assert_eq!(
        codec::decode_on_demand(Kind::Png, b).map(|_| ()),
        Err(Error::Corrupt)
    );
    assert_eq!(codec::decode(Kind::Png, b).map(|_| ()), Err(Error::Corrupt));
    let mut whole = b.to_vec();
    whole.push(0);
    let f = codec::decode_on_demand(Kind::Png, &whole).expect("decodes");
    assert_eq!((f.info.width, f.info.height), (1, 1));
}

/// Seed-6 case 8935 (both faces, every run): JFIF's APP0 marker mutated to FFA0, a reserved marker
/// (ITU T.81 Table B.1: FF02-FFBF). libjpeg's read_markers treats DHP, EXP, JPGn and RESn as fatal
/// (JERR_UNKNOWN_MARKER), so Wine's CreateDecoderFromStream answers E_FAIL; zune-jpeg skipped the
/// segment and ours decoded one frame. The file is Wine's decoder's now.
#[test]
fn jpeg_s6_8935_reserved_marker_is_wines() {
    let b = include_bytes!("difffuzz_regress/jpeg-s6-8935.jpg");
    assert_eq!(&b[..4], &[0xff, 0xd8, 0xff, 0xa0]);
    assert!(codec::jpegscan::wines(b));
    assert_eq!(
        codec::decode(Kind::Jpeg, b).map(|_| ()),
        Err(Error::Corrupt)
    );
    let mut app0 = b.to_vec();
    app0[3] = 0xe0;
    assert!(
        !codec::jpegscan::wines(&app0),
        "with its APP0 back the file stays ours"
    );
}

/// Reserved and unsupported markers before the first scan are Wine's for every frame type,
/// progressive included (the walk used to stop at a SOF2 and never saw the markers after it).
#[test]
fn jpeg_unknown_markers_before_the_scan_are_wines() {
    let b = include_bytes!("difffuzz_regress/jpeg-s6-8935.jpg");
    let mut good = b.to_vec();
    good[3] = 0xe0;
    let sof = good
        .windows(2)
        .position(|w| w == [0xff, 0xc0])
        .expect("SOF0");
    let mut progressive = good.clone();
    progressive[sof + 1] = 0xc2;
    // a progressive scan with Ss 0 and Se 63 is JERR_BAD_PROGRESSION; a DC
    // scan (Se 0) is one libjpeg takes
    assert!(codec::jpegscan::wines(&progressive));
    let s = progressive
        .windows(2)
        .position(|w| w == [0xff, 0xda])
        .expect("SOS");
    let se = s + 6 + 2 * usize::from(progressive[s + 4]);
    progressive[se] = 0;
    assert!(
        !codec::jpegscan::wines(&progressive),
        "a clean progressive header keeps its route"
    );
    for m in [0x02u8, 0x4f, 0xbf, 0xc8, 0xde, 0xdf, 0xf0, 0xf8, 0xfd] {
        let mut f = good.clone();
        f[2..4].copy_from_slice(&[0xff, m]);
        assert!(codec::jpegscan::wines(&f), "marker {m:02x} after SOI");
        let mut p = progressive.clone();
        p[2..4].copy_from_slice(&[0xff, m]);
        assert!(
            codec::jpegscan::wines(&p),
            "marker {m:02x} in a progressive header"
        );
    }
}

/// Seed-6 case 17925 (unstable on both faces): an ICO whose first entry is a 16x16 8-bit DIB with
/// ClrUsed 16 and pixel indices ranging up to 252, past the 16 palette entries. Without VMMATE_WIC2 both arms decode it with
/// Wine's icoformat.c, whose converter reads uninitialised stack for indices past ClrUsed
/// (converter.c `colors[256]`), so the pixels moved between runs. Ours (VMMATE_WIC2=1) answers
/// colour 0 for such an index, the same bytes on every decode.
#[test]
fn ico_s6_17925_index_past_palette_is_colour_0() {
    let b = include_bytes!("difffuzz_regress/ico-s6-17925.ico");
    let ico = Ico::new(b).expect("directory");
    assert_eq!((ico.entries[0].offset, ico.entries[0].size), (54, 424));
    let (info, px) = ico.frame(b, 0).expect("frame 0 is ours");
    assert_eq!((info.width, info.height, info.fmt), (16, 16, Fmt::Bgra32));
    for _ in 0..3 {
        assert_eq!(ico.frame(b, 0).expect("frame 0").1, px);
    }
    let dib = &b[54..54 + 424];
    let (idx, mask) = (&dib[40 + 64..40 + 64 + 256], &dib[40 + 64 + 256..]);
    let mut past = 0;
    for y in 0..16 {
        let fy = 15 - y;
        for x in 0..16 {
            if idx[fy * 16 + x] < 16 {
                continue;
            }
            past += 1;
            let p = &px[(y * 16 + x) * 4..][..4];
            let masked = mask[fy * 4 + x / 8] >> (7 - x % 8) & 1 != 0;
            assert_eq!(
                p,
                if masked {
                    [0, 0, 0, 0]
                } else {
                    [0, 0, 0, 0xff]
                },
                "pixel {x},{y}"
            );
        }
    }
    assert_eq!(past, 11);
}

/// Seed-6 cases 983, 3627, 14427, 3964, 9098 and 10003 (unstable on both faces): 37x23 RLE8 files
/// whose deltas and end-of-line codes skip 37 to 333 pixels. Wine's ReadRLE8 mallocs the frame and
/// never writes those pixels (bmpdecode.c:483), so they were heap garbage on both arms. Ours
/// (codec/bmp.rs `Rle`, VMMATE_WIC2=1) writes 0 there. The .wine-bgr32 files are Wine 9.0's
/// builtin decoder's CopyPixels on Linux x86_64, one file per process, with every pixel Wine does
/// not write set to 0: those were found by first decoding a copy whose palette entries are all
/// 0x78563412 (a written pixel is an entry, an unwritten one heap). Ours matches Wine on every
/// pixel it writes.
#[test]
fn bmp_rle8_s6_skipped_pixels_are_0_and_the_rest_wines() {
    for (case, b, wine) in [
        (
            983,
            &include_bytes!("difffuzz_regress/bmp-rle8-s6-983.bmp")[..],
            &include_bytes!("difffuzz_regress/bmp-rle8-s6-983.wine-bgr32")[..],
        ),
        (
            3627,
            include_bytes!("difffuzz_regress/bmp-rle8-s6-3627.bmp"),
            include_bytes!("difffuzz_regress/bmp-rle8-s6-3627.wine-bgr32"),
        ),
        (
            14427,
            include_bytes!("difffuzz_regress/bmp-rle8-s6-14427.bmp"),
            include_bytes!("difffuzz_regress/bmp-rle8-s6-14427.wine-bgr32"),
        ),
        (
            3964,
            include_bytes!("difffuzz_regress/bmp-rle8-s6-3964.bmp"),
            include_bytes!("difffuzz_regress/bmp-rle8-s6-3964.wine-bgr32"),
        ),
        (
            9098,
            include_bytes!("difffuzz_regress/bmp-rle8-s6-9098.bmp"),
            include_bytes!("difffuzz_regress/bmp-rle8-s6-9098.wine-bgr32"),
        ),
        (
            10003,
            include_bytes!("difffuzz_regress/bmp-rle8-s6-10003.bmp"),
            include_bytes!("difffuzz_regress/bmp-rle8-s6-10003.wine-bgr32"),
        ),
    ] {
        assert!(codec::bmp::rle(b), "case {case}");
        let f = codec::decode(Kind::Bmp, b).expect("decodes");
        assert_eq!(
            (f.info.width, f.info.height, f.info.fmt),
            (37, 23, Fmt::Bgr32),
            "case {case}"
        );
        let diff: Vec<usize> = (0..37 * 23)
            .filter(|&k| f.pixels[4 * k..4 * k + 4] != wine[4 * k..4 * k + 4])
            .collect();
        assert!(diff.is_empty(), "case {case}: pixels {diff:?}");
        assert_eq!(
            codec::decode(Kind::Bmp, b).expect("again").pixels,
            f.pixels,
            "case {case}"
        );
    }
}

/// Seed-6 case 1632 (arm64ec, unstable): a 37x23 GIF whose EOF code arrives one pixel early. Wine's
/// ungif accepts it without writing the last pixel (ungif.c:643-650) of a malloc'd frame
/// (ungif.c:870), so that pixel was heap garbage on both arms without VMMATE_WIC2. Ours
/// (codec/gif.rs, VMMATE_WIC2=1) leaves it 0, the same on every decode.
#[test]
fn gif_s6_1632_last_pixel_is_0() {
    let b = include_bytes!("difffuzz_regress/gif-s6-1632.gif");
    let g = vmmate_wic::codec::gif::Gif::parse(b).expect("parses");
    let px = &g.frames[0].pixels;
    assert_eq!(px.len(), 37 * 23);
    assert_eq!(px[px.len() - 1], 0);
    for _ in 0..3 {
        assert_eq!(
            &vmmate_wic::codec::gif::Gif::parse(b).expect("again").frames[0].pixels,
            px
        );
    }
}

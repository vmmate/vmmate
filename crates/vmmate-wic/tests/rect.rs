// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! CopyPixels' checks with hostile arguments: every bad rectangle, stride, size or
//! short source row is an error, never a panic (the DLL is panic=abort) or a write past `dst`.

use vmmate_wic::convert::{self, TARGETS};
use vmmate_wic::fmt::{ALL, Fmt};
use vmmate_wic::rect::{self, Converted, Invalid, Rect};

fn rows<'a>(px: &'a [u8], stride: usize) -> impl Fn(usize) -> Option<&'a [u8]> + 'a {
    move |y| px.get(y * stride..)?.get(..stride)
}

#[test]
fn rectangles_outside_or_overflowing_are_invalid() {
    let px = [0u8; 4 * 4 * 4];
    let mut d = [0u8; 256];
    for r in [
        Rect {
            x: -1,
            y: 0,
            w: 1,
            h: 1,
        },
        Rect {
            x: 0,
            y: -1,
            w: 1,
            h: 1,
        },
        Rect {
            x: 0,
            y: 0,
            w: -1,
            h: 1,
        },
        Rect {
            x: 3,
            y: 0,
            w: 2,
            h: 1,
        },
        Rect {
            x: i32::MAX,
            y: 0,
            w: i32::MAX,
            h: 1,
        },
        Rect {
            x: 0,
            y: i32::MAX,
            w: 1,
            h: i32::MAX,
        },
    ] {
        assert_eq!(
            rect::copy_rect(32, rows(&px, 16), 4, 4, Some(r), 16, &mut d),
            Err(Invalid),
            "{r:?}"
        );
        assert_eq!(
            rect::convert_rect(
                Fmt::Bgra32,
                rows(&px, 16),
                4,
                4,
                Fmt::Pbgra32,
                Some(r),
                16,
                &mut d,
                &[]
            ),
            Err(Invalid)
        );
    }
    // a source larger than a WICRect can describe
    assert_eq!(rect::rect_or_full(None, u32::MAX, 1), Err(Invalid));
}

#[test]
fn strides_and_sizes_are_checked_in_64_bits() {
    let px = [0u8; 4 * 4 * 4];
    let mut d = [0u8; 64];
    // stride * (h - 1) wraps in 32 bits
    assert_eq!(
        rect::copy_rect(32, rows(&px, 16), 4, 4, None, 0x8000_0000, &mut d),
        Err(Invalid)
    );
    // stride under a row
    assert_eq!(
        rect::copy_rect(32, rows(&px, 16), 4, 4, None, 15, &mut d),
        Err(Invalid)
    );
    // one byte short
    assert_eq!(
        rect::copy_rect(32, rows(&px, 16), 4, 4, None, 16, &mut d[..63]),
        Err(Invalid)
    );
    assert_eq!(
        rect::copy_rect(32, rows(&px, 16), 4, 4, None, 16, &mut d),
        Ok(())
    );
    // an empty rectangle needs no buffer
    assert_eq!(
        rect::copy_rect(
            32,
            rows(&px, 16),
            4,
            4,
            Some(Rect {
                x: 1,
                y: 1,
                w: 0,
                h: 0
            }),
            0,
            &mut []
        ),
        Ok(())
    );
}

#[test]
fn short_or_missing_source_rows_are_errors() {
    let px = [0u8; 10];
    let mut d = [0u8; 64];
    // the frame says 4x4 BGRA but has 10 bytes
    assert_eq!(
        rect::copy_rect(32, |y| px.get(y * 16..), 4, 4, None, 16, &mut d),
        Err(Invalid)
    );
    assert_eq!(
        rect::convert_rect(
            Fmt::Bgra32,
            |y| px.get(y * 16..),
            4,
            4,
            Fmt::Bgr24,
            None,
            12,
            &mut d,
            &[]
        ),
        Err(Invalid)
    );
    // sub-byte shift reads one byte past the row's start only when it exists
    let one = [0b1010_1010u8];
    let mut o = [0u8; 1];
    assert_eq!(
        rect::copy_rect(
            1,
            |_| Some(&one[..]),
            8,
            1,
            Some(Rect {
                x: 1,
                y: 0,
                w: 7,
                h: 1
            }),
            1,
            &mut o
        ),
        Ok(())
    );
    assert_eq!(o[0], 0b0101_0100);
}

#[test]
fn sub_byte_rectangles_ask_for_a_shifted_copy() {
    let px = [0xffu8; 8];
    let mut d = [0u8; 64];
    let r = Some(Rect {
        x: 1,
        y: 0,
        w: 3,
        h: 2,
    });
    assert_eq!(
        rect::convert_rect(
            Fmt::Indexed4,
            rows(&px, 4),
            8,
            2,
            Fmt::Bgra32,
            r,
            12,
            &mut d,
            &[]
        ),
        Ok(Converted::Unaligned)
    );
    let r = Some(Rect {
        x: 2,
        y: 0,
        w: 3,
        h: 2,
    });
    assert_eq!(
        rect::convert_rect(
            Fmt::Indexed4,
            rows(&px, 4),
            8,
            2,
            Fmt::Bgra32,
            r,
            12,
            &mut d,
            &[]
        ),
        Ok(Converted::Done)
    );
}

#[test]
fn convert_row_refuses_short_buffers_and_unsupported_pairs() {
    let mut tmp = Vec::new();
    for sf in ALL {
        for df in TARGETS {
            let src = vec![0x5au8; 64];
            let mut dst = vec![0u8; 64];
            // 16 pixels: at most 16 * 64 bits = 128 bytes of source, so 64 is short for the wide ones
            let ok = convert::convert_row(sf, &src, df, &mut dst, 16, &[], &mut tmp);
            let fits =
                (16 * sf.bpp() as usize).div_ceil(8) <= 64 && 16 * df.bpp() as usize / 8 <= 64;
            assert_eq!(
                ok,
                fits && (sf == df || convert::supported(sf, df)),
                "{sf:?} -> {df:?}"
            );
        }
    }
    // the reverse direction (into a format that is not a target) is refused, not garbage
    let mut d = [0u8; 8];
    assert!(!convert::convert_row(
        Fmt::Bgra32,
        &[0; 8],
        Fmt::Gray8,
        &mut d,
        2,
        &[],
        &mut tmp
    ));
}

/// Diff-fuzz wic seed 3 cases 7181 and 13538: a damaged PNG (2- and 4-bit palette) is Wine's
/// frame, converted to 24bppBGR by ours over a rectangle that starts inside a byte. Wine's frame
/// fails such a rectangle (copy_pixels: E_FAIL), so ours asks it for whole bytes and shifts; the
/// pixels are those of the whole frame converted and cut, as Windows gives them.
#[test]
fn convert_via_asks_a_sub_byte_source_for_whole_bytes() {
    for (sf, bpp, r, stride) in [
        (
            Fmt::Indexed2,
            2u32,
            Rect {
                x: 23,
                y: 5,
                w: 2,
                h: 8,
            },
            10u32,
        ),
        (
            Fmt::Indexed4,
            4,
            Rect {
                x: 1,
                y: 17,
                w: 4,
                h: 5,
            },
            17,
        ),
        (
            Fmt::Indexed1,
            1,
            Rect {
                x: 13,
                y: 0,
                w: 19,
                h: 23,
            },
            64,
        ),
    ] {
        let (w, h) = (37u32, 23u32);
        let sstride = (w * bpp).div_ceil(8) as usize;
        let px: Vec<u8> = (0..sstride * h as usize)
            .map(|i| (i * 37 + i / 7) as u8)
            .collect();
        let pal: Vec<u32> = (0..1u32 << bpp)
            .map(|i| 0xff00_0000 | i.wrapping_mul(0x0012_3457))
            .collect();
        let mut asked = Vec::new();
        let wine_copy = |q: Rect, s: u32, b: &mut [u8]| -> Result<(), &'static str> {
            asked.push(q);
            if !(q.x as u32 * bpp).is_multiple_of(8) {
                return Err("E_FAIL");
            }
            rect::copy_rect(bpp, rows(&px, sstride), w, h, Some(q), s, b)
                .map_err(|_| "E_INVALIDARG")
        };
        let mut got = vec![0xcdu8; (stride * r.h as u32) as usize];
        rect::convert_via(
            sf,
            w,
            h,
            Fmt::Bgr24,
            Some(r),
            stride,
            &mut got,
            &pal,
            64 << 10,
            wine_copy,
        )
        .unwrap_or_else(|e| panic!("{sf:?}: {e:?}"));
        assert!(
            asked.iter().all(|q| (q.x as u32 * bpp).is_multiple_of(8)),
            "{sf:?}: {asked:?}"
        );
        let fstride = 3 * w as usize;
        let mut full = vec![0u8; fstride * h as usize];
        rect::convert_rect(
            sf,
            rows(&px, sstride),
            w,
            h,
            Fmt::Bgr24,
            None,
            fstride as u32,
            &mut full,
            &pal,
        )
        .unwrap();
        for y in 0..r.h as usize {
            let want = &full[(r.y as usize + y) * fstride + 3 * r.x as usize..][..3 * r.w as usize];
            assert_eq!(
                &got[y * stride as usize..][..3 * r.w as usize],
                want,
                "{sf:?} row {y}"
            );
        }
    }
}

/// A rectangle outside the source is E_INVALIDARG before the source is read, whatever the pair (BP4d
/// diff-fuzz wic seed 74 case 3733: Wine's GIF frame reports 0x23, a 1x1 copy at row 22 to
/// 24bppBGR; Wine's engine converter answers WINCODEC_ERR_UNSUPPORTEDOPERATION for 8bppIndexed to
/// 24bppBGR without looking at the rectangle, Windows' and Wine master's fail the rectangle).
#[test]
fn convert_via_refuses_a_rect_outside_a_zero_width_source_unread() {
    for (w, h, r) in [
        (
            0,
            23,
            Rect {
                x: 0,
                y: 22,
                w: 1,
                h: 1,
            },
        ),
        (
            37,
            0,
            Rect {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
        ),
        (
            37,
            23,
            Rect {
                x: 0,
                y: 23,
                w: 1,
                h: 1,
            },
        ),
    ] {
        let mut d = [0u8; 9];
        let mut asked = false;
        let res = rect::convert_via(
            Fmt::Indexed8,
            w,
            h,
            Fmt::Bgr24,
            Some(r),
            9,
            &mut d,
            &[0x00ff_0000; 256],
            1 << 16,
            |_, _, _| {
                asked = true;
                Ok::<(), u32>(())
            },
        );
        assert_eq!(res, Err(rect::Via::Invalid), "{w}x{h} {r:?}");
        assert!(!asked, "{w}x{h} {r:?}");
        assert_eq!(d, [0u8; 9]);
    }
}

/// A byte-aligned rectangle goes to the source as it is, and the source's own error is its answer.
#[test]
fn convert_via_passes_aligned_rects_and_source_errors() {
    let r = Rect {
        x: 2,
        y: 1,
        w: 3,
        h: 2,
    };
    let mut d = [0u8; 4 * 3 * 2];
    let mut asked = None;
    let res = rect::convert_via(
        Fmt::Gray8,
        8,
        4,
        Fmt::Bgra32,
        Some(r),
        12,
        &mut d,
        &[],
        1 << 16,
        |q, _, _| {
            asked = Some(q);
            Err::<(), _>(0x8000_4005u32)
        },
    );
    assert_eq!(res, Err(rect::Via::Source(0x8000_4005)));
    assert_eq!(
        asked,
        Some(Rect {
            x: 2,
            y: 1,
            w: 3,
            h: 2
        })
    );
}

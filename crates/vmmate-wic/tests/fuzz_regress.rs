// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Inputs the fuzz targets (crates/vmmate-wic/fuzz) found crashing, decoded as the targets decode
//! them: each must return, never panic (the DLL is panic=abort: a panic is the app's crash).

use vmmate_wic::codec::{self, Error, Kind};

fn run(kind: Kind, bytes: &[u8]) -> Result<(), Error> {
    codec::decode_capped(kind, bytes, 4 << 20).map(|_| ())
}

/// wic3 fuzz-jpeg: Y 2x2, Cb 4x1, Cr 1x1 (the second component raises the horizontal maximum):
/// zune-jpeg 0.5.15 gave Y a row stride for 3 MCUs over rows allocated for 2, and its 1x1 IDCT
/// indexed past them. Wine's decoder takes such files.
#[test]
fn jpeg_f56a7eea_sampling_maximum_after_first_component() {
    let b = include_bytes!("fuzz_regress/jpeg-f56a7eea.jpg");
    assert_eq!(run(Kind::Jpeg, b), Err(Error::Unsupported));
}

/// A complete baseline file: SOI, DQT, SOF0 with `samp` per component, one-code DC and AC tables
/// (DC category 0 and EOB, both the code `0`), one interleaved scan of all-zero blocks (2 bits
/// each, so every sample is 128), EOI. `fill` puts `00 FF` after the SOF's FF (zune-jpeg skips
/// fill bytes and zeroes: still a SOF0 to it).
fn header(samp: &[u8], w: u16, h: u16, fill: bool) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    j.extend_from_slice(&[1u8; 64]);
    for class in [0x00u8, 0x10] {
        j.extend_from_slice(&[0xff, 0xc4, 0, 20, class, 1]);
        j.extend_from_slice(&[0u8; 15]);
        j.push(0); // the one symbol: DC category 0 / AC EOB
    }
    j.push(0xff);
    if fill {
        j.extend_from_slice(&[0, 0xff]);
    }
    j.extend_from_slice(&[0xc0, 0, 8 + 3 * samp.len() as u8, 8]);
    j.extend_from_slice(&h.to_be_bytes());
    j.extend_from_slice(&w.to_be_bytes());
    j.push(samp.len() as u8);
    for (n, s) in samp.iter().enumerate() {
        j.extend_from_slice(&[n as u8 + 1, *s, 0]);
    }
    j.extend_from_slice(&[0xff, 0xda, 0, 6 + 2 * samp.len() as u8, samp.len() as u8]);
    for n in 0..samp.len() {
        j.extend_from_slice(&[n as u8 + 1, 0]);
    }
    j.extend_from_slice(&[0, 63, 0]);
    // all-zero bits: far more than the MCUs need (<= 16 blocks per MCU, 2 bits a block)
    let mcus = usize::from(w).div_ceil(8) * usize::from(h).div_ceil(8);
    j.resize(j.len() + mcus * 4 + 16, 0);
    j.extend_from_slice(&[0xff, 0xd9]);
    j
}

#[test]
fn jpeg_sampling_layouts() {
    // the first component holds both maxima: ours
    for s in [
        [0x11, 0x11, 0x11],
        [0x22, 0x11, 0x11],
        [0x21, 0x11, 0x11],
        [0x41, 0x11, 0x11],
        [0x22, 0x21, 0x12],
        [0x13, 0x11, 0x11],
        [0x23, 0x11, 0x13],
    ] {
        // decoded through zune-jpeg, every sample flat 128
        let f = codec::decode_capped(Kind::Jpeg, &header(&s, 37, 23, false), 4 << 20);
        let f = f.unwrap_or_else(|e| panic!("{s:x?}: {e:?}"));
        assert!(
            f.pixels.iter().all(|&p| p.abs_diff(128) <= 1),
            "{s:x?}: not flat"
        );
    }
    // mixed chroma ratios zune-jpeg declines (an error: Wine's), never a panic
    let e = codec::decode_capped(
        Kind::Jpeg,
        &header(&[0x44, 0x22, 0x11], 37, 23, false),
        4 << 20,
    );
    assert!(e.is_err());
    // fractional ratios (zune-jpeg allows a vertical 3; libjpeg refuses them): Wine's
    for s in [[0x13, 0x12, 0x11], [0x23, 0x12, 0x11], [0x14, 0x13, 0x11]] {
        let e = codec::decode_capped(Kind::Jpeg, &header(&s, 37, 23, false), 4 << 20).err();
        assert_eq!(e, Some(Error::Unsupported), "{s:x?}");
    }
    // a later component raises a maximum: Wine's
    for s in [
        [0x11, 0x22, 0x11],
        [0x22, 0x41, 0x11],
        [0x21, 0x12, 0x11],
        [0x12, 0x11, 0x21],
    ] {
        for fill in [false, true] {
            let e = codec::open(Kind::Jpeg, &header(&s, 37, 23, fill)).err();
            assert_eq!(e, Some(Error::Unsupported), "{s:x?} fill {fill} {e:?}");
        }
    }
}

/// A well-formed decoy SOF of the same size cannot vouch for the one zune-jpeg used.
#[test]
fn jpeg_decoy_sof_does_not_hide_a_bad_layout() {
    let good = header(&[0x22, 0x11, 0x11], 37, 23, false);
    let bad = header(&[0x11, 0x22, 0x11], 37, 23, true);
    // decoy inside an APP15 segment zune-jpeg skips, then the real (bad) frame
    let sof = good.iter().position(|w| *w == 0xc0).unwrap() - 1;
    let decoy = &good[sof..sof + 19];
    let mut f = bad[..2].to_vec();
    f.extend_from_slice(&[0xff, 0xef, 0, 2 + decoy.len() as u8]);
    f.extend_from_slice(decoy);
    f.extend_from_slice(&bad[2..]);
    assert_eq!(codec::open(Kind::Jpeg, &f).err(), Some(Error::Unsupported));
}

/// A 2-component frame (zune-jpeg labels it YCbCr) is not decoded as 3 components: Wine's.
#[test]
fn jpeg_two_components_are_wines() {
    let e = codec::open(Kind::Jpeg, &header(&[0x11, 0x11], 37, 23, false)).err();
    assert_eq!(e, Some(Error::Unsupported));
}

/// b11 fuzz-enc: a PackBits run of 128 equal bytes (`1 - 128` overflowed an i8 under debug
/// assertions; release wrapped to the right header byte).
#[test]
fn tiff_packbits_run_of_128() {
    use vmmate_wic::enc::{Image, tiff};
    use vmmate_wic::fmt::Fmt;
    let px = [7u8; 300];
    let img = Image {
        width: 300,
        height: 1,
        fmt: Fmt::Gray8,
        stride: 300,
        pixels: &px,
        palette: None,
        dpi: (0.0, 0.0),
    };
    let out = tiff::encode(&[(
        img,
        tiff::Options {
            compression: 5,
            quality: 0.0,
        },
    )])
    .unwrap();
    assert!(out.windows(4).any(|w| w == [0x81, 7, 0x81, 7]));
}

#[test]
fn gif_1c221db8_short_data_never_touches_the_whole_frame() {
    let b = include_bytes!("fuzz_regress/gif-1c221db8.gif");
    let t = std::time::Instant::now();
    assert!(run(Kind::Gif, b).is_err());
    assert!(t.elapsed().as_millis() < 100, "{:?}", t.elapsed());
}

#[test]
fn ico_9b20fd50_frame_bytes_never_overflow() {
    let b = include_bytes!("fuzz_regress/ico-9b20fd50.ico");
    if let Ok(ico) = vmmate_wic::codec::ico::Ico::new(b) {
        for i in 0..ico.entries.len() {
            let _ = ico.frame_bytes(b, i);
        }
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The JPEG decoder's hardware hook: which files reach it, what it is given,
//! and that a refusal falls back to zune-jpeg. A fake stands in for ImageIO (the real one is
//! tested in crates/vmmate-media `imageio` and under the module harness).

use std::sync::atomic::{AtomicUsize, Ordering};
use vmmate_wic::codec::{self, Error, Kind};
use vmmate_wic::fmt::Fmt;

static CALLS: AtomicUsize = AtomicUsize::new(0);

/// Takes frames at least 100 pixels wide (fills 0x55), refuses the rest.
fn fake(bytes: &[u8], w: u32, h: u32, gray: bool, out: &mut [u8], stride: usize) -> bool {
    CALLS.fetch_add(1, Ordering::SeqCst);
    assert!(bytes.starts_with(&[0xff, 0xd8]));
    let px = if gray { 1 } else { 3 };
    assert_eq!(stride, w as usize * px);
    assert!(out.len() >= stride * (h as usize - 1) + w as usize * px);
    if w < 100 {
        return false;
    }
    out.fill(0x55);
    true
}

fn header(sof: u8, w: u16, h: u16, comps: u8) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    j.extend_from_slice(&[1u8; 64]);
    for class in [0x00u8, 0x10] {
        j.extend_from_slice(&[0xff, 0xc4, 0, 20, class, 1]);
        j.extend_from_slice(&[0u8; 16]);
    }
    j.extend_from_slice(&[0xff, sof, 0, 8 + 3 * comps, 8]);
    j.extend_from_slice(&h.to_be_bytes());
    j.extend_from_slice(&w.to_be_bytes());
    j.push(comps);
    for c in 1..=comps {
        j.extend_from_slice(&[c, 0x11, 0]);
    }
    j.extend_from_slice(&[0xff, 0xda, 0, 6 + 2 * comps, comps]);
    for c in 1..=comps {
        j.extend_from_slice(&[c, 0]);
    }
    j.extend_from_slice(&[0, 63, 0]);
    // scan data libjpeg reads cleanly (a damaged file is Wine's decoder's before the hook is asked:
    // codec/jpeg.rs read_to_eoi, codec/jpegscan.rs): one-symbol tables, two zero bits a block
    let blocks = usize::from(w).div_ceil(8) * usize::from(h).div_ceil(8) * usize::from(comps);
    j.resize(j.len() + (blocks * 2).div_ceil(8), 0);
    j.extend_from_slice(&[0xff, 0xd9]);
    j
}

#[test]
fn hook_takes_sequential_files_and_falls_back() {
    codec::jpeg::set_hw(fake);
    // baseline RGB and gray at 101 pixels wide: the hook decodes (its 0x55 fill: zune-jpeg would
    // decode the flat scan data to gray)
    for (comps, fmt) in [(3u8, Fmt::Bgr24), (1, Fmt::Gray8)] {
        let before = CALLS.load(Ordering::SeqCst);
        let f = codec::decode(Kind::Jpeg, &header(0xc0, 101, 7, comps)).expect("hook decodes");
        assert_eq!(CALLS.load(Ordering::SeqCst), before + 1);
        assert_eq!(f.info.fmt, fmt);
        assert!(f.pixels.iter().all(|&v| v == 0x55));
        // SOF1 (extended sequential) too
        assert!(codec::decode(Kind::Jpeg, &header(0xc1, 101, 7, comps)).is_ok());
    }
    // zune-jpeg's answer for a file without scan data (non-strict: an error or a blank frame),
    // never the hook's 0x55
    let zune = |j: &[u8]| match codec::decode(Kind::Jpeg, j) {
        Ok(f) => assert!(!f.pixels.iter().all(|&v| v == 0x55)),
        Err(e) => assert_eq!(e, Error::Corrupt),
    };
    // progressive: never offered to the hook
    let before = CALLS.load(Ordering::SeqCst);
    zune(&header(0xc2, 101, 7, 3));
    assert_eq!(CALLS.load(Ordering::SeqCst), before);
    // the hook refuses (too small here): zune-jpeg decodes the valid flat scan data
    let f = codec::decode(Kind::Jpeg, &header(0xc0, 99, 7, 3)).expect("zune-jpeg decodes");
    assert!(!f.pixels.iter().all(|&v| v == 0x55));
    assert_eq!(CALLS.load(Ordering::SeqCst), before + 1);
}

#[test]
fn gates() {
    use vmmate_wic::codec::jpeg::HwGate;
    let g = HwGate {
        min_pixels: 2_000_000,
        max_pixels: 20_000_000,
        min_bits_x10: 12,
    };
    // 2048x1536 at 1.66 bits per pixel: taken; at 0.53: not
    assert!(g.takes(2048, 1536, 650_918));
    assert!(!g.takes(2048, 1536, 208_732));
    // the window: 1600x1200 and 6016x6016 stay with zune-jpeg whatever their entropy
    assert!(!g.takes(1600, 1200, 10 << 20));
    assert!(!g.takes(6016, 6016, 100 << 20));
    assert!(g.takes(4000, 3000, 2_819_949));
    // no overflow at the extremes
    assert!(!g.takes(u32::MAX, u32::MAX, usize::MAX));
    assert!(HwGate::from(0).takes(1, 1, 0));
    assert!(!HwGate::from(u64::MAX).takes(u32::MAX, u32::MAX, 0));
}

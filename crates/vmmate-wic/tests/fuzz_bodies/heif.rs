// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The heif fuzz entry point, shared by fuzz_targets/heif.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, Kind, heif};

fn fill(_b: &[u8], w: u32, h: u32, out: &mut [u8], stride: usize) -> bool {
    for y in 0..h as usize {
        out[y * stride..y * stride + w as usize * 4].fill(y as u8);
    }
    true
}

pub fn run(data: &[u8]) {
    heif::set_hw(fill);
    if let Ok(p) = heif::parse(data) {
        let (w, h) = p.size();
        assert!(w > 0 && h > 0 && w <= 65535 && h <= 65535);
        if let Some(r) = &p.icc {
            assert!(r.end <= data.len());
        }
    }
    let _ = codec::decode_capped(Kind::Heif, data, 4 << 20);
}

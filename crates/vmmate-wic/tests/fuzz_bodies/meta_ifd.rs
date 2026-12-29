// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The meta_ifd fuzz entry point, shared by fuzz_targets/meta_ifd.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::meta::{self, Format};

pub fn run(data: &[u8]) {
    // first byte: byte order (bit 0), reader (bits 1-2), start offset (bits 3-7)
    let Some((&sel, rest)) = data.split_first() else {
        return;
    };
    let format = [Format::Ifd, Format::Exif, Format::Gps, Format::App1][usize::from(sel >> 1) & 3];
    let _ = meta::read_at(format, rest, usize::from(sel >> 3), sel & 1 == 0);
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The meta_jpeg fuzz entry point, shared by fuzz_targets/meta_jpeg.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::meta::{self, Format};

pub fn run(data: &[u8]) {
    for (f, r) in meta::jpeg_blocks(data) {
        let block = &data[r];
        let _ = meta::read_at_ex(f, block, 0, true);
        if f == Format::App1 {
            let _ = meta::read(Format::Ifd, block.get(6..).unwrap_or_default(), true);
        }
    }
}

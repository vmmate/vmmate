// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The gif fuzz entry point, shared by fuzz_targets/gif.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, gif::Gif};

pub fn run(data: &[u8]) {
    let Ok(g) = Gif::parse_capped(data, codec::FUZZ_CAP) else {
        return;
    };
    let _ = g.dpi();
    for i in 0..g.frames.len() {
        let _ = g.info(i).map(|f| f.layout());
        let _ = g.frame_palette(i);
        let _ = g.global_palette(i);
    }
}

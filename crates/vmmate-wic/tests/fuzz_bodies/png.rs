// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The png fuzz entry point, shared by fuzz_targets/png.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, Kind};

pub fn run(data: &[u8]) {
    // the frame cap is lowered so a legitimately huge header does not dominate the run
    let _ = codec::decode_capped(Kind::Png, data, codec::FUZZ_CAP);
}

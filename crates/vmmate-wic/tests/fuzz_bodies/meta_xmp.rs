// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The meta_xmp fuzz entry point, shared by fuzz_targets/meta_xmp.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::meta::{self, Format};

pub fn run(data: &[u8]) {
    let _ = meta::read(Format::Xmp, data, true);
}

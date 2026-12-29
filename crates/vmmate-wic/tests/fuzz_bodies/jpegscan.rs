// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The jpegscan fuzz entry point (codec/jpegscan.rs alone: no decode, so millions of runs reach the
// walk's table, scan and restart paths), shared by fuzz_targets/jpegscan.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver).
use vmmate_wic::codec::jpegscan;

pub fn run(data: &[u8]) {
    let _ = jpegscan::wines(data);
}

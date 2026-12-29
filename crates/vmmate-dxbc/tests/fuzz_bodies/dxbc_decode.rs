// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The dxbc_decode fuzz entry point (the SM4/5 token decoder on a bare SHDR/SHEX payload), shared
// by fuzz_targets/dxbc_decode.rs (libFuzzer) and tests/fuzz32.rs (the wine-hosted i686 driver).
use vmmate_dxbc::{program, program_header};

pub fn run(data: &[u8]) {
    let _ = program_header(data);
    let _ = program::decode(data);
}

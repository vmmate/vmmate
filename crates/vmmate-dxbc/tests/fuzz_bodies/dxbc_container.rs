// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The dxbc_container fuzz entry point (DXBC container, signatures, program header and SM4/5
// instruction decoding), shared by fuzz_targets/dxbc_container.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code. Needs fix_dxbc in scope.
use vmmate_dxbc::{Container, program, program_header};

pub fn run(data: &[u8]) {
    // the raw input first (checksum almost always wrong: the early-out paths)
    let _ = Container::parse(data);
    let mut b = data.to_vec();
    fix_dxbc(&mut b);
    let Ok(c) = Container::parse(&b) else {
        return;
    };
    let _ = c.input_signature();
    let _ = c.output_signature();
    if let Some(p) = c.program() {
        let _ = program_header(p);
        let _ = program::decode(p);
    }
}

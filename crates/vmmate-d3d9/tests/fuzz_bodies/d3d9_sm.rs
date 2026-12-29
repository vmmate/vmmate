// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d3d9_sm fuzz entry point (D3D9 SM1-3 token streams: measure, parse, translate both stages,
// then check the DXBC written; input: 16 bytes of variant entropy, then the tokens), shared by
// fuzz_targets/d3d9_sm.rs (libFuzzer) and tests/fuzz32.rs (the wine-hosted i686 driver). Needs
// d3d9_run and tokens in scope.

pub fn run(data: &[u8]) {
    let (e, t) = data.split_at(data.len().min(16));
    d3d9_run(&tokens(t), e);
}

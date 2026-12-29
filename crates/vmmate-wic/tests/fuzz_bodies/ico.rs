// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The ico fuzz entry point, shared by fuzz_targets/ico.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::ico::Ico;

pub fn run(data: &[u8]) {
    let Ok(ico) = Ico::new(data) else {
        return;
    };
    for i in 0..ico.entries.len().min(8) {
        let n = ico.frame_bytes(data, i);
        if let Ok((_, px)) = ico.frame(data, i) {
            assert_eq!(n, Some(px.len() as u64));
        }
    }
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The tiff fuzz entry point, shared by fuzz_targets/tiff.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, Decoder, tiff::Tiff};

pub fn run(data: &[u8]) {
    let Ok(t) = Tiff::new(data) else {
        return;
    };
    for i in 0..t.frame_count().min(8) {
        let Ok(f) = t.frame(i) else {
            continue;
        };
        let Ok((_, size)) = f.info().layout() else {
            continue;
        };
        // the frame cap is lowered so a legitimately huge header does not dominate the run
        if size > codec::FUZZ_CAP {
            continue;
        }
        let mut out = vec![0; size];
        let _ = f.decode_into(&mut out);
        let stride = size / f.info().height.max(1) as usize;
        let mut buf = Vec::new();
        for b in (0..f.bands()).rev().take(4) {
            let n = f.band_height().min(f.info().height as usize - b * f.band_height());
            let _ = f.decode_band(b, &mut buf, &mut out[..n * stride]);
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
// The ogg fuzz entry point, shared by fuzz_targets/ogg.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// A TrackNN.ogg beside the game, as source::frames and Pcm::open read it: the first logical
// stream's end (chain_end), the decoder's checked headers, the stream length from the last page (last_granule) in CD frames, a bounded decode and
// a seek (lewton and ogg are the vendored copies in third_party/, whose overflows are fixed).
use std::io::Cursor;
use vmmate_mcicda::{msf, ogg};

pub fn run(data: &[u8]) {
    let Ok(size) = ogg::chain_end(&mut Cursor::new(data)) else {
        return;
    };
    assert!(size <= data.len() as u64);
    if let Ok(g) = ogg::last_granule(&mut Cursor::new(data), size) {
        assert!(g <= i64::MAX as u64);
        for rate in [8000, 44_100, 192_000, 1, u32::MAX] {
            let _ = msf::samples_to_frames(g, rate);
        }
    }
    let Ok(mut d) = ogg::Decoder::new(Cursor::new(data), size) else {
        return;
    };
    let rate = d.fmt.rate;
    if let Ok(g) = ogg::last_granule(&mut Cursor::new(data), size) {
        let _ = msf::samples_to_frames(g, rate);
    }
    let mut out = vec![0u8; 16 * 1024];
    let mut total = 0;
    while total < 1 << 20 {
        match d.read(&mut out) {
            Ok(0) | Err(_) => break,
            Ok(n) => total += n,
        }
    }
    let _ = d.seek(u64::from(rate));
    let _ = d.read(&mut out);
}

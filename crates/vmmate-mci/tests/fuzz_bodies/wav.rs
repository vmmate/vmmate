// SPDX-License-Identifier: GPL-3.0-or-later
// The wav fuzz entry point, shared by fuzz_targets/wav.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// A RIFF WAVE track beside the game: the header parse over the file's bytes, then what the
// device derives from it (sample frames, CD frames, as source::frames does).
use std::io::Cursor;
use vmmate_mcicda::{msf, wav};

pub fn run(data: &[u8]) {
    let size = data.len() as u64;
    let Ok(w) = wav::parse(&mut Cursor::new(data), size) else {
        return;
    };
    assert!(w.fmt.ok() && w.fmt.block() > 0);
    assert!(
        w.data.saturating_add(w.len) <= size,
        "data chunk past the file"
    );
    assert_eq!(w.len % u64::from(w.fmt.block()), 0);
    let _ = msf::samples_to_frames(w.samples(), w.fmt.rate);
}

// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// The lzx fuzz entry point, shared by fuzz_targets/lzx.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver). Every frame through Lzx::decode_frame; a folder reset (Lzx::reset)
// every 64 frames, as a decoder reused across folders sees.
use vmmate_cabinet::lzx::Lzx;

pub fn run(data: &[u8]) {
    let Some((&w, rest)) = data.split_first() else {
        return;
    };
    let w = 15 + u32::from(w.wrapping_sub(15) % 7);
    let Ok(mut d) = Lzx::new(w) else {
        return;
    };
    let mut i = 0u32;
    crate::frames::frames(rest, |input, out| {
        i += 1;
        if i.is_multiple_of(64) && d.reset(w).is_err() {
            return false;
        }
        d.decode_frame(input, out).is_ok()
    });
}

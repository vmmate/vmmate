// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// The qtm (Quantum) fuzz entry point, shared by fuzz_targets/qtm.rs (libFuzzer) and
// tests/fuzz32.rs.
use vmmate_cabinet::qtm::Quantum;

pub fn run(data: &[u8]) {
    let Some((&w, rest)) = data.split_first() else {
        return;
    };
    let Ok(mut d) = Quantum::new(10 + u32::from(w % 12)) else {
        return;
    };
    crate::frames::frames(rest, |input, out| d.decode_frame(input, out).is_ok());
}

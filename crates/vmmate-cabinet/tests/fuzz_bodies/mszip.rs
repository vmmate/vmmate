// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// The mszip fuzz entry point, shared by fuzz_targets/mszip.rs (libFuzzer) and tests/fuzz32.rs.
use vmmate_cabinet::mszip::MsZip;

pub fn run(data: &[u8]) {
    let Some((_, rest)) = data.split_first() else {
        return;
    };
    let mut d = MsZip::new();
    crate::frames::frames(rest, |input, out| d.decode_frame(input, out).is_ok());
}

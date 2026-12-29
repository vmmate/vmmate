// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
#![no_main]

mod frames {
    include!("../../tests/fuzz_bodies/frames.rs");
}

include!("../../tests/fuzz_bodies/mszip.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

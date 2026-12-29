// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
#![no_main]
#![allow(dead_code)]

include!("../../tests/fuzz_bodies/common.rs");
include!("../../tests/fuzz_bodies/halftone.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    run(data);
});

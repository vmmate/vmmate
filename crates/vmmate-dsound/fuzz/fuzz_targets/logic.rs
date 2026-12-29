// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
#![no_main]

include!("../../tests/fuzz_bodies/logic.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

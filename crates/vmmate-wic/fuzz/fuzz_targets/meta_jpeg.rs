// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
#![no_main]

include!("../../tests/fuzz_bodies/meta_jpeg.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

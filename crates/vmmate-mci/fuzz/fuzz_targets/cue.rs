// SPDX-License-Identifier: GPL-3.0-or-later
#![no_main]

include!("../../tests/fuzz_bodies/cue.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

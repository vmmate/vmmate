// SPDX-License-Identifier: LGPL-2.1-or-later (licenses/COPYING.LGPLv2.1)
#![no_main]

include!("../../tests/fuzz_bodies/audio_resample.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

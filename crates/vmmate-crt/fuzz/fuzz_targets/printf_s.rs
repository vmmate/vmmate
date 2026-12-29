// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| vmmate_crt_fuzz::printf_s(data));

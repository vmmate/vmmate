// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! CopyPixels and the format converter with hostile arguments: random rectangles (negative,
//! past the edge, sub-byte x), strides, buffer sizes and palettes, over frames decoded from the
//! input (PNG/JPEG/BMP) or synthetic rows of every source format (short rows included).
#![no_main]

include!("../../tests/fuzz_bodies/convert.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

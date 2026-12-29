// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
#![no_main]
//! The HEIF box walk and the transform: hostile files through codec::heif::parse
//! and the decoder, a fake hardware hook standing in for ImageIO (it fills the stored picture, so
//! the rotate/mirror copy runs on every accepted file). The frame cap is lowered as for JPEG.

include!("../../tests/fuzz_bodies/heif.rs");

libfuzzer_sys::fuzz_target!(|data: &[u8]| run(data));

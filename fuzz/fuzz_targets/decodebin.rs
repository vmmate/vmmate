//! vmmate-media's decoding parser on AVI and MP4 files under VMMATE_MEDIA_GAPS=1 (codec fill 2:
//! MPEG-4 Part 2 and WMV video handed over by the AVI splitter): the AVI splitter's and the
//! decoding parser's demultiplexing, every packet within the file, the decoder input of each
//! packet, and the decode-order time reorderer. Seeds: crates/vmmate-media/tests/data/tiny-xvid.avi,
//! tiny-dx50-asp.avi, tiny-mp4v.mp4 and tiny-wmv2.avi.
#![no_main]

include!("../../crates/vmmate-media/tests/fuzz_bodies/decodebin.rs");

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| run(data));

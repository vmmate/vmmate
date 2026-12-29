// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The deflate fuzz entry point, shared by fuzz_targets/deflate.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::enc::deflate;

pub fn run(data: &[u8]) {
    let Some((&level, body)) = data.split_first() else { return };
    let z = deflate::zlib(body, level % 10).expect("deflate");
    let opts = zune_inflate::DeflateOptions::default().set_limit(body.len() + 1).set_size_hint(body.len());
    let back = zune_inflate::DeflateDecoder::new_with_options(&z, opts).decode_zlib().expect("inflates");
    assert_eq!(back, body);
    assert!(z.len() <= body.len() + body.len() / 65535 * 5 + 16);
}

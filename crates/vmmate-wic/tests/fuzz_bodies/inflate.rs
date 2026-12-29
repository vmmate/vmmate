// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The inflate fuzz entry point, shared by fuzz_targets/inflate.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver), so both fuzz the same code.

pub fn run(data: &[u8]) {
    // as codec::png inflates IDAT: no checksum, output limit from the first two bytes
    let Some((h, z)) = data.split_first_chunk::<2>() else {
        return;
    };
    let need = usize::from(u16::from_le_bytes(*h)) * 64;
    let opts = zune_inflate::DeflateOptions::default()
        .set_confirm_checksum(false)
        .set_limit(need.saturating_add(1 << 16))
        .set_size_hint(need);
    let _ = zune_inflate::DeflateDecoder::new_with_options(z, opts).decode_zlib();
    let _ = zune_inflate::DeflateDecoder::new_with_options(z, opts).decode_deflate();
}

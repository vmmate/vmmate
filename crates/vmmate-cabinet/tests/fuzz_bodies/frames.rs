// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// Shared by the frame fuzz bodies (lzx, mszip, qtm): input is [window byte] then frames of
// [clen u16][ulen u16][clen bytes], as fdi::decode_block hands them to a decoder.

pub fn frames(rest: &[u8], mut f: impl FnMut(&[u8], &mut [u8]) -> bool) {
    let mut out = vec![0u8; vmmate_cabinet::lzx::FRAME];
    let mut rest = rest;
    let mut n = 0;
    while rest.len() >= 4 && n < 256 {
        let clen = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
        let ulen = 1 + usize::from(u16::from_le_bytes([rest[2], rest[3]])) % vmmate_cabinet::lzx::FRAME;
        rest = &rest[4..];
        let k = clen.min(rest.len());
        if !f(&rest[..k], &mut out[..ulen]) {
            return;
        }
        rest = &rest[k..];
        n += 1;
    }
}

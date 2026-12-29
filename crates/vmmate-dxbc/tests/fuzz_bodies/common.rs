// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// Helpers of the DXBC fuzz entry points, shared by fuzz/src/lib.rs (libFuzzer) and tests/fuzz32.rs
// (the wine-hosted i686 driver).

/// Make a mutated DXBC container reach the parsers behind the checksum: set the header's
/// total size to the buffer length and recompute the checksum. Returns the 16 bytes the
/// checksum field held before (free entropy for choosing translation options).
pub fn fix_dxbc(b: &mut [u8]) -> [u8; 16] {
    let mut old = [0u8; 16];
    if b.len() < 32 || &b[0..4] != b"DXBC" {
        return old;
    }
    old.copy_from_slice(&b[4..20]);
    let len = b.len() as u32;
    b[24..28].copy_from_slice(&len.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&b[20..]);
    b[4..20].copy_from_slice(&sum);
    old
}

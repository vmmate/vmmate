// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-regf/LICENSE)
//! The regf hive format: constants, checksums, name hashing and case folding shared by the reader
//! and the writer. Layouts follow the public specs (M. Suhanov's "Windows registry file format
//! specification", libyal libregf) and the Windows kernel's CM_KEY_NODE / CM_KEY_VALUE /
//! CM_BIG_DATA / CM_KEY_SECURITY.

/// Base block size (the file header); hive bins start right after it.
pub const BASE_BLOCK: usize = 4096;
/// Hive bin granularity.
pub const HBIN_ALIGN: usize = 4096;
/// Hive bin header size.
pub const HBIN_HEADER: usize = 32;
/// The largest value data stored in one cell before big data (db) is used (hive 1.4+).
pub const BIG_DATA_SEGMENT: usize = 16344;
/// Registry key nesting limit (512 levels).
pub const MAX_DEPTH: usize = 512;
/// Longest key name component, in UTF-16 units.
pub const MAX_KEY_NAME: usize = 255;
/// Longest value name, in UTF-16 units.
pub const MAX_VALUE_NAME: usize = 16383;
/// Longest class name, in UTF-16 units (the nk's class length field is 16 bits of bytes).
pub const MAX_CLASS: usize = 32767;
/// Most entries the writer puts in one subkey leaf (lf/lh) before splitting under an ri.
pub const LEAF_MAX: usize = 500;

/// nk flags.
pub const KEY_VOLATILE: u16 = 0x0001;
pub const KEY_HIVE_EXIT: u16 = 0x0002;
pub const KEY_SYM_LINK: u16 = 0x0010;
pub const KEY_COMP_NAME: u16 = 0x0020;
pub const KEY_PREDEF_HANDLE: u16 = 0x0040;
/// nk flags the writer computes itself (never copied from a parsed key).
pub const KEY_FLAGS_COMPUTED: u16 = KEY_COMP_NAME | KEY_VOLATILE | KEY_HIVE_EXIT;
/// vk flags.
pub const VALUE_COMP_NAME: u16 = 0x0001;

/// FILETIME of "now" (100 ns since 1601-01-01 UTC).
#[must_use]
pub fn now_filetime() -> u64 {
    const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() + EPOCH_DIFF_SECS) * 10_000_000 + u64::from(d.subsec_nanos() / 100),
        Err(_) => EPOCH_DIFF_SECS * 10_000_000,
    }
}

/// The base block checksum: XOR of its first 127 dwords, with 0 and -1 avoided.
#[must_use]
pub fn base_checksum(b: &[u8]) -> u32 {
    let mut x = 0u32;
    for c in b.as_chunks::<4>().0.iter().take(127) {
        x ^= u32::from_le_bytes(*c);
    }
    match x {
        0xffff_ffff => 0xffff_fffe,
        0 => 1,
        v => v,
    }
}

/// The registry's upcase of one UTF-16 unit (RtlUpcaseUnicodeChar): single-unit mappings only;
/// a character whose uppercase is several characters or outside the BMP stays as it is.
/// Follow-up (STATE-offreg-rs.md): NT's own l_intl.nls table, which differs for a few newer
/// mappings (Georgian, Cherokee); no compiled-in copy exists in the repo yet.
#[must_use]
pub fn upcase(c: u16) -> u16 {
    if c < 0x80 {
        return if (0x61..=0x7a).contains(&c) {
            c - 0x20
        } else {
            c
        };
    }
    let Some(ch) = char::from_u32(u32::from(c)) else {
        return c; // a surrogate half
    };
    let mut up = ch.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) if (u as u32) <= 0xffff => u as u32 as u16,
        _ => c,
    }
}

/// `name` upcased.
#[must_use]
pub fn upcase_name(name: &[u16]) -> Vec<u16> {
    name.iter().map(|&c| upcase(c)).collect()
}

/// The lh leaf hash of a name: h = h * 37 + upcase(c) over its UTF-16 units.
#[must_use]
pub fn lh_hash(name: &[u16]) -> u32 {
    name.iter().fold(0u32, |h, &c| {
        h.wrapping_mul(37).wrapping_add(u32::from(upcase(c)))
    })
}

/// The lf leaf hint: the first four characters of the name (Latin-1 bytes; 0 for a character
/// above 0xff or past the end).
#[must_use]
pub fn lf_hint(name: &[u16]) -> u32 {
    let mut b = [0u8; 4];
    for (d, &c) in b.iter_mut().zip(name) {
        *d = u8::try_from(c).unwrap_or(0);
    }
    u32::from_le_bytes(b)
}

/// Whether a name is stored compressed (Latin-1, one byte per character).
#[must_use]
pub fn compressible(name: &[u16]) -> bool {
    name.iter().all(|&c| c <= 0xff)
}

/// The format version (1.x) for a file meant for the given Windows version, or None for a version
/// ORSaveHive doesn't take. The accepted ones are those on Microsoft's ORSaveHive page (5.1 to 6.1)
/// and the later releases in Microsoft's "Operating System Version" table (6.2, 6.3 and 10.0).
///
/// All of them get 1.5. In the format specification, section "Base block" lists 1.3 to 1.6 for
/// Windows XP, the oldest release accepted here; sections "Hash leaf" and "Big data" tie name
/// hashes to 1.5 and later and split values over 16344 bytes to 1.4 and later. 1.5 has both and
/// needs nothing from a newer Windows.
#[must_use]
pub fn hive_minor_for_os(major: u32, minor: u32) -> Option<u32> {
    matches!((major, minor), (5, 1 | 2) | (6, 0..=3) | (10, 0)).then_some(5)
}

/// Little-endian readers that never panic (None past the end).
pub trait Le {
    fn u16_at(&self, o: usize) -> Option<u16>;
    fn u32_at(&self, o: usize) -> Option<u32>;
    fn u64_at(&self, o: usize) -> Option<u64>;
    fn i32_at(&self, o: usize) -> Option<i32> {
        self.u32_at(o).map(|v| v as i32)
    }
    fn sub(&self, o: usize, len: usize) -> Option<&[u8]>;
}

impl Le for [u8] {
    fn u16_at(&self, o: usize) -> Option<u16> {
        let b = self.get(o..o.checked_add(2)?)?;
        Some(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32_at(&self, o: usize) -> Option<u32> {
        let b = self.get(o..o.checked_add(4)?)?;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64_at(&self, o: usize) -> Option<u64> {
        let b = self.get(o..o.checked_add(8)?)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Some(u64::from_le_bytes(a))
    }
    fn sub(&self, o: usize, len: usize) -> Option<&[u8]> {
        self.get(o..o.checked_add(len)?)
    }
}

/// Writes `v` at `o` (the writer's own buffers: `o` is always in bounds by construction).
pub fn put_u16(b: &mut [u8], o: usize, v: u16) {
    if let Some(d) = b.get_mut(o..o + 2) {
        d.copy_from_slice(&v.to_le_bytes());
    }
}

pub fn put_u32(b: &mut [u8], o: usize, v: u32) {
    if let Some(d) = b.get_mut(o..o + 4) {
        d.copy_from_slice(&v.to_le_bytes());
    }
}

pub fn put_u64(b: &mut [u8], o: usize, v: u64) {
    if let Some(d) = b.get_mut(o..o + 8) {
        d.copy_from_slice(&v.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn hashes() {
        // libregf's test vector style: lh over upcased units
        assert_eq!(lh_hash(&w("a")), u32::from(b'A'));
        assert_eq!(lh_hash(&w("ab")), u32::from(b'A') * 37 + u32::from(b'B'));
        assert_eq!(lh_hash(&w("REGISTRY")), lh_hash(&w("registry")));
        assert_eq!(lf_hint(&w("Ab")), u32::from_le_bytes([b'A', b'b', 0, 0]));
    }

    #[test]
    fn case_and_versions() {
        assert_eq!(upcase(u16::from(b'z')), u16::from(b'Z'));
        assert_eq!(upcase(0xe9), 0xc9); // é
        assert_eq!(upcase(0xdf), 0xdf); // ß has no single-unit uppercase
        assert_eq!(upcase(0xd800), 0xd800);
        for os in [(5, 1), (5, 2), (6, 0), (6, 1), (6, 2), (6, 3), (10, 0)] {
            assert_eq!(hive_minor_for_os(os.0, os.1), Some(5), "{os:?}");
        }
        for os in [
            (0, 0),
            (4, 0),
            (5, 0),
            (5, 3),
            (6, 4),
            (7, 0),
            (10, 1),
            (11, 0),
        ] {
            assert_eq!(hive_minor_for_os(os.0, os.1), None, "{os:?}");
        }
    }

    #[test]
    fn checksum_edges() {
        let b = [0u8; 512];
        assert_eq!(base_checksum(&b), 1);
        let mut b = [0u8; 512];
        b[..4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        assert_eq!(base_checksum(&b), 0xffff_fffe);
    }
}

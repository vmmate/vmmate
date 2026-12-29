//! The DXBC container as d3dcompiler's blob functions see it: chunks in file order, read without
//! checking the checksum (the compiler's part and reflection functions take what the app passes;
//! only device shader creation verifies it), and written back with a fresh checksum.

/// One chunk: its tag and payload (borrowing the caller's bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub tag: [u8; 4],
    pub data: &'a [u8],
}

/// The fixed header: magic, checksum, version, size, chunk count.
pub const HEADER: usize = 32;

/// Chunk counts above this are corrupt (a real shader has at most a dozen).
const MAX_CHUNKS: usize = 4096;

pub(crate) fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// The chunks of a container, or None when `bytes` is not one: wrong magic, a size field that
/// differs from `bytes.len()`, or a chunk outside the bytes.
pub fn parse(bytes: &[u8]) -> Option<Vec<Chunk<'_>>> {
    if bytes.len() < HEADER || &bytes[..4] != b"DXBC" {
        return None;
    }
    if u32_at(bytes, 24)? as usize != bytes.len() {
        return None;
    }
    let count = u32_at(bytes, 28)? as usize;
    if count > MAX_CHUNKS {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = u32_at(bytes, HEADER + i * 4)? as usize;
        let size = u32_at(bytes, off.checked_add(4)?)? as usize;
        let start = off.checked_add(8)?;
        let data = bytes.get(start..start.checked_add(size)?)?;
        let mut tag = [0u8; 4];
        tag.copy_from_slice(&bytes[off..off + 4]);
        out.push(Chunk { tag, data });
    }
    Some(out)
}

/// The first chunk with one of `tags` (in the order of `tags`: a later format first).
pub fn find<'a>(chunks: &[Chunk<'a>], tags: &[&[u8; 4]]) -> Option<Chunk<'a>> {
    tags.iter()
        .find_map(|t| chunks.iter().find(|c| &c.tag == *t).copied())
}

/// A container of `chunks` in this order, payloads copied verbatim (no padding: d3dcompiler
/// keeps odd-sized debug chunks as they are), checksum computed.
pub fn build(chunks: &[Chunk<'_>]) -> Vec<u8> {
    let header = HEADER + 4 * chunks.len();
    let total = header + chunks.iter().map(|c| 8 + c.data.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"DXBC");
    out.extend_from_slice(&[0u8; 16]);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    let mut off = header;
    for c in chunks {
        out.extend_from_slice(&(off as u32).to_le_bytes());
        off += 8 + c.data.len();
    }
    for c in chunks {
        out.extend_from_slice(&c.tag);
        out.extend_from_slice(&(c.data.len() as u32).to_le_bytes());
        out.extend_from_slice(c.data);
    }
    let sum = vmmate_dxbc::checksum::dxbc(&out[20..]);
    out[4..20].copy_from_slice(&sum);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_checksum() {
        let a = Chunk {
            tag: *b"ISGN",
            data: &[1, 0, 0, 0, 8, 0, 0, 0],
        };
        let b = Chunk {
            tag: *b"SDBG",
            data: &[7, 7, 7],
        };
        let bytes = build(&[a, b]);
        assert_eq!(bytes.len(), 32 + 8 + 16 + 11);
        assert_eq!(parse(&bytes).unwrap(), vec![a, b]);
        assert_eq!(vmmate_dxbc::checksum::dxbc(&bytes[20..]), bytes[4..20]);
        // the strict parser (device creation) accepts what we write
        assert!(vmmate_dxbc::Container::parse(&bytes).is_ok());
    }

    #[test]
    fn rejects_malformed() {
        let bytes = build(&[Chunk {
            tag: *b"RDEF",
            data: &[0; 4],
        }]);
        assert!(parse(&bytes[..bytes.len() - 1]).is_none());
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(parse(&bad).is_none());
        let mut bad = bytes.clone();
        bad[32..36].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert!(parse(&bad).is_none());
        let mut bad = bytes;
        bad[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse(&bad).is_none());
        assert!(parse(&[]).is_none());
    }
}

//! The face cache file, `VMMFACE1` (docs/specs/controller-font-index.md section 4.1): one record
//! per host font file, in list order, with the faces win32u's own OpenType reader would take as
//! small sfnts. All integers little-endian.

use crate::le::{pad4, put32, rd32};

pub const MAGIC: &[u8; 8] = b"VMMFACE1";
/// A cache that would be larger is not written.
pub const MAX_CACHE: usize = 32 << 20;
/// Faces per record at most.
const MAX_FACES: u32 = 256;

/// One host font file of the cache.
pub struct FileRecord<'a> {
    /// The path as listed (absolute).
    pub path: &'a [u8],
    /// `None`: in-process (kind 0). Otherwise the number of faces the file declares and each
    /// face's blob (kind 1).
    pub faces: Option<(u32, Vec<Vec<u8>>)>,
}

/// The cache for these records; `None` when it would exceed [`MAX_CACHE`] or a record cannot be
/// written (a path that is not absolute or holds a NUL, more than 256 faces).
pub fn build(records: &[FileRecord]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put32(&mut out, 0);
    put32(&mut out, u32::try_from(records.len()).ok()?);
    for r in records {
        if r.path.first() != Some(&b'/') || r.path.contains(&0) {
            return None;
        }
        let start = out.len();
        let (kind, declared, blobs): (u32, u32, &[Vec<u8>]) = match &r.faces {
            None => (0, 0, &[]),
            Some((d, b)) => (1, *d, b.as_slice()),
        };
        if blobs.len() > MAX_FACES as usize {
            return None;
        }
        put32(&mut out, 0);
        put32(&mut out, kind);
        put32(&mut out, u32::try_from(blobs.len()).ok()?);
        put32(&mut out, u32::try_from(r.path.len()).ok()?);
        out.extend_from_slice(r.path);
        out.push(0);
        pad4(&mut out);
        for b in blobs {
            put32(&mut out, u32::try_from(b.len()).ok()?);
            put32(&mut out, declared);
            out.extend_from_slice(b);
            pad4(&mut out);
            if out.len() > MAX_CACHE {
                return None;
            }
        }
        let len = u32::try_from(out.len() - start).ok()?;
        out.get_mut(start..start + 4)?
            .copy_from_slice(&len.to_le_bytes());
        if out.len() > MAX_CACHE {
            return None;
        }
    }
    let total = u32::try_from(out.len()).ok()?;
    out.get_mut(8..12)?.copy_from_slice(&total.to_le_bytes());
    Some(out)
}

/// The reader check of section 4.1, which `current` applies before reusing a file.
pub fn valid(b: &[u8]) -> bool {
    check(b).is_some()
}

fn check(b: &[u8]) -> Option<()> {
    if b.len() < 16 || b.len() > MAX_CACHE || b.get(..8)? != MAGIC {
        return None;
    }
    if rd32(b, 8)? as usize != b.len() {
        return None;
    }
    let count = rd32(b, 12)?;
    let mut at = 16usize;
    for _ in 0..count {
        let len = rd32(b, at)? as usize;
        let end = at.checked_add(len)?;
        if !len.is_multiple_of(4) || len < 16 || end > b.len() {
            return None;
        }
        let rec = b.get(at..end)?;
        let kind = rd32(rec, 4)?;
        let faces = rd32(rec, 8)?;
        let plen = rd32(rec, 12)? as usize;
        if kind > 1 || (kind == 0 && faces != 0) || faces > MAX_FACES {
            return None;
        }
        let path = rec.get(16..16usize.checked_add(plen)?)?;
        if path.first() != Some(&b'/') || path.contains(&0) || *rec.get(16 + plen)? != 0 {
            return None;
        }
        let mut f = (16 + plen + 1).next_multiple_of(4);
        for _ in 0..faces {
            let blen = rd32(rec, f)? as usize;
            let declared = rd32(rec, f + 4)?;
            if blen == 0 || declared == 0 || declared > MAX_FACES {
                return None;
            }
            f = f.checked_add(8)?.checked_add(blen)?.next_multiple_of(4);
            if f > rec.len() {
                return None;
            }
        }
        if f != rec.len() {
            return None;
        }
        at = end;
    }
    (at == b.len()).then_some(())
}

// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/win32u/opentype.c
//   Copyright 2020 Rémi Bernon for CodeWeavers
//   Copyright 2014 Aric Stewart for CodeWeavers
// - dlls/win32u/freetype.c
//   Copyright 2001 Huw D M Davies for CodeWeavers.
//   Copyright 2006 Dmitry Timoshkov for CodeWeavers.
//! Which sfnt faces win32u's own OpenType reader takes, moved unchanged
//! from the controller's host face cache (crates/vmmate/src/hostfaces.rs at 04ce0999c) with
//! the font metrics (`fontindex`, originally LGPL, GPL-3.0-or-later since 2026-12-23).
//!
//! `face` parses face `index` as `unix_face_create`'s OpenType branch would (the table directory,
//! `head`, `hhea`, `OS/2`, `name`): whether that reader takes it, refuses it (FreeType's turn),
//! or would read outside the file (the file is left to win32u). Parsing is bounded: every offset
//! is checked against the file.
//!
//! Changes from 04ce0999c: the minimal sfnt (the face's blob) is no longer built here, since the
//! index side builds type 1 blobs itself (font-metrics-helper.md IDX-4); the cache file, the
//! sandbox check and the host list stay with the controller.

/// Font files larger than this are left to win32u (system fonts are < 100 MB).
pub(crate) const MAX_FONT_FILE: u64 = 256 << 20;
/// Bytes of the tables win32u's reader looks at (`sizeof(struct tt_head)`,
/// `sizeof(struct tt_os2_v1)`, `sizeof(struct tt_name_v0)` in win32u/opentype.c).
const HEAD_LEN: u32 = 54;
const OS2_LEN: u32 = 86;
const NAME_MIN: u32 = 18;
/// Name ids win32u enumerates: family, subfamily, full name.
const NAME_IDS: [u16; 3] = [1, 2, 4];

fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        d.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        d.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// One table of a face: offset and length in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Table {
    off: u32,
    len: u32,
}

/// How win32u's `opentype_get_table_ptr` finds a table: the *first* record with the tag;
/// it fails when that record runs past the file (offset + length in 32 bits, as there) or
/// is shorter than `min`. `Err` = the directory itself lies outside the file (win32u would
/// read past the mapping: leave such a file to win32u).
fn find(d: &[u8], sfnt: usize, tag: &[u8; 4], min: u32) -> Result<Option<Table>, ()> {
    let count = be16(d, sfnt + 4).ok_or(())? as usize;
    let dir = sfnt + 12;
    if dir + count * 16 > d.len() {
        return Err(());
    }
    for i in 0..count {
        let r = dir + i * 16;
        if &d[r..r + 4] != tag {
            continue;
        }
        let off = be32(d, r + 8).ok_or(())?;
        let len = be32(d, r + 12).ok_or(())?;
        let Some(end) = off.checked_add(len) else {
            // win32u computes this in 32 bits: a wrapped sum would pass its check and
            // read outside the file.
            return Err(());
        };
        if (d.len() as u64) < end as u64 || len < min {
            return Ok(None);
        }
        return Ok(Some(Table { off, len }));
    }
    Ok(None)
}

/// The face's sfnt offset as `opentype_get_ttc_sfnt_v1` finds it, and the face count.
/// `None`: win32u's reader refuses the face (it would try FreeType).
fn sfnt_offset(d: &[u8], index: u32) -> Result<Option<(usize, u32)>, ()> {
    let Some(tag) = d.get(0..4) else {
        return Ok(None);
    };
    match tag {
        b"ttcf" => {
            if d.len() < 16 {
                return Ok(None);
            }
            let count = be32(d, 8).ok_or(())?;
            if index >= count {
                return Ok(None);
            }
            let at = 12usize + index as usize * 4;
            let off = be32(d, at).ok_or(())?;
            Ok(Some((off as usize, count)))
        }
        [0, 1, 0, 0] | b"OTTO" => Ok(Some((0, 1))),
        _ => Ok(None),
    }
}

/// A face win32u's OpenType reader takes, reduced to what it reads.
#[derive(Debug)]
pub(crate) struct Face {
    pub(crate) num_faces: u32,
    /// Offset of the face's table directory in the file (the font index computes the
    /// face's metrics from the real tables).
    pub(crate) sfnt: usize,
}

/// Parse face `index` like `unix_face_create`'s OpenType branch would: `Ok(Some)` when it
/// would succeed, `Ok(None)` when it would fail (FreeType's turn),
/// `Err` when it would read outside the file.
pub(crate) fn face(d: &[u8], index: u32) -> Result<Option<Face>, ()> {
    let Some((sfnt, count)) = sfnt_offset(d, index)? else {
        return Ok(None);
    };
    if sfnt.checked_add(12).is_none_or(|e| e > d.len()) {
        return Ok(None);
    }
    // opentype_get_ttc_sfnt_v1
    let Some(head) = find(d, sfnt, b"head", 0)? else {
        return Ok(None);
    };
    if find(d, sfnt, b"hhea", 0)?.is_none() {
        return Ok(None);
    }
    let Some(os2) = find(d, sfnt, b"OS/2", OS2_LEN)? else {
        return Ok(None);
    };
    let os2_bytes = &d[os2.off as usize..os2.off as usize + OS2_LEN as usize];
    if &os2_bytes[58..62] == b"Wine" && find(d, sfnt, b"EBSC", 0)?.is_some() {
        return Ok(None);
    }
    if find(d, sfnt, b"EBDT", 0)?.is_some() || find(d, sfnt, b"CBDT", 0)?.is_some() {
        return Ok(None);
    }
    // opentype_get_tt_name_v0
    let Some(name) = find(d, sfnt, b"name", NAME_MIN)? else {
        return Ok(None);
    };
    // opentype_get_properties
    if head.len < HEAD_LEN {
        return Ok(None);
    }
    // the CFF record and the name records still decide the face (an Err leaves the file to win32u)
    find(d, sfnt, b"CFF ", 0)?;
    if names(d, name)?.is_none() {
        return Ok(None);
    }
    Ok(Some(Face {
        num_faces: count,
        sfnt,
    }))
}

/// The `name` table win32u enumerates, keeping only family/subfamily/full-name records
/// (in order, with their platform, encoding, language and bytes). `None`: a format the
/// reader refuses (it then has no names); `Err`: records or strings outside the file
/// (win32u reads them unchecked).
fn names(d: &[u8], t: Table) -> Result<Option<Vec<u8>>, ()> {
    let base = t.off as usize;
    let format = be16(d, base).ok_or(())?;
    if format > 1 {
        return Ok(None);
    }
    let count = be16(d, base + 2).ok_or(())? as usize;
    let strings = base + be16(d, base + 4).ok_or(())? as usize;
    let mut recs: Vec<[u16; 5]> = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    for i in 0..count {
        let r = base + 6 + i * 12;
        let f = |k: usize| be16(d, r + k * 2).ok_or(());
        let (platform, encoding, language, id, len, off) =
            (f(0)?, f(1)?, f(2)?, f(3)?, f(4)?, f(5)?);
        if !NAME_IDS.contains(&id) {
            continue;
        }
        let s = strings + off as usize;
        let bytes = d.get(s..s + len as usize).ok_or(())?;
        recs.push([platform, encoding, language, id, len]);
        data.extend_from_slice(bytes);
        // string offsets are 16-bit: keep every record addressable (else leave it to win32u)
        if data.len() > u16::MAX as usize {
            return Err(());
        }
    }
    let n = recs.len();
    let mut out = Vec::with_capacity(6 + n * 12 + data.len());
    out.extend_from_slice(&format.to_be_bytes());
    out.extend_from_slice(&(n as u16).to_be_bytes());
    out.extend_from_slice(&((6 + n * 12) as u16).to_be_bytes());
    let mut off = 0u16;
    for r in &recs {
        for v in r {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(&off.to_be_bytes());
        off = off.wrapping_add(r[4]);
    }
    out.extend_from_slice(&data);
    // win32u requires the name table to be at least sizeof(struct tt_name_v0) long.
    while out.len() < NAME_MIN as usize {
        out.push(0);
    }
    Ok(Some(out))
}

#[cfg(test)]
/// Faces per collection win32u's reader would visit at most here; more go in-process.
const MAX_FACES: u32 = 256;

#[cfg(test)]
/// What win32u's `AddFontToList` loop would add for a file through its OpenType reader:
/// faces 0, 1, ... while the file reports more. `None`: leave the file to win32u.
pub(crate) fn file_faces(d: &[u8]) -> Option<Vec<Face>> {
    let mut out: Vec<Face> = Vec::new();
    let mut index = 0u32;
    loop {
        let f = face(d, index).ok()??;
        let n = f.num_faces;
        out.push(f);
        index += 1;
        if index >= n {
            return Some(out);
        }
        if index >= MAX_FACES {
            return None;
        }
    }
}

/// A read-only private mapping of a whole file: only the pages the parser touches are read
/// (the host's CJK collections are tens of MB each).
pub(crate) struct Mapped {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapped {
    pub(crate) fn new(file: &std::fs::File, len: usize) -> Option<Self> {
        use std::os::fd::AsRawFd;
        // SAFETY: a fresh read-only private mapping of an open regular file; checked below.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        (ptr != libc::MAP_FAILED).then_some(Self { ptr, len })
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: `len` readable bytes mapped in `new`, alive until drop. A file truncated
        // under the mapping would fault; host font files are system-owned and replaced by
        // rename, not truncated in place.
        unsafe { std::slice::from_raw_parts(self.ptr.cast(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the mapping made in `new`.
        unsafe { libc::munmap(self.ptr, self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let n = tables.len();
        let mut out = vec![0, 1, 0, 0];
        out.extend_from_slice(&(n as u16).to_be_bytes());
        out.extend_from_slice(&[0; 6]);
        let mut off = (12 + n * 16) as u32;
        for (tag, b) in tables {
            out.extend_from_slice(*tag);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&off.to_be_bytes());
            out.extend_from_slice(&(b.len() as u32).to_be_bytes());
            off += b.len() as u32;
        }
        for (_, b) in tables {
            out.extend_from_slice(b);
        }
        out
    }

    fn name_table(recs: &[(u16, u16, u16, u16, &[u8])]) -> Vec<u8> {
        let mut out = vec![0, 0];
        out.extend_from_slice(&(recs.len() as u16).to_be_bytes());
        out.extend_from_slice(&((6 + recs.len() * 12) as u16).to_be_bytes());
        let mut off = 0u16;
        for (p, e, l, id, s) in recs {
            for v in [*p, *e, *l, *id, s.len() as u16, off] {
                out.extend_from_slice(&v.to_be_bytes());
            }
            off += s.len() as u16;
        }
        for r in recs {
            out.extend_from_slice(r.4);
        }
        out
    }

    fn font(extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut os2 = vec![0u8; 96];
        os2[58..62].copy_from_slice(b"Test");
        let name = name_table(&[
            (3, 1, 0x409, 6, b"\0P\0S"),
            (3, 1, 0x409, 1, b"\0F\0a\0m"),
            (1, 0, 0, 2, b"Bold"),
            (3, 1, 0x409, 4, b"\0F\0u\0l\0l"),
        ]);
        let mut t: Vec<(&[u8; 4], Vec<u8>)> = vec![
            (b"head", vec![7u8; 54]),
            (b"hhea", vec![0u8; 36]),
            (b"OS/2", os2),
            (b"name", name),
        ];
        t.extend(extra.iter().cloned());
        sfnt(&t)
    }

    #[test]
    fn refused_like_win32u() {
        // embedded bitmaps, short OS/2, missing hhea: the reader refuses (FreeType's turn)
        assert!(file_faces(&font(&[(b"EBDT", vec![0; 4])])).is_none());
        assert!(file_faces(&font(&[(b"CBDT", vec![0; 4])])).is_none());
        let mut d = font(&[]);
        // OS/2 record (third) length 96 -> 78
        let r = 12 + 2 * 16 + 12;
        d[r..r + 4].copy_from_slice(&78u32.to_be_bytes());
        assert!(file_faces(&d).is_none());
        // a table past the end of the file
        let mut d = font(&[]);
        let r = 12 + 16 + 8;
        d[r..r + 4].copy_from_slice(&0xffff_fff0u32.to_be_bytes());
        assert!(file_faces(&d).is_none());
        // truncated directory, garbage, empty
        assert!(file_faces(&font(&[])[..20]).is_none());
        assert!(file_faces(b"\0\x01\0\0").is_none());
        assert!(file_faces(b"").is_none());
        assert!(file_faces(b"wOFF0000000000000000").is_none());
    }

    #[test]
    fn collections_give_every_face() {
        let f = font(&[]);
        // ttcf with two faces pointing at the same sfnt (offset 20)
        let mut d = b"ttcf".to_vec();
        d.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        d.extend_from_slice(&2u32.to_be_bytes());
        d.extend_from_slice(&20u32.to_be_bytes());
        d.extend_from_slice(&20u32.to_be_bytes());
        // the sfnt's table offsets are relative to the file: shift them by 20
        let mut s = f.clone();
        for i in 0..4 {
            let r = 12 + i * 16 + 8;
            let o = be32(&s, r).unwrap() + 20;
            s[r..r + 4].copy_from_slice(&o.to_be_bytes());
        }
        d.extend_from_slice(&s);
        let faces = file_faces(&d).unwrap();
        assert_eq!(faces.len(), 2);
        assert!(faces.iter().all(|f| f.num_faces == 2));
    }
}

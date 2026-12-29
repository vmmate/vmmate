//! What a person sees of a program in a file manager: its icon (the first `RT_GROUP_ICON`,
//! rebuilt as `.ico` bytes) and its version strings (`ProductName`, `FileDescription`).
//! vmmate's app list and Dock launchers use them (crates/vmmate `apps`).
//!
//! The input is untrusted like every PE here: each read is bounds-checked through [`Pe`],
//! directory walks are capped, and anything malformed is `None`, never a panic.

use crate::image::Pe;

const DIR_RESOURCE: usize = 2;
const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;
/// Entries read per resource directory (real programs have a few hundred at most).
const MAX_ENTRIES: usize = 4096;
/// Icon images kept in one `.ico` (a group has 4-12).
const MAX_IMAGES: usize = 32;
/// Bytes of one icon image (a 256x256 PNG is ~20-200 KB; a 256x256 32-bit DIB 256 KB).
const MAX_IMAGE: usize = 1 << 20;

/// One directory entry: its numeric id (None for a named entry), whether it is a
/// subdirectory, and its offset from the resource section's start.
#[derive(Debug, Clone, Copy)]
struct Entry {
    id: Option<u32>,
    dir: bool,
    off: u32,
}

struct Res<'p, 'a> {
    pe: &'p Pe<'a>,
    rva: u32,
}

impl Res<'_, '_> {
    fn new<'p, 'a>(pe: &'p Pe<'a>) -> Option<Res<'p, 'a>> {
        let d = pe.dir(DIR_RESOURCE)?;
        Some(Res { pe, rva: d.rva })
    }

    fn u16(&self, off: u32) -> Option<u16> {
        self.pe.u16_at(self.rva.checked_add(off)?, "resource").ok()
    }

    fn u32(&self, off: u32) -> Option<u32> {
        self.pe.u32_at(self.rva.checked_add(off)?, "resource").ok()
    }

    fn entries(&self, off: u32) -> Option<Vec<Entry>> {
        let named = self.u16(off.checked_add(12)?)? as usize;
        let ids = self.u16(off.checked_add(14)?)? as usize;
        let n = (named + ids).min(MAX_ENTRIES);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let e = off.checked_add(16 + 8 * i as u32)?;
            let name = self.u32(e)?;
            let target = self.u32(e + 4)?;
            out.push(Entry {
                id: (name & 0x8000_0000 == 0).then_some(name),
                dir: target & 0x8000_0000 != 0,
                off: target & 0x7fff_ffff,
            });
        }
        Some(out)
    }

    /// The first entry of the directory at `off` (its 8 bytes alone), None when it has none.
    fn first_entry(&self, off: u32) -> Option<Entry> {
        let named = self.u16(off.checked_add(12)?)?;
        let ids = self.u16(off.checked_add(14)?)?;
        if named == 0 && ids == 0 {
            return None;
        }
        let e = off.checked_add(16)?;
        let name = self.u32(e)?;
        let target = self.u32(e.checked_add(4)?)?;
        Some(Entry {
            id: (name & 0x8000_0000 == 0).then_some(name),
            dir: target & 0x8000_0000 != 0,
            off: target & 0x7fff_ffff,
        })
    }

    /// The data of a leaf (data entry): its bytes.
    fn data(&self, off: u32, cap: usize) -> Option<&[u8]> {
        let rva = self.u32(off)?;
        let size = self.u32(off.checked_add(4)?)? as usize;
        if size == 0 || size > cap {
            return None;
        }
        self.pe.bytes_at(rva, size, "resource data").ok()
    }

    /// The first language's data under `entry` (a name-level entry).
    fn first_leaf(&self, mut e: Entry, cap: usize) -> Option<&[u8]> {
        // name level → language level → data entry
        for _ in 0..2 {
            if !e.dir {
                break;
            }
            e = self.first_entry(e.off)?;
        }
        if e.dir {
            return None;
        }
        self.data(e.off, cap)
    }

    /// Entries of a resource type (the name level), in directory order.
    fn of_type(&self, ty: u32) -> Option<Vec<Entry>> {
        let t = self
            .entries(0)?
            .into_iter()
            .find(|e| e.id == Some(ty) && e.dir)?;
        self.entries(t.off)
    }

    /// The data of resource `ty` with numeric id `id` (first language).
    fn by_id(&self, ty: u32, id: u32, cap: usize) -> Option<&[u8]> {
        let e = self.of_type(ty)?.into_iter().find(|e| e.id == Some(id))?;
        self.first_leaf(e, cap)
    }
}

/// Leaves [`shown_leaves`] lists at most.
pub const MAX_SHOWN_LEAVES: usize = 256;

/// Where the data a file manager shows is: every `RT_GROUP_ICON`, `RT_ICON` and `RT_VERSION`
/// resource (first language each, in that order and in directory order), as (RVA of its data
/// entry, RVA of its data, size), each at most 1 MiB, at most [`MAX_SHOWN_LEAVES`]. It reads the
/// directory tables and data entries only, never the data: a reader of a PE whose resource section
/// is too large to read whole (a game's data, an installer's payload) reads the tables, then these
/// ranges alone (crates/vmmate `apps::read_pe_resources`).
pub fn shown_leaves(pe: &Pe) -> Vec<(u32, u32, u32)> {
    let mut out = Vec::new();
    let Some(r) = Res::new(pe) else {
        return out;
    };
    // one budget of name entries for the whole walk (each costs at most two 8-byte descents), so
    // a table of directory chains that never reach a leaf stays a few thousand reads
    let mut budget = MAX_ENTRIES;
    for ty in [RT_GROUP_ICON, RT_ICON, RT_VERSION] {
        for mut e in r.of_type(ty).unwrap_or_default() {
            if budget == 0 {
                return out;
            }
            budget -= 1;
            for _ in 0..2 {
                if !e.dir {
                    break;
                }
                match r.first_entry(e.off) {
                    Some(n) => e = n,
                    None => break,
                }
            }
            if e.dir {
                continue;
            }
            let (Some(rva), Some(size)) =
                (r.u32(e.off), e.off.checked_add(4).and_then(|o| r.u32(o)))
            else {
                continue;
            };
            let Some(entry) = r.rva.checked_add(e.off) else {
                continue;
            };
            if size == 0 || size as usize > MAX_IMAGE {
                continue;
            }
            out.push((entry, rva, size));
            if out.len() == MAX_SHOWN_LEAVES {
                return out;
            }
        }
    }
    out
}

/// The program's icon as `.ico` file bytes: the first icon group (the one Explorer shows),
/// with every image of it that is present. None when the program has no icon.
pub fn icon_ico(pe: &Pe) -> Option<Vec<u8>> {
    let r = Res::new(pe)?;
    let groups = r.of_type(RT_GROUP_ICON)?;
    // The first group that yields an image (a broken first group falls through).
    groups
        .into_iter()
        .take(16)
        .find_map(|g| ico_from_group(&r, r.first_leaf(g, 64 * 1024)?))
}

/// The icon a shell `IconLocation` names, as `.ico` bytes: `index` >= 0 is the index-th icon
/// group in directory order, a negative `index` the group whose resource id is -`index`
/// (ExtractIcon's rules). None when there is no such group.
pub fn icon_ico_at(pe: &Pe, index: i32) -> Option<Vec<u8>> {
    let r = Res::new(pe)?;
    let groups = r.of_type(RT_GROUP_ICON)?;
    let g = if index >= 0 {
        *groups.get(index as usize)?
    } else {
        let id = index.unsigned_abs();
        groups.into_iter().find(|g| g.id == Some(id))?
    };
    ico_from_group(&r, r.first_leaf(g, 64 * 1024)?)
}

fn ico_from_group(r: &Res, grp: &[u8]) -> Option<Vec<u8>> {
    if grp.len() < 6 || u16::from_le_bytes([grp[2], grp[3]]) != 1 {
        return None;
    }
    let count = (u16::from_le_bytes([grp[4], grp[5]]) as usize).min(MAX_IMAGES);
    let mut images: Vec<(&[u8], &[u8])> = Vec::new();
    for i in 0..count {
        let e = grp.get(6 + 14 * i..6 + 14 * i + 14)?;
        let id = u16::from_le_bytes([e[12], e[13]]) as u32;
        if let Some(img) = r.by_id(RT_ICON, id, MAX_IMAGE) {
            images.push((&e[..12], img));
        }
    }
    if images.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * images.len();
    for (head, img) in &images {
        out.extend_from_slice(&head[..8]);
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += img.len();
    }
    for (_, img) in &images {
        out.extend_from_slice(img);
    }
    Some(out)
}

/// A version string of the program (`"ProductName"`, `"FileDescription"`, …) from its first
/// `RT_VERSION` resource, trimmed; None when absent or empty.
pub fn version_string(pe: &Pe, key: &str) -> Option<String> {
    let r = Res::new(pe)?;
    let v = r.first_leaf(*r.of_type(RT_VERSION)?.first()?, 64 * 1024)?;
    version_value(v, key)
}

/// Find `key` as a String entry (UTF-16LE key, NUL, padding to 4 bytes) in a VS_VERSIONINFO
/// block and read its value.
pub fn version_value(block: &[u8], key: &str) -> Option<String> {
    let mut pat: Vec<u8> = key.encode_utf16().flat_map(u16::to_le_bytes).collect();
    pat.extend_from_slice(&[0, 0]);
    let mut from = 0;
    while let Some(p) = find(&block[from..], &pat) {
        let at = from + p;
        from = at + 2;
        // A String struct is wLength, wValueLength, wType, then szKey: the key starts 6 bytes
        // after a 4-aligned header, so it sits at 2 mod 4 within the block.
        if at % 4 != 2 || at < 6 {
            continue;
        }
        let vlen = u16::from_le_bytes([block[at - 4], block[at - 3]]) as usize;
        let mut val = (at + pat.len()).next_multiple_of(4);
        let mut units = Vec::new();
        while units.len() < vlen.clamp(1, 512) {
            let Some(b) = block.get(val..val + 2) else {
                break;
            };
            let u = u16::from_le_bytes([b[0], b[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
            val += 2;
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        return (!s.is_empty()).then_some(s);
    }
    None
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// How much of a file [`compact_resources`] reads: `head` bytes for the headers, a resource
/// section of at most `rsrc` bytes whole, and of a larger one its first `tables` bytes (the
/// directory tables) plus the leaves [`shown_leaves`] lists, at most `rsrc` bytes of them.
#[derive(Debug, Clone, Copy)]
pub struct ReadLimits {
    pub head: u64,
    pub rsrc: u64,
    pub tables: u64,
}

/// A small PE holding a file's headers and its resource section alone (every other section
/// without file bytes), read through `read(offset, len)` from a file of `len` bytes: what an app
/// list needs for the icon and version of a program it does not load (crates/vmmate
/// `apps::read_pe_resources`). A section over `lim.rsrc` (a game's data, an installer's
/// payload: ScummVM 2.8.1's is 82 MB) is read in part, each shown leaf appended after the tables
/// and its data entry pointed at the copy, all within the section's own bounds. A leaf whose read
/// fails is left out. None when the file has no resources or is malformed.
pub fn compact_resources(
    len: u64,
    lim: ReadLimits,
    mut read: impl FnMut(u64, u64) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let head = read(0, len.min(lim.head))?;
    let pe = Pe::parse(&head).ok()?;
    let d = pe.dir(DIR_RESOURCE).filter(|d| d.rva != 0 && d.size != 0)?;
    if pe.section_alignment < 0x1000 {
        // Low alignment: the file is laid out as in memory; read up to the resources' end.
        let need = (d.rva as u64).checked_add(d.size as u64)?.min(len);
        return (need <= lim.rsrc.saturating_add(lim.head))
            .then(|| read(0, need))
            .flatten();
    }
    let idx = pe.sections().iter().position(|s| {
        d.rva >= s.virtual_address
            && (d.rva as u64) < s.virtual_address as u64 + s.mapped_size() as u64
    })?;
    let s = pe.sections()[idx];
    let ptr = (s.raw_ptr & !0x1ff) as u64;
    let vcap = (s.mapped_size() as u64).div_ceil(pe.section_alignment as u64)
        * pe.section_alignment as u64;
    let size = (s.raw_size as u64).min(vcap).min(len.saturating_sub(ptr));
    if size == 0 {
        return None;
    }
    if size <= lim.rsrc {
        return compact_pe(&head, &pe, idx, &read(ptr, size)?);
    }
    let mut body = read(ptr, lim.tables.min(size))?;
    let probe = compact_pe(&head, &pe, idx, &body)?;
    let leaves = shown_leaves(&Pe::parse(&probe).ok()?);
    let mut copied = 0u64;
    for (entry, rva, n) in leaves {
        let (Some(e), Some(o)) = (
            entry.checked_sub(s.virtual_address),
            rva.checked_sub(s.virtual_address),
        ) else {
            continue;
        };
        let (e, o, n) = (e as usize, o as u64, n as u64);
        copied += n;
        let at = body.len().next_multiple_of(8);
        // the copy stays within the section (its raw size never passes the original's)
        if e.checked_add(8).is_none_or(|end| end > body.len())
            || o + n > size
            || at as u64 + n > size
            || copied > lim.rsrc
        {
            continue;
        }
        let Ok(new_rva) = u32::try_from(at as u64 + s.virtual_address as u64) else {
            continue;
        };
        let Some(data) = read(ptr + o, n) else {
            continue;
        };
        body.resize(at, 0);
        body.extend_from_slice(&data);
        body[e..e + 4].copy_from_slice(&new_rva.to_le_bytes());
    }
    compact_pe(&head, &pe, idx, &body)
}

/// [`compact_resources`]'s copy: `head` (the file's first bytes, parsed as `pe`) up to its
/// section table, then `body` as section `idx`'s raw bytes, every other section without file
/// bytes.
fn compact_pe(head: &[u8], pe: &Pe, idx: usize, body: &[u8]) -> Option<Vec<u8>> {
    let lfanew = u32::from_le_bytes(head.get(0x3c..0x40)?.try_into().ok()?) as usize;
    let opt_size = u16::from_le_bytes(
        head.get(lfanew.checked_add(20)?..lfanew.checked_add(22)?)?
            .try_into()
            .ok()?,
    ) as usize;
    let table = lfanew + 24 + opt_size;
    let table_end = table.checked_add(40 * pe.sections().len())?;
    // before the clamp, which panics when its low end is above its high end
    if table_end > head.len() {
        return None;
    }
    let hdr_end = (pe.size_of_headers as usize).clamp(table_end, head.len());
    let base = hdr_end.div_ceil(512) * 512;
    let mut out = head[..hdr_end].to_vec();
    out.resize(base, 0);
    out.extend_from_slice(body);
    let size = u32::try_from(body.len()).ok()?;
    let base32 = u32::try_from(base).ok()?;
    for i in 0..pe.sections().len() {
        let e = table + 40 * i;
        let (raw_size, raw_ptr) = if i == idx { (size, base32) } else { (0, 0) };
        out[e + 16..e + 20].copy_from_slice(&raw_size.to_le_bytes());
        out[e + 20..e + 24].copy_from_slice(&raw_ptr.to_le_bytes());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::testpe;

    fn u16s(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    /// A resource section at RVA 0x1000: RT_GROUP_ICON 1 → icons 1 and 2, RT_VERSION 1.
    fn resources(version: &[u8]) -> Vec<u8> {
        // Layout (offsets from the section start):
        // 0x000 root dir: 3 id entries (3, 14, 16)
        // 0x030 type 3 dir: ids 1, 2 → 0x060, 0x078 (language dirs)
        // 0x090 type 14 dir: id 1 → 0x0a8
        // 0x0c0 type 16 dir: id 1 → 0x0d8
        // language dirs at 0x060, 0x078, 0x0a8, 0x0d8: one entry each → data entries 0x100..
        // data entries at 0x100, 0x110, 0x120, 0x130; data from 0x200.
        let mut b = vec![0u8; 0x200];
        let dir = |b: &mut Vec<u8>, off: usize, ents: &[(u32, u32)]| {
            b[off + 14..off + 16].copy_from_slice(&(ents.len() as u16).to_le_bytes());
            for (i, (id, t)) in ents.iter().enumerate() {
                let e = off + 16 + 8 * i;
                b[e..e + 4].copy_from_slice(&id.to_le_bytes());
                b[e + 4..e + 8].copy_from_slice(&t.to_le_bytes());
            }
        };
        const D: u32 = 0x8000_0000;
        dir(&mut b, 0, &[(3, D | 0x30), (14, D | 0x90), (16, D | 0xc0)]);
        dir(&mut b, 0x30, &[(1, D | 0x60), (2, D | 0x78)]);
        dir(&mut b, 0x90, &[(1, D | 0xa8)]);
        dir(&mut b, 0xc0, &[(1, D | 0xd8)]);
        dir(&mut b, 0x60, &[(1033, 0x100)]);
        dir(&mut b, 0x78, &[(1033, 0x110)]);
        dir(&mut b, 0xa8, &[(1033, 0x120)]);
        dir(&mut b, 0xd8, &[(1033, 0x130)]);
        let icon1 = b"\x89PNG-first".to_vec();
        let icon2 = b"DIB-second-image".to_vec();
        let mut grp = vec![0, 0, 1, 0, 2, 0];
        for (id, w, len) in [(1u16, 0u8, icon1.len()), (2, 32, icon2.len())] {
            grp.extend_from_slice(&[w, w, 0, 0, 1, 0, 32, 0]);
            grp.extend_from_slice(&(len as u32).to_le_bytes());
            grp.extend_from_slice(&id.to_le_bytes());
        }
        let mut data_off = 0x200usize;
        for (entry, bytes) in [
            (0x100usize, &icon1),
            (0x110, &icon2),
            (0x120, &grp),
            (0x130, &version.to_vec()),
        ] {
            let rva = 0x1000 + data_off as u32;
            b[entry..entry + 4].copy_from_slice(&rva.to_le_bytes());
            b[entry + 4..entry + 8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            b.resize(data_off, 0);
            b.extend_from_slice(bytes);
            data_off = b.len().next_multiple_of(8);
        }
        b
    }

    /// A VS_VERSIONINFO-like block with one String entry `key` = `value`.
    fn version(key: &str, value: &str) -> Vec<u8> {
        let mut v = vec![0u8; 0x40]; // header and other junk before the string table
        let k = u16s(key);
        let val = u16s(value);
        // String: wLength, wValueLength (chars incl. NUL), wType, szKey, pad, value
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&((value.encode_utf16().count() + 1) as u16).to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&k);
        v.extend_from_slice(&[0, 0]);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
        v.extend_from_slice(&val);
        v.extend_from_slice(&[0, 0, 0, 0]);
        v
    }

    #[test]
    fn icon_group_becomes_an_ico_file() {
        let body = resources(&version("ProductName", "Seven Zip"));
        let img = testpe::build(true, false, &[(2, 0x1000, body.len() as u32)], &body);
        let pe = Pe::parse(&img).unwrap();
        let ico = icon_ico(&pe).expect("icon");
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);
        // first entry: 256 (0) wide, 10 bytes at offset 6 + 32
        assert_eq!(ico[6], 0);
        assert_eq!(u32::from_le_bytes(ico[14..18].try_into().unwrap()), 10);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 38);
        assert_eq!(&ico[38..48], b"\x89PNG-first");
        assert_eq!(&ico[48..], b"DIB-second-image");
        assert_eq!(
            version_string(&pe, "ProductName").as_deref(),
            Some("Seven Zip")
        );
        assert_eq!(version_string(&pe, "FileDescription"), None);
    }

    /// The leaves are found from the tables alone: a copy whose data bytes are zero lists the
    /// same ranges, and with those ranges copied back it gives the same icon and version.
    #[test]
    fn shown_leaves_come_from_the_tables_alone() {
        let body = resources(&version("ProductName", "Seven Zip"));
        let full = testpe::build(true, false, &[(2, 0x1000, body.len() as u32)], &body);
        let pe = Pe::parse(&full).unwrap();
        let leaves = shown_leaves(&pe);
        // group, two icons, version; each data entry's own RVA first
        assert_eq!(leaves.len(), 4);
        assert_eq!(leaves[0].0, 0x1000 + 0x120);
        assert_eq!(leaves[1].0, 0x1000 + 0x100);
        assert_eq!(leaves[3].0, 0x1000 + 0x130);
        let mut tables = body.clone();
        tables[0x200..].fill(0);
        let img = testpe::build(true, false, &[(2, 0x1000, tables.len() as u32)], &tables);
        let bare = Pe::parse(&img).unwrap();
        assert_eq!(shown_leaves(&bare), leaves);
        assert!(icon_ico(&bare).is_none(), "no data, no icon");
        for (_, rva, size) in &leaves {
            let o = (*rva - 0x1000) as usize;
            tables[o..o + *size as usize].copy_from_slice(&body[o..o + *size as usize]);
        }
        let img = testpe::build(true, false, &[(2, 0x1000, tables.len() as u32)], &tables);
        let back = Pe::parse(&img).unwrap();
        assert_eq!(icon_ico(&back), icon_ico(&pe));
        assert_eq!(
            version_string(&back, "ProductName").as_deref(),
            Some("Seven Zip")
        );
        // garbage tables list nothing
        let junk = vec![0xffu8; 0x100];
        let img = testpe::build(true, false, &[(2, 0x1000, 0x100)], &junk);
        assert!(shown_leaves(&Pe::parse(&img).unwrap()).is_empty());
    }

    /// A section over the limit: its tables, then only the shown leaves, read; a leaf whose read
    /// fails is left out and the rest kept.
    #[test]
    fn a_big_section_is_read_in_part() {
        let mut body = resources(&version("ProductName", "Seven Zip"));
        let at = 0x3000usize;
        body.resize(at + 0x1000, 0);
        for (k, entry) in [0x100usize, 0x110, 0x120, 0x130].into_iter().enumerate() {
            let rva = u32::from_le_bytes(body[entry..entry + 4].try_into().unwrap());
            let n = u32::from_le_bytes(body[entry + 4..entry + 8].try_into().unwrap()) as usize;
            let (old, new) = ((rva - 0x1000) as usize, at + k * 0x400);
            let data = body[old..old + n].to_vec();
            body[old..old + n].fill(0);
            body[new..new + n].copy_from_slice(&data);
            body[entry..entry + 4].copy_from_slice(&(0x1000 + new as u32).to_le_bytes());
        }
        let file = testpe::build(true, false, &[(2, 0x1000, body.len() as u32)], &body);
        let full = Pe::parse(&file).unwrap();
        assert!(icon_ico(&full).is_some());
        let read = |o: u64, n: u64| file.get(o as usize..(o + n) as usize).map(<[u8]>::to_vec);
        let lim = ReadLimits {
            head: 0x200,
            rsrc: 0x1000,
            tables: 0x200,
        };
        let mut bytes = 0;
        let c = compact_resources(file.len() as u64, lim, |o, n| {
            bytes += n;
            read(o, n)
        })
        .unwrap();
        assert!(bytes < 0x1000, "{bytes} bytes read");
        let pe = Pe::parse(&c).unwrap();
        assert_eq!(icon_ico(&pe), icon_ico(&full));
        assert_eq!(
            version_string(&pe, "ProductName").as_deref(),
            Some("Seven Zip")
        );
        let version_at = (0x200 + at + 3 * 0x400) as u64;
        let c = compact_resources(file.len() as u64, lim, |o, n| {
            (o != version_at).then(|| read(o, n)).flatten()
        })
        .unwrap();
        let pe = Pe::parse(&c).unwrap();
        assert_eq!(icon_ico(&pe), icon_ico(&full));
        assert!(version_string(&pe, "ProductName").is_none());
        // under the limit: the section is read whole
        let whole = ReadLimits {
            rsrc: 1 << 20,
            ..lim
        };
        let c = compact_resources(file.len() as u64, whole, read).unwrap();
        assert_eq!(icon_ico(&Pe::parse(&c).unwrap()), icon_ico(&full));
    }

    /// Name entries whose language level is a directory chain never reach a leaf, so the leaf
    /// cap never stops the walk: one entry budget and 8-byte descents keep it short.
    #[test]
    fn directory_chains_cost_a_bounded_walk() {
        const D: u32 = 0x8000_0000;
        let n = MAX_ENTRIES;
        let (t, c) = (0x40usize, 0x40 + 16 + 8 * MAX_ENTRIES);
        let mut b = vec![0u8; c + 16 + 8 * n];
        let mut dir = |off: usize, ents: &[(u32, u32)]| {
            b[off + 14..off + 16].copy_from_slice(&(ents.len() as u16).to_le_bytes());
            for (i, (id, to)) in ents.iter().enumerate() {
                let e = off + 16 + 8 * i;
                b[e..e + 4].copy_from_slice(&id.to_le_bytes());
                b[e + 4..e + 8].copy_from_slice(&to.to_le_bytes());
            }
        };
        let to_t = D | t as u32;
        dir(0, &[(3, to_t), (14, to_t), (16, to_t)]);
        let names: Vec<(u32, u32)> = (0..n as u32).map(|i| (i, D | c as u32)).collect();
        dir(t, &names);
        dir(c, &vec![(0, D | c as u32); n]);
        let img = testpe::build(true, false, &[(2, 0x1000, b.len() as u32)], &b);
        let pe = Pe::parse(&img).unwrap();
        let start = std::time::Instant::now();
        assert!(shown_leaves(&pe).is_empty());
        assert!(icon_ico(&pe).is_none());
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn no_resources_or_garbage_is_none() {
        let img = testpe::build(true, false, &[], &[0u8; 16]);
        let pe = Pe::parse(&img).unwrap();
        assert!(icon_ico(&pe).is_none());
        assert!(version_string(&pe, "ProductName").is_none());
        // a resource directory pointing at nonsense
        let body = vec![0xffu8; 0x100];
        let img = testpe::build(true, false, &[(2, 0x1000, 0x100)], &body);
        let pe = Pe::parse(&img).unwrap();
        assert!(icon_ico(&pe).is_none());
        assert!(version_value(&[0u8; 3], "X").is_none());
    }

    #[test]
    fn version_value_needs_the_string_alignment() {
        let v = version("FileDescription", "PuTTY SSH client");
        assert_eq!(
            version_value(&v, "FileDescription").as_deref(),
            Some("PuTTY SSH client")
        );
        // the same bytes one off the alignment are not a key
        let mut shifted = vec![0u8];
        shifted.extend_from_slice(&v);
        assert_eq!(version_value(&shifted, "FileDescription"), None);
    }
}

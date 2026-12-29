//! The file version of a PE image (VS_FIXEDFILEINFO in its RT_VERSION resource), read from the
//! file's bytes without loading it, so any machine (ARM64X, ARM64EC, x64, i386) answers the same
//! from any process. Every offset is checked against what was read.

/// Reads `len` bytes at `off` (fewer at the end of the file); None on an I/O error.
pub trait ReadAt {
    fn read_at(&mut self, off: u64, len: usize) -> Option<Vec<u8>>;
}

impl ReadAt for &[u8] {
    fn read_at(&mut self, off: u64, len: usize) -> Option<Vec<u8>> {
        let start = usize::try_from(off).ok()?.min(self.len());
        let end = start.saturating_add(len).min(self.len());
        Some(self[start..end].to_vec())
    }
}

/// The largest single read (a directory's id entries or the version block).
pub const MAX_READ: usize = 512 << 10;
const RT_VERSION: u32 = 16;
const FIXED_SIGNATURE: u32 = 0xFEEF_04BD;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// `dwFileVersionMS << 32 | dwFileVersionLS` of the image behind `r`, None when it is not a PE
/// image or has no well-formed version resource.
pub fn file_version(r: &mut impl ReadAt) -> Option<u64> {
    let dos = read_exact(r, 0, 64)?;
    if dos.get(..2)? != b"MZ" {
        return None;
    }
    let nt = u64::from(u32_at(&dos, 0x3c)?);
    let head = read_exact(r, nt, 24)?;
    if head.get(..4)? != b"PE\0\0" {
        return None;
    }
    let sections = usize::from(u16_at(&head, 6)?);
    let opt_size = u16_at(&head, 20)?;
    let opt = read_exact(r, nt.checked_add(24)?, usize::from(opt_size))?;
    let (count_at, dirs_at) = match u16_at(&opt, 0)? {
        0x10b => (92, 96),
        0x20b => (108, 112),
        _ => return None,
    };
    if u32_at(&opt, count_at)? <= 2 {
        return None;
    }
    let rsrc_rva = u32_at(&opt, dirs_at + 16)?;
    if rsrc_rva == 0 {
        return None;
    }
    let table_at = nt.checked_add(24)?.checked_add(u64::from(opt_size))?;
    let table = read_exact(r, table_at, sections.checked_mul(40)?)?;
    let (va, raw_off, raw_len) = (0..sections).find_map(|i| {
        let s = table.get(i * 40..i * 40 + 40)?;
        let vsize = u32_at(s, 8)?;
        let va = u32_at(s, 12)?;
        let raw_size = u32_at(s, 16)?;
        let raw_off = u32_at(s, 20)?;
        let size = vsize.max(raw_size);
        let inside = rsrc_rva.checked_sub(va).is_some_and(|d| d < size);
        inside.then_some((va, raw_off, raw_size.min(size)))
    })?;
    let mut sec = Section {
        r,
        base: u64::from(raw_off),
        len: u64::from(raw_len),
    };
    sec.version(u64::from(rsrc_rva - va), va)
}

/// `len` bytes at `off`, None on a short read.
fn read_exact(r: &mut impl ReadAt, off: u64, len: usize) -> Option<Vec<u8>> {
    r.read_at(off, len).filter(|v| v.len() == len)
}

/// The resource section's raw data in the file, read a few bytes at a time (only the directory
/// entries on the RT_VERSION path and the version block itself; never the whole section). Offsets
/// are 64-bit and checked, so no address arithmetic wraps on i386.
struct Section<'r, R: ReadAt> {
    r: &'r mut R,
    base: u64,
    len: u64,
}

impl<R: ReadAt> Section<'_, R> {
    fn read(&mut self, off: u64, len: usize) -> Option<Vec<u8>> {
        if off.checked_add(len as u64)? > self.len {
            return None;
        }
        read_exact(self.r, self.base.checked_add(off)?, len)
    }

    /// The offset field of the first id entry of the directory at `dir` whose id is `want` (any
    /// id when None). Named entries come first and are skipped.
    fn entry(&mut self, dir: u64, want: Option<u32>) -> Option<u32> {
        let head = self.read(dir, 16)?;
        let named = u64::from(u16_at(&head, 12)?);
        let ids = u64::from(u16_at(&head, 14)?);
        let first = dir.checked_add(16)?.checked_add(named.checked_mul(8)?)?;
        // ids ≤ 65535 entries of 8 bytes: one read of at most 512 KiB, bounded by the section
        let n = usize::try_from(ids.checked_mul(8)?).ok()?.min(MAX_READ);
        let list = self.read(first, n - n % 8)?;
        list.as_chunks::<8>().0.iter().find_map(|e| {
            let id = u32_at(e, 0)?;
            let off = u32_at(e, 4)?;
            want.is_none_or(|w| w == id).then_some(off)
        })
    }

    fn version(&mut self, root: u64, va: u32) -> Option<u64> {
        let sub = |off: u32| -> Option<u64> {
            (off & 0x8000_0000 != 0).then(|| root.checked_add(u64::from(off & 0x7fff_ffff)))?
        };
        let e = self.entry(root, Some(RT_VERSION))?;
        let types = sub(e)?;
        let e = self.entry(types, None)?;
        let langs = sub(e)?;
        let leaf = self.entry(langs, None)?;
        if leaf & 0x8000_0000 != 0 {
            return None;
        }
        let data = self.read(root.checked_add(u64::from(leaf))?, 8)?;
        let data_rva = u32_at(&data, 0)?;
        let size = usize::try_from(u32_at(&data, 4)?)
            .ok()?
            .min(usize::from(u16::MAX));
        let start = u64::from(data_rva.checked_sub(va)?);
        fixed_version(&self.read(start, size)?)
    }
}

/// VS_VERSIONINFO's VS_FIXEDFILEINFO: the header (wLength, wValueLength, wType), the key
/// "VS_VERSION_INFO" with its NUL, padding to 4, then the value with its signature.
pub fn fixed_version(info: &[u8]) -> Option<u64> {
    let len = usize::from(u16_at(info, 0)?).min(info.len());
    let info = &info[..len];
    if usize::from(u16_at(info, 2)?) < 52 {
        return None;
    }
    let key: Vec<u8> = "VS_VERSION_INFO\0"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    if info.get(6..6 + key.len())? != key.as_slice() {
        return None;
    }
    let value = (6 + key.len() + 3) & !3;
    if u32_at(info, value)? != FIXED_SIGNATURE {
        return None;
    }
    let ms = u32_at(info, value + 8)?;
    let ls = u32_at(info, value + 12)?;
    Some(u64::from(ms) << 32 | u64::from(ls))
}

/// A minimal PE image with a version resource (tests here, in `win`'s and in the simulation).
#[cfg(test)]
pub(crate) fn synth_pe(pe32_plus: bool, machine: u16, ms: u32, ls: u32) -> Vec<u8> {
    let mut v = vec![0u8; 0x400];
    v[0..2].copy_from_slice(b"MZ");
    v[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    v[0x80..0x84].copy_from_slice(b"PE\0\0");
    v[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
    v[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
    let opt_size: u16 = if pe32_plus { 240 } else { 224 };
    v[0x94..0x96].copy_from_slice(&opt_size.to_le_bytes());
    let opt = 0x98;
    v[opt..opt + 2].copy_from_slice(&(if pe32_plus { 0x20bu16 } else { 0x10b }).to_le_bytes());
    let (count_at, dirs_at) = if pe32_plus { (108, 112) } else { (92, 96) };
    v[opt + count_at..opt + count_at + 4].copy_from_slice(&16u32.to_le_bytes());
    let rva = 0x2000u32;
    v[opt + dirs_at + 16..opt + dirs_at + 20].copy_from_slice(&rva.to_le_bytes());
    let sec = opt + usize::from(opt_size);
    v[sec..sec + 5].copy_from_slice(b".rsrc");
    let raw_off = 0x200u32;
    let mut rsrc = vec![0u8; 0x60];
    // root: one id entry (RT_VERSION) -> dir at 0x18
    rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
    rsrc[16..20].copy_from_slice(&16u32.to_le_bytes());
    rsrc[20..24].copy_from_slice(&(0x8000_0018u32).to_le_bytes());
    // names: one id entry (1) -> dir at 0x30
    rsrc[0x18 + 14..0x18 + 16].copy_from_slice(&1u16.to_le_bytes());
    rsrc[0x28..0x2c].copy_from_slice(&1u32.to_le_bytes());
    rsrc[0x2c..0x30].copy_from_slice(&(0x8000_0030u32).to_le_bytes());
    // languages: one id entry (0x409) -> data entry at 0x48
    rsrc[0x30 + 14..0x30 + 16].copy_from_slice(&1u16.to_le_bytes());
    rsrc[0x40..0x44].copy_from_slice(&0x409u32.to_le_bytes());
    rsrc[0x44..0x48].copy_from_slice(&0x48u32.to_le_bytes());
    let mut info = vec![];
    info.extend_from_slice(&0u16.to_le_bytes());
    info.extend_from_slice(&52u16.to_le_bytes());
    info.extend_from_slice(&0u16.to_le_bytes());
    info.extend(
        "VS_VERSION_INFO\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes),
    );
    while info.len() % 4 != 0 {
        info.push(0);
    }
    for d in [
        FIXED_SIGNATURE,
        0x1_0000,
        ms,
        ls,
        ms,
        ls,
        0x3f,
        0,
        4,
        2,
        0,
        0,
        0,
    ] {
        info.extend_from_slice(&d.to_le_bytes());
    }
    let total = u16::try_from(info.len()).unwrap();
    info[0..2].copy_from_slice(&total.to_le_bytes());
    rsrc[0x48..0x4c].copy_from_slice(&(rva + 0x60).to_le_bytes());
    rsrc[0x4c..0x50].copy_from_slice(&u32::from(total).to_le_bytes());
    rsrc.extend_from_slice(&info);
    let size = u32::try_from(rsrc.len()).unwrap();
    v[sec + 8..sec + 12].copy_from_slice(&size.to_le_bytes());
    v[sec + 12..sec + 16].copy_from_slice(&rva.to_le_bytes());
    v[sec + 16..sec + 20].copy_from_slice(&size.to_le_bytes());
    v[sec + 20..sec + 24].copy_from_slice(&raw_off.to_le_bytes());
    v.truncate(raw_off as usize);
    v.extend_from_slice(&rsrc);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const AMD64: u16 = 0x8664;
    const ARM64: u16 = 0xaa64;
    const I386: u16 = 0x14c;

    #[test]
    fn reads_the_fixed_version_of_every_machine() {
        let v1451 = (14u32 << 16 | 51, 36247u32 << 16);
        for (plus, machine) in [(true, AMD64), (true, ARM64), (false, I386)] {
            let img = synth_pe(plus, machine, v1451.0, v1451.1);
            assert_eq!(
                file_version(&mut img.as_slice()),
                Some(u64::from(v1451.0) << 32 | u64::from(v1451.1)),
                "{machine:#x}"
            );
        }
    }

    #[test]
    fn refuses_what_is_not_a_versioned_image() {
        assert_eq!(file_version(&mut &b""[..]), None);
        assert_eq!(file_version(&mut &b"MZ"[..]), None);
        let good = synth_pe(true, AMD64, 1, 2);
        let mut bad = good.clone();
        bad[0x80] = b'X';
        assert_eq!(file_version(&mut bad.as_slice()), None, "no PE signature");
        let mut bad = good.clone();
        bad[0x98] = 0x0c;
        bad[0x99] = 0x02;
        assert_eq!(
            file_version(&mut bad.as_slice()),
            None,
            "unknown optional header magic"
        );
        // the signature of VS_FIXEDFILEINFO
        let sig = good
            .windows(4)
            .position(|w| w == FIXED_SIGNATURE.to_le_bytes())
            .unwrap();
        let mut bad = good.clone();
        bad[sig] ^= 1;
        assert_eq!(
            file_version(&mut bad.as_slice()),
            None,
            "fixed info signature"
        );
        // no RT_VERSION type
        let mut bad = good.clone();
        bad[0x200 + 16] = 3;
        assert_eq!(file_version(&mut bad.as_slice()), None, "no version type");
        // every truncation and every single-byte corruption ends in a value or None, never a panic
        for n in 0..good.len() {
            let _ = file_version(&mut &good[..n]);
        }
        for i in 0..good.len() {
            for x in [0x00, 0xff, 0x80] {
                let mut b = good.clone();
                b[i] = x;
                let _ = file_version(&mut b.as_slice());
            }
        }
    }

    /// Counts what a walk reads.
    struct Counting<'a> {
        b: &'a [u8],
        reads: usize,
        bytes: usize,
        largest: usize,
    }

    impl ReadAt for Counting<'_> {
        fn read_at(&mut self, off: u64, len: usize) -> Option<Vec<u8>> {
            self.reads += 1;
            self.bytes += len;
            self.largest = self.largest.max(len);
            let mut b = self.b;
            b.read_at(off, len)
        }
    }

    #[test]
    fn the_walk_reads_a_few_small_pieces_not_the_section() {
        let mut img = synth_pe(true, AMD64, 7, 8);
        // a 16 MiB resource section on paper: the walk must not read it
        let sec = 0x98 + 240;
        img[sec + 8..sec + 12].copy_from_slice(&(16u32 << 20).to_le_bytes());
        img[sec + 16..sec + 20].copy_from_slice(&(16u32 << 20).to_le_bytes());
        img.resize(0x200 + (16 << 20), 0);
        let mut c = Counting {
            b: &img,
            reads: 0,
            bytes: 0,
            largest: 0,
        };
        assert_eq!(file_version(&mut c), Some(7 << 32 | 8));
        assert!(c.reads <= 12, "{} reads", c.reads);
        assert!(c.largest <= 512, "largest read {}", c.largest);
        assert!(c.bytes <= 2048, "{} bytes", c.bytes);
    }

    #[test]
    fn offsets_near_4_gib_do_not_wrap() {
        let mut img = synth_pe(false, I386, 1, 2);
        let sec = 0x98 + 224;
        // the resource directory 4 GiB - 16 into a section that claims 4 GiB of virtual size
        let rva = 0xffff_fff0u32;
        img[0x98 + 96 + 16..0x98 + 96 + 20].copy_from_slice(&rva.to_le_bytes());
        img[sec + 8..sec + 12].copy_from_slice(&u32::MAX.to_le_bytes());
        img[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        assert_eq!(file_version(&mut img.as_slice()), None);
        // a subdirectory offset that would wrap a 32-bit root + offset
        let mut img = synth_pe(false, I386, 1, 2);
        img[0x200 + 20..0x200 + 24].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        assert_eq!(file_version(&mut img.as_slice()), None);
        // a data entry whose RVA is below the section
        let mut img = synth_pe(false, I386, 1, 2);
        img[0x200 + 0x48..0x200 + 0x4c].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(file_version(&mut img.as_slice()), None);
    }

    #[test]
    fn a_huge_entry_count_is_bounded_by_the_section() {
        let mut img = synth_pe(true, AMD64, 1, 2);
        img[0x200 + 12..0x200 + 16].copy_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        assert_eq!(file_version(&mut img.as_slice()), None);
    }
}

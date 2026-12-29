//! PE32 / PE32+ headers, data directories and sections; RVA -> offset translation.
//!
//! A [`Pe`] borrows the image bytes (zero-copy). The bytes are either a file as on disk
//! ([`Layout::File`]) or an image already laid out by RVA ([`Layout::Mapped`], what a loader maps;
//! vmmate-pe's `map`). All reads are bounds-checked; malformed input yields an [`Error`].

use crate::error::{Error, Result};
use crate::read::{cstr, slice, u16_at, u32_at, u64_at};

/// Windows refuses images with more sections than this (`MmCreateSection` limit).
pub const MAX_SECTIONS: usize = 96;
/// Largest `SizeOfImage` accepted (2 GiB, like the Windows image mapper).
pub const MAX_IMAGE_SIZE: u32 = 0x8000_0000;
const PAGE: u32 = 0x1000;

pub mod machine {
    pub const I386: u16 = 0x014c;
    pub const AMD64: u16 = 0x8664;
    pub const ARM64: u16 = 0xaa64;
    pub const ARMNT: u16 = 0x01c4;
}

pub mod characteristics {
    pub const RELOCS_STRIPPED: u16 = 0x0001;
    pub const EXECUTABLE_IMAGE: u16 = 0x0002;
    pub const DLL: u16 = 0x2000;
}

pub mod dll_characteristics {
    pub const DYNAMIC_BASE: u16 = 0x0040;
    pub const NX_COMPAT: u16 = 0x0100;
    pub const NO_SEH: u16 = 0x0400;
    pub const GUARD_CF: u16 = 0x4000;
}

/// Data directory indices.
pub mod dir {
    pub const EXPORT: usize = 0;
    pub const IMPORT: usize = 1;
    pub const RESOURCE: usize = 2;
    pub const EXCEPTION: usize = 3;
    pub const SECURITY: usize = 4;
    pub const BASERELOC: usize = 5;
    pub const DEBUG: usize = 6;
    pub const TLS: usize = 9;
    pub const LOAD_CONFIG: usize = 10;
    pub const BOUND_IMPORT: usize = 11;
    pub const IAT: usize = 12;
    pub const DELAY_IMPORT: usize = 13;
    pub const COM_DESCRIPTOR: usize = 14;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pe32,
    Pe32Plus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Bytes as stored in the file: sections at `PointerToRawData`.
    File,
    /// Bytes as mapped by a loader: offset == RVA.
    Mapped,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataDir {
    pub rva: u32,
    pub size: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Section {
    pub name: [u8; 8],
    pub virtual_size: u32,
    pub virtual_address: u32,
    pub raw_size: u32,
    pub raw_ptr: u32,
    pub characteristics: u32,
}

impl Section {
    /// Bytes this section covers in memory (`VirtualSize`, or the raw size when it is 0).
    pub fn mapped_size(&self) -> u32 {
        if self.virtual_size == 0 {
            self.raw_size
        } else {
            self.virtual_size
        }
    }
    pub fn name_str(&self) -> &[u8] {
        let n = self.name.iter().position(|&c| c == 0).unwrap_or(8);
        &self.name[..n]
    }
}

/// A parsed PE image (headers only; tables are parsed on demand by the other modules).
#[derive(Clone, Debug)]
pub struct Pe<'a> {
    data: &'a [u8],
    layout: Layout,
    pub kind: Kind,
    pub machine: u16,
    pub characteristics: u16,
    pub time_date_stamp: u32,
    pub image_base: u64,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub entry_point: u32,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub loader_flags: u32,
    /// The DOS stub carries Wine's "Wine builtin DLL" signature.
    pub wine_builtin: bool,
    dirs: [DataDir; 16],
    n_dirs: usize,
    sections: Vec<Section>,
}

fn align_up(v: u64, a: u64) -> u64 {
    if a <= 1 { v } else { v.div_ceil(a) * a }
}

impl<'a> Pe<'a> {
    /// Parse a PE file as stored on disk.
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        Self::parse_layout(data, Layout::File)
    }

    /// Parse an image already laid out by RVA (as produced by vmmate-pe's `map::map_image`).
    pub fn parse_mapped(data: &'a [u8]) -> Result<Self> {
        Self::parse_layout(data, Layout::Mapped)
    }

    pub fn parse_layout(data: &'a [u8], layout: Layout) -> Result<Self> {
        if u16_at(data, 0, "dos header")? != 0x5a4d {
            return Err(Error::BadMagic("MZ"));
        }
        let lfanew = u32_at(data, 0x3c, "e_lfanew")? as usize;
        if !(0x40..=0x1000_0000).contains(&lfanew) {
            return Err(Error::Malformed("e_lfanew"));
        }
        if u32_at(data, lfanew, "nt signature")? != 0x0000_4550 {
            return Err(Error::BadMagic("PE\\0\\0"));
        }
        let fh = lfanew + 4;
        let machine = u16_at(data, fh, "file header")?;
        let n_sections = u16_at(data, fh + 2, "file header")? as usize;
        let time_date_stamp = u32_at(data, fh + 4, "file header")?;
        let opt_size = u16_at(data, fh + 16, "file header")? as usize;
        let characteristics = u16_at(data, fh + 18, "file header")?;
        let opt = fh + 20;
        let opt_bytes = slice(data, opt, opt_size, "optional header")?;
        let kind = match u16_at(opt_bytes, 0, "optional header magic")? {
            0x10b => Kind::Pe32,
            0x20b => Kind::Pe32Plus,
            _ => return Err(Error::BadMagic("optional header")),
        };
        let o = opt_bytes;
        let entry_point = u32_at(o, 16, "optional header")?;
        let (image_base, ndirs_off, dirs_off) = match kind {
            Kind::Pe32 => (u32_at(o, 28, "optional header")? as u64, 92, 96),
            Kind::Pe32Plus => (u64_at(o, 24, "optional header")?, 108, 112),
        };
        let section_alignment = u32_at(o, 32, "optional header")?;
        let file_alignment = u32_at(o, 36, "optional header")?;
        let size_of_image = u32_at(o, 56, "optional header")?;
        let size_of_headers = u32_at(o, 60, "optional header")?;
        let subsystem = u16_at(o, 68, "optional header")?;
        let dll_characteristics = u16_at(o, 70, "optional header")?;
        let loader_flags = u32_at(o, ndirs_off - 4, "optional header")?;
        let n_rva = u32_at(o, ndirs_off, "optional header")? as usize;

        if section_alignment == 0 || !section_alignment.is_power_of_two() {
            return Err(Error::Malformed("SectionAlignment"));
        }
        if file_alignment == 0
            || !file_alignment.is_power_of_two()
            || file_alignment > section_alignment
        {
            return Err(Error::Malformed("FileAlignment"));
        }
        if size_of_image == 0 || size_of_image > MAX_IMAGE_SIZE {
            return Err(Error::Malformed("SizeOfImage"));
        }
        if image_base % 0x10000 != 0 {
            return Err(Error::Malformed("ImageBase alignment"));
        }
        if kind == Kind::Pe32 && image_base.saturating_add(size_of_image as u64) > 1 << 32 {
            return Err(Error::Malformed("ImageBase + SizeOfImage beyond 4 GiB"));
        }
        if n_sections > MAX_SECTIONS {
            return Err(Error::Limit("NumberOfSections"));
        }

        // Directories: clamp to 16 and to what the optional header holds.
        let room = opt_size.saturating_sub(dirs_off) / 8;
        let n_dirs = n_rva.min(16).min(room);
        let mut dirs = [DataDir::default(); 16];
        for (i, d) in dirs.iter_mut().enumerate().take(n_dirs) {
            d.rva = u32_at(o, dirs_off + i * 8, "data directory")?;
            d.size = u32_at(o, dirs_off + i * 8 + 4, "data directory")?;
        }

        let st = opt + opt_size;
        let table = slice(data, st, n_sections * 40, "section table")?;
        let mut sections = Vec::with_capacity(n_sections);
        let image_end = align_up(size_of_image as u64, section_alignment as u64);
        let mut prev_end = 0u64;
        for i in 0..n_sections {
            let s = &table[i * 40..i * 40 + 40];
            let mut name = [0u8; 8];
            name.copy_from_slice(&s[..8]);
            let sec = Section {
                name,
                virtual_size: u32_at(s, 8, "section")?,
                virtual_address: u32_at(s, 12, "section")?,
                raw_size: u32_at(s, 16, "section")?,
                raw_ptr: u32_at(s, 20, "section")?,
                characteristics: u32_at(s, 36, "section")?,
            };
            let va = sec.virtual_address as u64;
            let end = va + sec.mapped_size() as u64;
            if va < prev_end || end > image_end {
                return Err(Error::Malformed("section overlaps or exceeds SizeOfImage"));
            }
            if section_alignment >= PAGE && !va.is_multiple_of(section_alignment as u64) {
                return Err(Error::Malformed("section not aligned"));
            }
            prev_end = align_up(end, section_alignment as u64);
            sections.push(sec);
        }
        if (size_of_headers as u64) > image_end {
            return Err(Error::Malformed("SizeOfHeaders"));
        }

        let sig = b"Wine builtin DLL";
        let wine_builtin =
            lfanew > 0x40 + sig.len() && data.get(0x40..0x40 + sig.len()).is_some_and(|s| s == sig);

        Ok(Pe {
            data,
            layout,
            kind,
            machine,
            characteristics,
            time_date_stamp,
            image_base,
            section_alignment,
            file_alignment,
            size_of_image,
            size_of_headers,
            entry_point,
            subsystem,
            dll_characteristics,
            loader_flags,
            wine_builtin,
            dirs,
            n_dirs,
            sections,
        })
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }
    pub fn layout(&self) -> Layout {
        self.layout
    }
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }
    pub fn is_dll(&self) -> bool {
        self.characteristics & characteristics::DLL != 0
    }
    pub fn is_64(&self) -> bool {
        self.kind == Kind::Pe32Plus
    }
    /// Pointer size in bytes (4 or 8): the width of thunks, TLS VAs and relocated pointers.
    pub fn ptr_size(&self) -> usize {
        if self.is_64() { 8 } else { 4 }
    }

    /// A present data directory (`rva != 0 && size != 0`), else `None`.
    pub fn dir(&self, i: usize) -> Option<DataDir> {
        if i >= self.n_dirs {
            return None;
        }
        let d = self.dirs[i];
        (d.rva != 0 && d.size != 0).then_some(d)
    }

    /// Replace data directory `i` (the ARM64EC view of an ARM64X image, vmmate-pe's `arm64x`).
    #[doc(hidden)]
    pub fn set_dir(&mut self, i: usize, d: DataDir) {
        if i < 16 {
            self.dirs[i] = d;
            self.n_dirs = self.n_dirs.max(i + 1);
        }
    }

    /// Effective file offset of a section's raw data (Windows rounds it down to 512 bytes for
    /// page-aligned images) and the number of raw bytes actually present in the file.
    pub fn raw_extent(&self, s: &Section) -> (usize, usize) {
        let ptr = if self.section_alignment >= PAGE {
            s.raw_ptr & !0x1ff
        } else {
            s.raw_ptr
        } as usize;
        // Raw bytes past the (section-aligned) virtual size are not mapped.
        let vcap = align_up(s.mapped_size() as u64, self.section_alignment as u64);
        let size = (s.raw_size as u64).min(vcap) as usize;
        let avail = self.data.len().saturating_sub(ptr);
        (ptr, size.min(avail))
    }

    /// Translate `rva..rva+len` to a byte range of [`Self::data`]. The range must lie in the
    /// headers or within one section's file-backed bytes (zero-fill is not readable here).
    pub fn rva_to_off(&self, rva: u32, len: usize, what: &'static str) -> Result<usize> {
        let bad = Error::BadRva { what, rva };
        let end = (rva as u64).checked_add(len as u64).ok_or(bad)?;
        if end > self.size_of_image as u64 {
            return Err(bad);
        }
        if self.layout == Layout::Mapped {
            return if end as usize <= self.data.len() {
                Ok(rva as usize)
            } else {
                Err(bad)
            };
        }
        if self.section_alignment < PAGE {
            // Low-alignment images: file layout == memory layout.
            return if end as usize <= self.data.len() {
                Ok(rva as usize)
            } else {
                Err(bad)
            };
        }
        for s in &self.sections {
            let va = s.virtual_address as u64;
            if (rva as u64) >= va && (rva as u64) < va + s.mapped_size() as u64 {
                let (ptr, avail) = self.raw_extent(s);
                let delta = rva as u64 - va;
                // avail is 0 when the raw data starts past the end of a truncated file: even an
                // empty range there is no offset into it
                return if delta + len as u64 <= avail as u64 && ptr <= self.data.len() {
                    Ok(ptr + delta as usize)
                } else {
                    Err(bad)
                };
            }
        }
        let first_va = self
            .sections
            .first()
            .map_or(self.size_of_image, |s| s.virtual_address);
        if end <= self.size_of_headers.min(first_va) as u64 && end as usize <= self.data.len() {
            return Ok(rva as usize);
        }
        Err(bad)
    }

    /// Bytes readable at `rva` up to the end of their region (headers or section raw data).
    pub fn bytes_from(&self, rva: u32, what: &'static str) -> Result<&'a [u8]> {
        let off = self.rva_to_off(rva, 0, what)?;
        let limit = match self.layout {
            Layout::Mapped => self.data.len(),
            Layout::File if self.section_alignment < PAGE => self.data.len(),
            Layout::File => self
                .sections
                .iter()
                .find(|s| {
                    let va = s.virtual_address;
                    rva >= va && (rva as u64) < va as u64 + s.mapped_size() as u64
                })
                .map(|s| {
                    let (ptr, avail) = self.raw_extent(s);
                    ptr + avail
                })
                .unwrap_or(self.size_of_headers as usize)
                .min(self.data.len()),
        };
        self.data.get(off..limit).ok_or(Error::BadRva { what, rva })
    }

    pub fn bytes_at(&self, rva: u32, len: usize, what: &'static str) -> Result<&'a [u8]> {
        let off = self.rva_to_off(rva, len, what)?;
        slice(self.data, off, len, what)
    }
    pub fn u16_at(&self, rva: u32, what: &'static str) -> Result<u16> {
        u16_at(self.bytes_at(rva, 2, what)?, 0, what)
    }
    pub fn u32_at(&self, rva: u32, what: &'static str) -> Result<u32> {
        u32_at(self.bytes_at(rva, 4, what)?, 0, what)
    }
    pub fn u64_at(&self, rva: u32, what: &'static str) -> Result<u64> {
        u64_at(self.bytes_at(rva, 8, what)?, 0, what)
    }
    /// A pointer-sized value (4 or 8 bytes by [`Kind`]).
    pub fn ptr_at(&self, rva: u32, what: &'static str) -> Result<u64> {
        if self.is_64() {
            self.u64_at(rva, what)
        } else {
            self.u32_at(rva, what).map(u64::from)
        }
    }
    /// NUL-terminated string at `rva`, at most `max` bytes.
    pub fn cstr_at(&self, rva: u32, max: usize, what: &'static str) -> Result<&'a [u8]> {
        cstr(self.bytes_from(rva, what)?, 0, max, what)
    }

    /// Convert a VA (relative to the preferred `ImageBase`) to an RVA inside the image.
    pub fn va_to_rva(&self, va: u64) -> Option<u32> {
        let rva = va.checked_sub(self.image_base)?;
        (rva < self.size_of_image as u64).then_some(rva as u32)
    }
}

#[cfg(any(test, feature = "testpe"))]
#[doc(hidden)]
pub mod testpe {
    //! A tiny hand-built PE32+ for unit tests (no toolchain needed).

    /// Build a PE with one section `.data` at RVA 0x1000 holding `body` (raw at 0x200).
    pub fn build(kind64: bool, dll: bool, dirs: &[(usize, u32, u32)], body: &[u8]) -> Vec<u8> {
        let lfanew = 0x40usize;
        let opt_size: usize = if kind64 { 112 + 16 * 8 } else { 96 + 16 * 8 };
        let st = lfanew + 24 + opt_size;
        let raw_ptr = 0x200usize;
        let mut v = vec![0u8; raw_ptr + body.len().div_ceil(0x200) * 0x200];
        v[0] = b'M';
        v[1] = b'Z';
        v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
        v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let fh = lfanew + 4;
        let mach: u16 = if kind64 { 0x8664 } else { 0x14c };
        v[fh..fh + 2].copy_from_slice(&mach.to_le_bytes());
        v[fh + 2..fh + 4].copy_from_slice(&1u16.to_le_bytes());
        v[fh + 16..fh + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
        let ch: u16 = 0x22 | if dll { 0x2000 } else { 0 };
        v[fh + 18..fh + 20].copy_from_slice(&ch.to_le_bytes());
        let o = fh + 20;
        let w16 =
            |v: &mut Vec<u8>, off: usize, x: u16| v[off..off + 2].copy_from_slice(&x.to_le_bytes());
        let w32 =
            |v: &mut Vec<u8>, off: usize, x: u32| v[off..off + 4].copy_from_slice(&x.to_le_bytes());
        w16(&mut v, o, if kind64 { 0x20b } else { 0x10b });
        if kind64 {
            v[o + 24..o + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
        } else {
            w32(&mut v, o + 28, 0x1000_0000);
        }
        w32(&mut v, o + 32, 0x1000);
        w32(&mut v, o + 36, 0x200);
        let size_of_image = 0x1000 + (body.len() as u32).div_ceil(0x1000).max(1) * 0x1000;
        w32(&mut v, o + 56, size_of_image);
        w32(&mut v, o + 60, 0x200);
        let (nd, dd) = if kind64 { (108, 112) } else { (92, 96) };
        w32(&mut v, o + nd, 16);
        for &(i, rva, size) in dirs {
            w32(&mut v, o + dd + i * 8, rva);
            w32(&mut v, o + dd + i * 8 + 4, size);
        }
        v[st..st + 5].copy_from_slice(b".data");
        w32(&mut v, st + 8, body.len().max(1) as u32);
        w32(&mut v, st + 12, 0x1000);
        w32(&mut v, st + 16, body.len().div_ceil(0x200) as u32 * 0x200);
        w32(&mut v, st + 20, raw_ptr as u32);
        v[raw_ptr..raw_ptr + body.len()].copy_from_slice(body);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_pe32_plus_and_translates_rvas() {
        let pe_bytes = testpe::build(true, true, &[], b"hello\0world\0");
        let pe = Pe::parse(&pe_bytes).unwrap();
        assert_eq!(pe.kind, Kind::Pe32Plus);
        assert!(pe.is_dll());
        assert_eq!(pe.sections().len(), 1);
        assert_eq!(pe.rva_to_off(0x1000, 5, "t"), Ok(0x200));
        assert_eq!(pe.cstr_at(0x1006, 64, "t"), Ok(&b"world"[..]));
        assert!(pe.rva_to_off(0x2000, 1, "t").is_err());
        // headers are readable by RVA too
        assert_eq!(pe.u16_at(0, "t"), Ok(0x5a4d));
    }

    /// A section whose raw data starts past the end of a truncated file: no RVA in it, not even
    /// an empty range, translates to an offset (pe_walk fuzz target: rva_to_off(rva, 0) gave
    /// 0x200 for a 0x1f8-byte file; every in-crate reader bounds-checked it, a caller slicing
    /// `data[off..off + len]` would have panicked).
    #[test]
    fn rva_in_a_section_past_the_end_of_the_file_has_no_offset() {
        let b = testpe::build(true, true, &[], &[7u8; 0x400]);
        let cut = &b[..0x1f8];
        let pe = Pe::parse(cut).unwrap();
        assert!(pe.rva_to_off(0x1000, 0, "t").is_err());
        assert!(pe.rva_to_off(0x1100, 0, "t").is_err());
        assert!(pe.bytes_from(0x1000, "t").is_err());
        let full = Pe::parse(&b).unwrap();
        assert_eq!(full.rva_to_off(0x1000, 0, "t"), Ok(0x200));
        assert_eq!(full.rva_to_off(0x13ff, 1, "t"), Ok(0x5ff));
    }

    #[test]
    fn rejects_bad_magic_and_truncation() {
        let mut b = testpe::build(false, false, &[], b"x");
        assert!(Pe::parse(&b[..0x50]).is_err());
        b[0] = b'X';
        assert_eq!(Pe::parse(&b).unwrap_err(), Error::BadMagic("MZ"));
    }
}

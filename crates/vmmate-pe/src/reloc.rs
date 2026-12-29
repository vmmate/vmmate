//! Base relocations (`.reloc`): parsing every block and applying a delta to a mapped image.
//!
//! Types handled: ABSOLUTE (padding), HIGH, LOW, HIGHLOW, HIGHADJ (two slots), DIR64. These are
//! the types x86, x64 and ARM64 images use. ARM32/MIPS/RISC-V types are reported as unsupported.

use crate::error::{Error, Result};
use crate::image::{Pe, dir};
use crate::read::u16_at;

pub mod kind {
    pub const ABSOLUTE: u8 = 0;
    pub const HIGH: u8 = 1;
    pub const LOW: u8 = 2;
    pub const HIGHLOW: u8 = 3;
    pub const HIGHADJ: u8 = 4;
    pub const DIR64: u8 = 10;
}

/// One relocation fixup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reloc {
    /// 16-bit high half of a 32-bit value.
    High { rva: u32 },
    /// 16-bit low half.
    Low { rva: u32 },
    /// 32-bit absolute address.
    HighLow { rva: u32 },
    /// High half adjusted for the sign of the low half (`low` comes from the next slot).
    HighAdj { rva: u32, low: u16 },
    /// 64-bit absolute address.
    Dir64 { rva: u32 },
}

impl Reloc {
    pub fn rva(&self) -> u32 {
        match *self {
            Reloc::High { rva }
            | Reloc::Low { rva }
            | Reloc::HighLow { rva }
            | Reloc::HighAdj { rva, .. }
            | Reloc::Dir64 { rva } => rva,
        }
    }
    /// Bytes the fixup writes at `rva`.
    pub fn width(&self) -> usize {
        match self {
            Reloc::High { .. } | Reloc::Low { .. } | Reloc::HighAdj { .. } => 2,
            Reloc::HighLow { .. } => 4,
            Reloc::Dir64 { .. } => 8,
        }
    }
}

/// Iterator over every fixup of an image's relocation directory, block by block.
pub struct Relocs<'a> {
    dir: &'a [u8],
    pos: usize,
    page: u32,
    entries: &'a [u8],
    idx: usize,
    size_of_image: u32,
    failed: bool,
}

impl<'a> Relocs<'a> {
    /// `None` when the image has no relocation directory.
    pub fn new(pe: &Pe<'a>) -> Result<Option<Self>> {
        let Some(d) = pe.dir(dir::BASERELOC) else {
            return Ok(None);
        };
        let dir = pe.bytes_at(d.rva, d.size as usize, "relocation directory")?;
        Ok(Some(Relocs {
            dir,
            pos: 0,
            page: 0,
            entries: &[],
            idx: 0,
            size_of_image: pe.size_of_image,
            failed: false,
        }))
    }

    fn next_block(&mut self) -> Result<bool> {
        // Like Windows/Wine: stop when fewer than a header remains or SizeOfBlock is 0.
        if self.pos + 8 > self.dir.len() {
            return Ok(false);
        }
        let page = crate::read::u32_at(self.dir, self.pos, "reloc block")?;
        let size = crate::read::u32_at(self.dir, self.pos + 4, "reloc block")? as usize;
        if size == 0 {
            return Ok(false);
        }
        if size < 8 || !size.is_multiple_of(2) || self.pos + size > self.dir.len() {
            return Err(Error::Malformed("reloc block size"));
        }
        if page >= self.size_of_image {
            return Err(Error::BadRva {
                what: "reloc block page",
                rva: page,
            });
        }
        self.page = page;
        self.entries = &self.dir[self.pos + 8..self.pos + size];
        self.idx = 0;
        self.pos += size;
        Ok(true)
    }

    fn step(&mut self) -> Result<Option<Reloc>> {
        loop {
            while self.idx + 2 > self.entries.len() {
                if !self.next_block()? {
                    return Ok(None);
                }
            }
            let e = u16_at(self.entries, self.idx, "reloc entry")?;
            self.idx += 2;
            let ty = (e >> 12) as u8;
            let rva = self.page + (e & 0xfff) as u32;
            let r = match ty {
                kind::ABSOLUTE => continue,
                kind::HIGH => Reloc::High { rva },
                kind::LOW => Reloc::Low { rva },
                kind::HIGHLOW => Reloc::HighLow { rva },
                kind::HIGHADJ => {
                    let low = u16_at(self.entries, self.idx, "HIGHADJ low slot")?;
                    self.idx += 2;
                    Reloc::HighAdj { rva, low }
                }
                kind::DIR64 => Reloc::Dir64 { rva },
                _ => return Err(Error::Unsupported("relocation type")),
            };
            if r.rva() as u64 + r.width() as u64 > self.size_of_image as u64 {
                return Err(Error::BadRva {
                    what: "relocation target",
                    rva: r.rva(),
                });
            }
            return Ok(Some(r));
        }
    }
}

impl Iterator for Relocs<'_> {
    type Item = Result<Reloc>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        match self.step() {
            Ok(Some(r)) => Some(Ok(r)),
            Ok(None) => None,
            Err(e) => {
                self.failed = true;
                Some(Err(e))
            }
        }
    }
}

/// Apply one fixup for `delta` (new base - preferred base) to a mapped image (offset == RVA).
pub fn apply_one(image: &mut [u8], r: Reloc, delta: u64) -> Result<()> {
    let at = r.rva() as usize;
    let bad = Error::BadRva {
        what: "relocation target",
        rva: r.rva(),
    };
    let w = image.get_mut(at..at + r.width()).ok_or(bad)?;
    match r {
        Reloc::High { .. } => {
            let v = u16::from_le_bytes([w[0], w[1]]).wrapping_add((delta >> 16) as u16);
            w.copy_from_slice(&v.to_le_bytes());
        }
        Reloc::Low { .. } => {
            let v = u16::from_le_bytes([w[0], w[1]]).wrapping_add(delta as u16);
            w.copy_from_slice(&v.to_le_bytes());
        }
        Reloc::HighAdj { low, .. } => {
            let hi = u16::from_le_bytes([w[0], w[1]]) as u32;
            let full = (hi << 16)
                .wrapping_add(low as i16 as i32 as u32)
                .wrapping_add(delta as u32);
            let v = (full.wrapping_add(0x8000) >> 16) as u16;
            w.copy_from_slice(&v.to_le_bytes());
        }
        Reloc::HighLow { .. } => {
            let v = u32::from_le_bytes([w[0], w[1], w[2], w[3]]).wrapping_add(delta as u32);
            w.copy_from_slice(&v.to_le_bytes());
        }
        Reloc::Dir64 { .. } => {
            let mut a = [0u8; 8];
            a.copy_from_slice(w);
            let v = u64::from_le_bytes(a).wrapping_add(delta);
            w.copy_from_slice(&v.to_le_bytes());
        }
    }
    Ok(())
}

/// Relocate a mapped image (as from [`crate::map::map_image`]) from the preferred base of `pe`
/// to `new_base`. Returns the number of fixups applied. `pe` must describe the same image.
pub fn relocate(pe: &Pe<'_>, image: &mut [u8], new_base: u64) -> Result<usize> {
    let delta = new_base.wrapping_sub(pe.image_base);
    if delta == 0 {
        return Ok(0);
    }
    if !pe.is_64() && new_base.saturating_add(pe.size_of_image as u64) > 1 << 32 {
        return Err(Error::Malformed("32-bit image above 4 GiB"));
    }
    let Some(relocs) = Relocs::new(pe)? else {
        if pe.characteristics & crate::image::characteristics::RELOCS_STRIPPED != 0 {
            return Err(Error::Malformed("relocations stripped"));
        }
        return Ok(0); // like Wine: no directory and not stripped -> nothing to do
    };
    let mut n = 0;
    for r in relocs {
        apply_one(image, r?, delta)?;
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::testpe;

    fn block(page: u32, entries: &[u16]) -> Vec<u8> {
        let mut v = Vec::new();
        let size = 8 + entries.len() * 2;
        v.extend_from_slice(&page.to_le_bytes());
        v.extend_from_slice(&(size as u32).to_le_bytes());
        for e in entries {
            v.extend_from_slice(&e.to_le_bytes());
        }
        v
    }

    #[test]
    fn parses_all_supported_types() {
        // body at RVA 0x1000; relocs at body offset 0x100
        let mut body = vec![0u8; 0x100];
        let rel = block(
            0x1000,
            &[
                0xa010,
                0x3020,
                0x1030,
                0x2040,
                0x4050,
                0x8000u16.wrapping_add(0x34),
                0x0000,
            ],
        );
        body.extend_from_slice(&rel);
        let pe_bytes = testpe::build(
            true,
            true,
            &[(dir::BASERELOC, 0x1100, rel.len() as u32)],
            &body,
        );
        let pe = Pe::parse(&pe_bytes).unwrap();
        let got: Vec<_> = Relocs::new(&pe)
            .unwrap()
            .unwrap()
            .collect::<Result<_>>()
            .unwrap();
        assert_eq!(
            got,
            vec![
                Reloc::Dir64 { rva: 0x1010 },
                Reloc::HighLow { rva: 0x1020 },
                Reloc::High { rva: 0x1030 },
                Reloc::Low { rva: 0x1040 },
                Reloc::HighAdj {
                    rva: 0x1050,
                    low: 0x8034
                },
            ]
        );
    }

    #[test]
    fn apply_math() {
        let mut img = vec![0u8; 16];
        img[0..8].copy_from_slice(&0x1_8000_1000u64.to_le_bytes());
        apply_one(&mut img, Reloc::Dir64 { rva: 0 }, 0x10_0000).unwrap();
        assert_eq!(
            u64::from_le_bytes(img[0..8].try_into().unwrap()),
            0x1_8010_1000
        );
        img[8..12].copy_from_slice(&0x1000_2000u32.to_le_bytes());
        apply_one(&mut img, Reloc::HighLow { rva: 8 }, 0xffff_0000u32 as u64).unwrap();
        assert_eq!(
            u32::from_le_bytes(img[8..12].try_into().unwrap()),
            0x0fff_2000
        );
        // HIGHADJ: value 0x1234_8000 (hi 0x1234, low 0x8000 sign-extended -> 0x1233_8000).
        img[12..14].copy_from_slice(&0x1234u16.to_le_bytes());
        apply_one(
            &mut img,
            Reloc::HighAdj {
                rva: 12,
                low: 0x8000,
            },
            0x0001_0000,
        )
        .unwrap();
        // 0x1233_8000 + 0x1_0000 = 0x1234_8000; +0x8000 >> 16 = 0x1235
        assert_eq!(u16::from_le_bytes(img[12..14].try_into().unwrap()), 0x1235);
        assert!(apply_one(&mut img, Reloc::Dir64 { rva: 12 }, 1).is_err());
    }

    #[test]
    fn rejects_bad_blocks() {
        let mut body = vec![0u8; 0x100];
        let mut rel = block(0x1000, &[0xa010]);
        rel[4] = 9; // odd SizeOfBlock
        body.extend_from_slice(&rel);
        let pe_bytes = testpe::build(
            true,
            true,
            &[(dir::BASERELOC, 0x1100, rel.len() as u32)],
            &body,
        );
        let pe = Pe::parse(&pe_bytes).unwrap();
        let r: Result<Vec<_>> = Relocs::new(&pe).unwrap().unwrap().collect();
        assert_eq!(r, Err(Error::Malformed("reloc block size")));
    }
}

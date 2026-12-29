// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier-tool/LICENSE)
//! The carrier writer and checker (std): PE in, carrier out, and the check package.sh's verify
//! step runs on a signed carrier against its PE. SHA-256 is computed only here (review F2): the
//! loader compares identity and records, never bytes.

use crate::format::{
    self, FLAG_CHPE, FLAG_DVRT, IMAGE_SCN_MEM_EXECUTE, Identity, Invalid, MAX_SECTIONS, PAGE,
    Record, TEXT_ALIGN,
};
use std::string::String;
use std::vec::Vec;
use vmmate_crypto::hash::{Alg, Hasher};
use vmmate_peimage::Pe;

pub const MACHINE_ARM64: u16 = 0xaa64;
pub const MACHINE_AMD64: u16 = 0x8664;
const DIR_BASERELOC: usize = 5;
const DIR_LOAD_CONFIG: usize = 10;
/// IMAGE_LOAD_CONFIG_DIRECTORY64 fields: DynamicValueRelocTable (VA), CHPEMetadataPointer (VA),
/// DynamicValueRelocTableOffset and DynamicValueRelocTableSection.
const LC_DVRT_VA: u32 = 0xc0;
const LC_CHPE: u32 = 0xc8;
const LC_DVRT_OFFSET: u32 = 0xe0;
const LC_DVRT_SECTION: u32 = 0xe4;
/// Wine rounds PointerToRawData down and SizeOfRawData up to this (map_image_into_view).
const SECTOR: u64 = 0x200;
const IMAGE_SCN_MEM_SHARED: u32 = 0x1000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a PE the parser accepts.
    Pe(vmmate_peimage::Error),
    /// Not native code (x86, plain x86-64 or 32-bit): no carrier, nothing wrong.
    NotNative(u16),
    /// No executable section with file data: no carrier, nothing wrong.
    NoCode,
    /// Native, but its shape cannot be carried (the build logs it and keeps going).
    Image(&'static str),
    Section {
        name: [u8; 8],
        what: &'static str,
    },
    /// The carrier itself is malformed.
    Format(Invalid),
    /// The carrier does not match the PE (the PE was rebuilt, or the carrier damaged).
    Stale(&'static str),
}

impl Error {
    /// Whether the PE is simply not a carrier candidate.
    pub fn is_skip(&self) -> bool {
        matches!(self, Error::NotNative(_) | Error::NoCode)
    }
    /// Whether a native PE has a shape the format refuses.
    pub fn is_refused(&self) -> bool {
        matches!(self, Error::Image(_) | Error::Section { .. })
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Pe(e) => write!(f, "not a usable PE: {e:?}"),
            Error::NotNative(m) => write!(f, "not native code (machine {m:#06x})"),
            Error::NoCode => f.write_str("no executable section with file data"),
            Error::Image(w) => write!(f, "image cannot be carried: {w}"),
            Error::Section { name, what } => {
                let n = name.iter().position(|&c| c == 0).unwrap_or(8);
                write!(f, "section {}: {what}", String::from_utf8_lossy(&name[..n]))
            }
            Error::Format(e) => write!(f, "{e}"),
            Error::Stale(w) => write!(f, "carrier does not match the PE: {w}"),
        }
    }
}

impl std::error::Error for Error {}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Hasher::new(Alg::Sha256);
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&h.finish()[..32]);
    out
}

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

/// [`FLAG_CHPE`] and [`FLAG_DVRT`] from the load config. A field counts only when the
/// directory and the structure's own Size both cover it; the CHPE pointer must be a VA inside
/// the image.
fn load_config_flags(pe: &Pe) -> u32 {
    let Some(d) = pe.dir(DIR_LOAD_CONFIG).filter(|d| d.rva != 0) else {
        return 0;
    };
    let size = pe.u32_at(d.rva, "load config").unwrap_or(0).min(d.size);
    let field = |off: u32, len: u32| {
        (off + len <= size)
            .then(|| d.rva.checked_add(off))
            .flatten()
    };
    let u64_field = |off| field(off, 8).and_then(|at| pe.u64_at(at, "load config").ok());
    let mut flags = 0;
    let chpe = u64_field(LC_CHPE).unwrap_or(0);
    if chpe >= pe.image_base && chpe - pe.image_base < pe.size_of_image as u64 {
        flags |= FLAG_CHPE;
    }
    let dvrt_offset = field(LC_DVRT_OFFSET, 4).and_then(|at| pe.u32_at(at, "load config").ok());
    let dvrt_section = field(LC_DVRT_SECTION, 2).and_then(|at| pe.u16_at(at, "load config").ok());
    if u64_field(LC_DVRT_VA).unwrap_or(0) != 0
        || (dvrt_offset.unwrap_or(0) != 0 && dvrt_section.unwrap_or(0) != 0)
    {
        flags |= FLAG_DVRT;
    }
    flags
}

/// RVAs of the base relocation entries (type 0, padding, excluded).
fn relocations(pe: &Pe) -> Result<Vec<u64>, Error> {
    let Some(d) = pe.dir(DIR_BASERELOC).filter(|d| d.rva != 0 && d.size != 0) else {
        return Ok(Vec::new());
    };
    let bad = Error::Image("malformed base relocation table");
    let table = pe
        .bytes_at(d.rva, d.size as usize, "base relocations")
        .map_err(|_| bad.clone())?;
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= table.len() {
        let page = u32::from_le_bytes(table[at..at + 4].try_into().map_err(|_| bad.clone())?);
        let len = u32::from_le_bytes(table[at + 4..at + 8].try_into().map_err(|_| bad.clone())?);
        let len = len as usize;
        if len < 8 || !len.is_multiple_of(2) || at + len > table.len() {
            return Err(bad);
        }
        for e in table[at + 8..at + len].as_chunks::<2>().0 {
            let e = u16::from_le_bytes(*e);
            if e >> 12 != 0 {
                out.push(page as u64 + (e & 0xfff) as u64);
            }
        }
        at += len;
    }
    Ok(out)
}

/// The identity and the records of the carrier for `pe_bytes`, hashes included.
pub fn plan(pe_bytes: &[u8]) -> Result<(Identity, Vec<Record>), Error> {
    let pe = Pe::parse(pe_bytes).map_err(Error::Pe)?;
    let flags = load_config_flags(&pe);
    let native =
        pe.machine == MACHINE_ARM64 || (pe.machine == MACHINE_AMD64 && flags & FLAG_CHPE != 0);
    if !pe.is_64() || !native {
        return Err(Error::NotNative(pe.machine));
    }
    let salign = pe.section_alignment as u64;
    if salign == 0 || !salign.is_multiple_of(PAGE) {
        return Err(Error::Image("SectionAlignment is not a multiple of 4 KiB"));
    }
    let image_end = align_up(pe.size_of_image as u64, PAGE);
    let file_end = align_up(pe_bytes.len() as u64, SECTOR);
    // Every section's pages as a 16 KiB-page process maps them: carried code must share none.
    let spans: Vec<(u64, u64)> = pe
        .sections()
        .iter()
        .map(|s| {
            let start = s.virtual_address as u64;
            let len = (s.mapped_size() as u64).max(1);
            (
                start - start % TEXT_ALIGN,
                align_up(start + len, TEXT_ALIGN),
            )
        })
        .collect();
    let relocs = relocations(&pe)?;
    let mut records = Vec::new();
    for (i, s) in pe.sections().iter().enumerate() {
        if s.characteristics & IMAGE_SCN_MEM_EXECUTE == 0 {
            continue;
        }
        let bad = |what| Error::Section { name: s.name, what };
        if s.characteristics & (IMAGE_SCN_MEM_WRITE | IMAGE_SCN_MEM_SHARED) != 0 {
            return Err(bad("executable section is writable or shared"));
        }
        let rva = s.virtual_address as u64;
        if rva < PAGE || !rva.is_multiple_of(TEXT_ALIGN) {
            return Err(bad("rva not 16 KiB aligned"));
        }
        let start = s.raw_ptr as u64;
        if !start.is_multiple_of(SECTOR) {
            return Err(bad("PointerToRawData not a multiple of 512"));
        }
        let section_size = align_up(s.mapped_size() as u64, salign);
        let raw_size = align_up(s.raw_size as u64, SECTOR).min(section_size);
        if start == 0 || raw_size == 0 {
            continue;
        }
        if start >= pe_bytes.len() as u64 || start + raw_size > file_end {
            return Err(bad("raw data runs past the end of the file"));
        }
        let map_size = align_up(raw_size, PAGE);
        if rva + map_size > image_end {
            return Err(bad("ends past SizeOfImage"));
        }
        let mine = spans[i];
        if spans
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.0 < mine.1 && mine.0 < o.1)
        {
            return Err(bad("shares a 16 KiB page with another section"));
        }
        let have = (pe_bytes.len() as u64 - start).min(raw_size);
        let raw = &pe_bytes[start as usize..(start + have) as usize];
        let zeros = std::vec![0u8; (map_size - have) as usize];
        // relocations anywhere the loader may map: up to the 16 KiB page a 16 KiB-page process maps
        let end = align_up(rva + map_size, TEXT_ALIGN);
        records.push(Record {
            name: s.name,
            rva,
            file_offset: start,
            raw_size,
            map_size,
            characteristics: s.characteristics,
            relocs: relocs.iter().filter(|&&r| r >= rva && r < end).count() as u32,
            sha256: sha256(&[raw, &zeros]),
        });
    }
    if records.is_empty() {
        return Err(Error::NoCode);
    }
    if records.len() > MAX_SECTIONS {
        return Err(Error::Image("more than 16 executable sections"));
    }
    records.sort_by_key(|r| r.rva);
    let identity = Identity {
        pe_size: pe_bytes.len() as u64,
        timestamp: pe.time_date_stamp,
        size_of_image: pe.size_of_image,
        image_base: pe.image_base,
        machine: pe.machine,
        pe_sections: pe.sections().len() as u16,
        section_alignment: pe.section_alignment,
        flags,
        pe_sha256: sha256(&[pe_bytes]),
    };
    Ok((identity, records))
}

/// The unsigned carrier for `pe_bytes`, with LC_BUILD_VERSION minos `minos`
/// ([`format::parse_version`] of the engine's MACOS_FLOOR).
pub fn build(pe_bytes: &[u8], minos: u32) -> Result<Vec<u8>, Error> {
    let (identity, records) = plan(pe_bytes)?;
    let mut out = std::vec![0u8; PAGE as usize];
    let text =
        format::encode_header(&mut out, &identity, &records, minos).map_err(Error::Format)?;
    out.resize(text as usize, 0);
    for r in &records {
        let src = r.file_offset as usize;
        let n = (pe_bytes.len() - src).min(r.raw_size as usize);
        let dst = r.rva as usize;
        out[dst..dst + n].copy_from_slice(&pe_bytes[src..src + n]);
    }
    Ok(out)
}

/// The CodeDirectory page size (log2) of an embedded signature blob, if it has one.
fn code_directory_page_shift(blob: &[u8]) -> Option<u8> {
    let be = |at: usize| {
        blob.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };
    if be(0)? != CSMAGIC_EMBEDDED_SIGNATURE {
        return None;
    }
    let count = be(8)? as usize;
    (0..count.min(64)).find_map(|i| {
        let (kind, off) = (be(12 + 8 * i)?, be(16 + 8 * i)? as usize);
        (kind == 0 && be(off)? == CSMAGIC_CODEDIRECTORY).then(|| blob.get(off + 39).copied())?
    })
}

/// Check a carrier against the PE it claims to carry: identity, records, hashes and every byte
/// of `__TEXT` after the header page; once signed, also that the signature starts at the end
/// of `__TEXT` and its CodeDirectory uses 4 KiB or 16 KiB pages.
pub fn check(carrier: &[u8], pe_bytes: &[u8]) -> Result<(), Error> {
    let c = format::parse(carrier, carrier.len() as u64).map_err(Error::Format)?;
    let (identity, records) = plan(pe_bytes)?;
    if c.identity != identity {
        return Err(Error::Stale(
            "PE identity (size, timestamp, headers or file hash) differs",
        ));
    }
    if c.records() != records.as_slice() {
        return Err(Error::Stale("section records or hashes differ"));
    }
    let expect = build(pe_bytes, c.minos)?;
    let page = PAGE as usize;
    if carrier[page..c.text_size as usize] != expect[page..] {
        return Err(Error::Stale("section bytes differ"));
    }
    if let Some((off, size)) = c.signature {
        let blob = &carrier[off as usize..off as usize + size as usize];
        if !matches!(code_directory_page_shift(blob), Some(12 | 14)) {
            return Err(Error::Format(Invalid(
                "signature has no 4 KiB or 16 KiB CodeDirectory",
            )));
        }
    }
    Ok(())
}

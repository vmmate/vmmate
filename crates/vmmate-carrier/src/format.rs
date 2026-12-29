// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier/LICENSE)
//! The carrier file format (docs/designs/opt-launch-shared-image.md, "Step 1"). No `std`, no
//! allocation: vmmate-ntmem parses the first page of a carrier with [`parse`] inside ntdll.so.
//!
//! Byte offset in the file = RVA in the image, as in vmmate-ntmem's image.rs layouts: a
//! carried section's bytes sit at its RVA (16 KiB aligned, so 4 KiB- and 16 KiB-page processes
//! can both map it) (raw data, then zeros to [`Record::map_size`]), so the
//! loader maps file offset `rva` at `base + rva`. The first page (RVA 0, the PE headers' page,
//! never a section) holds the Mach-O header, its load commands and, at [`META_OFF`], the
//! metadata: the PE identity the loader checks and one [`Record`] per carried section.
//!
//! The Mach-O: an arm64 MH_BUNDLE with one `__TEXT` segment (R|X, file offset 0 to
//! [`Carrier::text_size`]) whose sections are `__vmmcarrier` (the metadata) and one
//! `__pe_<name>` per carried section, an LC_BUILD_VERSION (macOS, minos = the engine's
//! MACOS_FLOOR) and an empty `__LINKEDIT` last, where codesign appends the signature. At
//! least [`MIN_SLACK`] bytes stay free after the load commands for the LC_CODE_SIGNATURE that
//! codesign inserts.

/// Carrier and layout page: the guest page, the shipped loader's host page (4 KiB re-exec).
pub const PAGE: u64 = 4096;
/// `__TEXT` ends on a 16 KiB boundary, so a 16 KiB-page process never maps past it.
pub const TEXT_ALIGN: u64 = 16384;
/// File offset of the metadata in the first page.
pub const META_OFF: usize = 0x800;
/// Free bytes kept between the load commands and the metadata (codesign adds 16).
pub const MIN_SLACK: usize = 256;
pub const MAGIC: [u8; 8] = *b"VMMCAR01";
pub const VERSION: u32 = 1;
/// Carried sections per carrier.
pub const MAX_SECTIONS: usize = 16;
/// Bytes of the metadata before the first record.
pub const IDENTITY_LEN: usize = 88;
pub const RECORD_LEN: usize = 80;
/// PE section flag of the sections a carrier holds (the ones patch 0011 copies).
pub const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
/// [`Identity::flags`]: the load config has a CHPE metadata pointer (ARM64EC or ARM64X).
pub const FLAG_CHPE: u32 = 1;
/// [`Identity::flags`]: the load config has a dynamic value relocation table. Wine applies it
/// to an ARM64X image loaded into an x64 process (update_arm64x_mapping), which writes into
/// code pages: that view must not come from the carrier.
pub const FLAG_DVRT: u32 = 2;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const CPU_TYPE_ARM64: u32 = 0x0100_000c;
const CPU_SUBTYPE_ARM64_ALL: u32 = 0;
const MH_BUNDLE: u32 = 8;
const MH_NOUNDEFS: u32 = 1;
const LC_SEGMENT_64: u32 = 0x19;
const LC_BUILD_VERSION: u32 = 0x32;
const LC_CODE_SIGNATURE: u32 = 0x1d;
const PLATFORM_MACOS: u32 = 1;
const VM_PROT_READ: u32 = 1;
const VM_PROT_RX: u32 = 1 | 4;
/// S_ATTR_PURE_INSTRUCTIONS | S_ATTR_SOME_INSTRUCTIONS
const S_ATTR_CODE: u32 = 0x8000_0400;
const HEADER_LEN: usize = 32;
const SEGMENT_LEN: usize = 72;
const SECTION_LEN: usize = 80;
const BUILD_VERSION_LEN: usize = 24;
const TEXT: [u8; 16] = *b"__TEXT\0\0\0\0\0\0\0\0\0\0";
const LINKEDIT: [u8; 16] = *b"__LINKEDIT\0\0\0\0\0\0";
const META_SECTION: [u8; 16] = *b"__vmmcarrier\0\0\0\0";

const _: () = assert!(
    HEADER_LEN + 2 * SEGMENT_LEN + (MAX_SECTIONS + 1) * SECTION_LEN + BUILD_VERSION_LEN + MIN_SLACK
        <= META_OFF
);
const _: () = assert!(META_OFF + IDENTITY_LEN + MAX_SECTIONS * RECORD_LEN <= PAGE as usize);

/// Why bytes are not a valid carrier (or records cannot form one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid(pub &'static str);

impl core::fmt::Display for Invalid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "invalid carrier: {}", self.0)
    }
}

/// The PE a carrier was written from, as the loader checks it against the image it maps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    /// Size of the PE file in bytes.
    pub pe_size: u64,
    /// COFF TimeDateStamp.
    pub timestamp: u32,
    pub size_of_image: u32,
    /// Preferred base: the carrier holds the code as mapped there (no relocations applied).
    pub image_base: u64,
    pub machine: u16,
    /// Every section of the PE, carried or not.
    pub pe_sections: u16,
    pub section_alignment: u32,
    /// [`FLAG_CHPE`], [`FLAG_DVRT`].
    pub flags: u32,
    /// SHA-256 of the whole PE file (build and package verify only; the loader never hashes).
    pub pe_sha256: [u8; 32],
}

/// One carried section. (rva, file_offset, raw_size) is vmmate-ntmem image.rs's `Section`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub name: [u8; 8],
    /// RVA in the image and byte offset in the carrier, a multiple of [`TEXT_ALIGN`].
    pub rva: u64,
    /// Offset of the raw data in the PE file (PointerToRawData, a multiple of 512).
    pub file_offset: u64,
    /// Wine's file_size for the section (map_image_into_view): SizeOfRawData rounded up to 512,
    /// capped at the mapped size; bytes past the end of the PE file count as zeros.
    pub raw_size: u64,
    /// Bytes the carrier holds from `rva`: `raw_size` rounded up to [`PAGE`] (raw data, then
    /// the zeros Wine's memset writes). The rest of the section stays Wine's zero fill.
    pub map_size: u64,
    pub characteristics: u32,
    /// Base relocation entries that land in `rva..rva + map_size` rounded up to [`TEXT_ALIGN`]
    /// (what a 16 KiB-page process maps). When the image is not at
    /// its preferred base and this is not 0, the section must not come from the carrier.
    pub relocs: u32,
    /// SHA-256 of the `map_size` bytes as mapped.
    pub sha256: [u8; 32],
}

/// A parsed carrier header page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Carrier {
    pub identity: Identity,
    /// LC_BUILD_VERSION minos, X.Y.Z packed as 16.8.8 bits.
    pub minos: u32,
    /// End of `__TEXT`: the code's end rounded up to [`TEXT_ALIGN`].
    pub text_size: u64,
    /// LC_CODE_SIGNATURE (dataoff, datasize) once codesign has signed the file: what
    /// `fcntl(F_ADDFILESIGS_RETURN)` registers. `dataoff` is always `text_size`.
    pub signature: Option<(u32, u32)>,
    records: [Record; MAX_SECTIONS],
    count: usize,
}

impl Carrier {
    pub fn records(&self) -> &[Record] {
        &self.records[..self.count]
    }
}

fn align_up(v: u64, a: u64) -> u64 {
    v.div_ceil(a) * a
}

/// Records sorted by rva, page aligned, not overlapping, after the header page and inside
/// SizeOfImage: the carrier's `__TEXT` size, or why not.
fn text_size(id: &Identity, records: &[Record]) -> Result<u64, Invalid> {
    if records.is_empty() {
        return Err(Invalid("no sections"));
    }
    if records.len() > MAX_SECTIONS {
        return Err(Invalid("too many sections"));
    }
    if id.section_alignment == 0 || !(id.section_alignment as u64).is_multiple_of(PAGE) {
        return Err(Invalid("section alignment not a multiple of the page"));
    }
    let image_end = align_up(id.size_of_image as u64, PAGE);
    let mut end = PAGE;
    for r in records {
        if !r.rva.is_multiple_of(TEXT_ALIGN) {
            return Err(Invalid("section rva not 16 KiB aligned"));
        }
        if r.rva < end {
            return Err(Invalid(
                "sections overlap, out of order or in the header page",
            ));
        }
        if r.map_size == 0 || !r.map_size.is_multiple_of(PAGE) {
            return Err(Invalid("map size not a whole number of pages"));
        }
        if r.raw_size > r.map_size {
            return Err(Invalid("raw size above map size"));
        }
        if r.characteristics & IMAGE_SCN_MEM_EXECUTE == 0 {
            return Err(Invalid("section not executable"));
        }
        end = r
            .rva
            .checked_add(r.map_size)
            .filter(|&e| e <= image_end)
            .ok_or(Invalid("section ends past SizeOfImage"))?;
    }
    Ok(align_up(end, TEXT_ALIGN))
}

/// Parse `X[.Y[.Z]]` into LC_BUILD_VERSION's encoding.
pub fn parse_version(s: &str) -> Option<u32> {
    let mut parts = s.split('.');
    let mut v = 0u32;
    for (i, max) in [0xffffu32, 0xff, 0xff].into_iter().enumerate() {
        let n = match parts.next() {
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse::<u32>().ok().filter(|&n| n <= max)?
            }
            None if i > 0 => 0,
            _ => return None,
        };
        v |= n << (16 - 8 * i as u32);
    }
    parts.next().is_none().then_some(v)
}

struct Put<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl Put<'_> {
    fn bytes(&mut self, b: &[u8]) {
        self.buf[self.at..self.at + b.len()].copy_from_slice(b);
        self.at += b.len();
    }
    fn u16(&mut self, v: u16) {
        self.bytes(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
    fn segment(&mut self, name: &[u8; 16], vmaddr: u64, size: u64, prot: u32, nsects: usize) {
        self.u32(LC_SEGMENT_64);
        self.u32((SEGMENT_LEN + nsects * SECTION_LEN) as u32);
        self.bytes(name);
        self.u64(vmaddr);
        self.u64(size);
        self.u64(vmaddr);
        self.u64(size);
        self.u32(prot);
        self.u32(prot);
        self.u32(nsects as u32);
        self.u32(0);
    }
    fn section(&mut self, name: &[u8; 16], addr: u64, size: u64, align: u32, flags: u32) {
        self.bytes(name);
        self.bytes(&TEXT);
        self.u64(addr);
        self.u64(size);
        self.u32(addr as u32);
        self.u32(align);
        self.bytes(&[0; 8]);
        self.u32(flags);
        self.bytes(&[0; 12]);
    }
}

/// `__pe_<name>`: the PE name without its dot, other bytes than `[A-Za-z0-9_]` as `_`.
pub fn section_name(pe_name: &[u8; 8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[..5].copy_from_slice(b"__pe_");
    let n = pe_name.iter().position(|&c| c == 0).unwrap_or(8);
    let name = pe_name[..n].strip_prefix(b".").unwrap_or(&pe_name[..n]);
    for (d, &c) in out[5..].iter_mut().zip(name) {
        *d = if c.is_ascii_alphanumeric() || c == b'_' {
            c
        } else {
            b'_'
        };
    }
    out
}

/// Write the header page (Mach-O header, load commands, metadata) into `page[..PAGE]`, which is
/// zeroed first. Returns the carrier's `__TEXT` size.
pub fn encode_header(
    page: &mut [u8],
    id: &Identity,
    records: &[Record],
    minos: u32,
) -> Result<u64, Invalid> {
    let page = page
        .get_mut(..PAGE as usize)
        .ok_or(Invalid("header buffer shorter than a page"))?;
    let text = text_size(id, records)?;
    page.fill(0);
    let nsects = records.len() + 1;
    let meta_len = IDENTITY_LEN + records.len() * RECORD_LEN;
    let mut w = Put { buf: page, at: 0 };
    w.u32(MH_MAGIC_64);
    w.u32(CPU_TYPE_ARM64);
    w.u32(CPU_SUBTYPE_ARM64_ALL);
    w.u32(MH_BUNDLE);
    w.u32(3);
    w.u32((2 * SEGMENT_LEN + nsects * SECTION_LEN + BUILD_VERSION_LEN) as u32);
    w.u32(MH_NOUNDEFS);
    w.u32(0);
    w.segment(&TEXT, 0, text, VM_PROT_RX, nsects);
    w.section(&META_SECTION, META_OFF as u64, meta_len as u64, 3, 0);
    for r in records {
        w.section(&section_name(&r.name), r.rva, r.map_size, 12, S_ATTR_CODE);
    }
    w.u32(LC_BUILD_VERSION);
    w.u32(BUILD_VERSION_LEN as u32);
    w.u32(PLATFORM_MACOS);
    w.u32(minos);
    w.u32(minos);
    w.u32(0);
    w.segment(&LINKEDIT, text, 0, VM_PROT_READ, 0);
    w.at = META_OFF;
    w.bytes(&MAGIC);
    w.u32(VERSION);
    w.u32(records.len() as u32);
    w.u64(id.pe_size);
    w.u32(id.timestamp);
    w.u32(id.size_of_image);
    w.u64(id.image_base);
    w.u16(id.machine);
    w.u16(id.pe_sections);
    w.u32(id.section_alignment);
    w.u32(id.flags);
    w.u32(0);
    w.bytes(&id.pe_sha256);
    for r in records {
        w.bytes(&r.name);
        w.u64(r.rva);
        w.u64(r.file_offset);
        w.u64(r.raw_size);
        w.u64(r.map_size);
        w.u32(r.characteristics);
        w.u32(r.relocs);
        w.bytes(&r.sha256);
    }
    Ok(text)
}

fn get<const N: usize>(b: &[u8], off: usize) -> Result<[u8; N], Invalid> {
    b.get(off..off + N)
        .and_then(|s| s.try_into().ok())
        .ok_or(Invalid("truncated"))
}
fn u16_at(b: &[u8], off: usize) -> Result<u16, Invalid> {
    get(b, off).map(u16::from_le_bytes)
}
fn u32_at(b: &[u8], off: usize) -> Result<u32, Invalid> {
    get(b, off).map(u32::from_le_bytes)
}
fn u64_at(b: &[u8], off: usize) -> Result<u64, Invalid> {
    get(b, off).map(u64::from_le_bytes)
}

/// Check one section_64 of `__TEXT` at `off` against what the metadata says.
fn section_is(b: &[u8], off: usize, name: &[u8; 16], addr: u64, size: u64) -> Result<(), Invalid> {
    let ok = get::<16>(b, off)? == *name
        && get::<16>(b, off + 16)? == TEXT
        && u64_at(b, off + 32)? == addr
        && u64_at(b, off + 40)? == size
        && u32_at(b, off + 48)? as u64 == addr;
    ok.then_some(())
        .ok_or(Invalid("__TEXT sections differ from the metadata"))
}

/// Parse and validate a carrier's first page; `file_len` is the carrier file's size. Load
/// commands codesign adds (LC_CODE_SIGNATURE) are allowed; everything the format fixes is checked.
pub fn parse(page: &[u8], file_len: u64) -> Result<Carrier, Invalid> {
    let page = page
        .get(..PAGE as usize)
        .ok_or(Invalid("shorter than a page"))?;
    if u32_at(page, 0)? != MH_MAGIC_64 {
        return Err(Invalid("not a 64-bit little-endian Mach-O"));
    }
    if u32_at(page, 4)? != CPU_TYPE_ARM64 || u32_at(page, 12)? != MH_BUNDLE {
        return Err(Invalid("not an arm64 bundle"));
    }
    let ncmds = u32_at(page, 16)? as usize;
    let cmds_end = HEADER_LEN + u32_at(page, 20)? as usize;
    if cmds_end > META_OFF {
        return Err(Invalid("load commands run into the metadata"));
    }

    let meta = &page[META_OFF..];
    if get::<8>(meta, 0)? != MAGIC {
        return Err(Invalid("no carrier metadata"));
    }
    if u32_at(meta, 8)? != VERSION {
        return Err(Invalid("unknown format version"));
    }
    let count = u32_at(meta, 12)? as usize;
    if count == 0 || count > MAX_SECTIONS {
        return Err(Invalid("bad section count"));
    }
    let identity = Identity {
        pe_size: u64_at(meta, 16)?,
        timestamp: u32_at(meta, 24)?,
        size_of_image: u32_at(meta, 28)?,
        image_base: u64_at(meta, 32)?,
        machine: u16_at(meta, 40)?,
        pe_sections: u16_at(meta, 42)?,
        section_alignment: u32_at(meta, 44)?,
        flags: u32_at(meta, 48)?,
        pe_sha256: get(meta, 56)?,
    };
    let mut records = [Record::default(); MAX_SECTIONS];
    for (i, r) in records[..count].iter_mut().enumerate() {
        let o = IDENTITY_LEN + i * RECORD_LEN;
        *r = Record {
            name: get(meta, o)?,
            rva: u64_at(meta, o + 8)?,
            file_offset: u64_at(meta, o + 16)?,
            raw_size: u64_at(meta, o + 24)?,
            map_size: u64_at(meta, o + 32)?,
            characteristics: u32_at(meta, o + 40)?,
            relocs: u32_at(meta, o + 44)?,
            sha256: get(meta, o + 48)?,
        };
    }
    let text = text_size(&identity, &records[..count])?;
    if text > file_len {
        return Err(Invalid("file shorter than its __TEXT"));
    }

    let (mut text_cmd, mut linkedit, mut minos, mut signature) = (None, None, None, None);
    let mut off = HEADER_LEN;
    for _ in 0..ncmds {
        let (cmd, size) = (u32_at(page, off)?, u32_at(page, off + 4)? as usize);
        if size < 8 || !size.is_multiple_of(8) || off + size > cmds_end {
            return Err(Invalid("bad load command size"));
        }
        match cmd {
            LC_SEGMENT_64 if size >= SEGMENT_LEN => {
                let slot = match get::<16>(page, off + 8)? {
                    TEXT => &mut text_cmd,
                    LINKEDIT => &mut linkedit,
                    _ => return Err(Invalid("unexpected segment")),
                };
                if slot.replace(off).is_some() {
                    return Err(Invalid("duplicate segment"));
                }
            }
            LC_BUILD_VERSION if size >= BUILD_VERSION_LEN => {
                if u32_at(page, off + 8)? != PLATFORM_MACOS || minos.is_some() {
                    return Err(Invalid("bad LC_BUILD_VERSION"));
                }
                minos = Some(u32_at(page, off + 12)?);
            }
            LC_CODE_SIGNATURE if size == 16 => {
                let (dataoff, datasize) = (u32_at(page, off + 8)?, u32_at(page, off + 12)?);
                if dataoff as u64 != text
                    || datasize == 0
                    || dataoff as u64 + datasize as u64 > file_len
                    || signature.replace((dataoff, datasize)).is_some()
                {
                    return Err(Invalid("signature not right after __TEXT"));
                }
            }
            LC_SEGMENT_64 | LC_BUILD_VERSION | LC_CODE_SIGNATURE => {
                return Err(Invalid("bad load command size"));
            }
            _ => {}
        }
        off += size;
    }
    let (Some(t), Some(l), Some(minos)) = (text_cmd, linkedit, minos) else {
        return Err(Invalid("missing __TEXT, __LINKEDIT or LC_BUILD_VERSION"));
    };
    let text_ok = u32_at(page, t + 4)? as usize == SEGMENT_LEN + (count + 1) * SECTION_LEN
        && u64_at(page, t + 24)? == 0
        && u64_at(page, t + 32)? == text
        && u64_at(page, t + 40)? == 0
        && u64_at(page, t + 48)? == text
        && u32_at(page, t + 56)? == VM_PROT_RX
        && u32_at(page, t + 60)? == VM_PROT_RX
        && u32_at(page, t + 64)? as usize == count + 1;
    if !text_ok {
        return Err(Invalid("__TEXT is not the carrier's R|X segment"));
    }
    let meta_len = (IDENTITY_LEN + count * RECORD_LEN) as u64;
    section_is(
        page,
        t + SEGMENT_LEN,
        &META_SECTION,
        META_OFF as u64,
        meta_len,
    )?;
    for (i, r) in records[..count].iter().enumerate() {
        let s = t + SEGMENT_LEN + (i + 1) * SECTION_LEN;
        section_is(page, s, &section_name(&r.name), r.rva, r.map_size)?;
    }
    if u64_at(page, l + 24)? != text || u64_at(page, l + 40)? != text {
        return Err(Invalid("__LINKEDIT does not follow __TEXT"));
    }
    Ok(Carrier {
        identity,
        minos,
        text_size: text,
        signature,
        records,
        count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(rva: u64, map_size: u64) -> Record {
        Record {
            name: *b".text\0\0\0",
            rva,
            file_offset: 0x400,
            raw_size: map_size - 0x10,
            map_size,
            characteristics: IMAGE_SCN_MEM_EXECUTE | 0x6000_0020,
            relocs: 5,
            sha256: [7; 32],
        }
    }

    fn id() -> Identity {
        Identity {
            pe_size: 0x9000,
            timestamp: 0x6566_0000,
            size_of_image: 0x20000,
            image_base: 0x1_8000_0000,
            machine: 0xaa64,
            pe_sections: 4,
            section_alignment: 0x10000,
            flags: FLAG_CHPE,
            pe_sha256: [3; 32],
        }
    }

    fn page(records: &[Record]) -> ([u8; PAGE as usize], u64) {
        let mut p = [0u8; PAGE as usize];
        let t = encode_header(&mut p, &id(), records, 27 << 16).unwrap();
        (p, t)
    }

    #[test]
    fn round_trips_and_rounds_text_to_16k() {
        let recs = [rec(0x10000, 0x2000), rec(0x14000, 0x1000)];
        let (p, t) = page(&recs);
        assert_eq!(t, 0x18000);
        let c = parse(&p, t).unwrap();
        assert_eq!(c.identity, id());
        assert_eq!(c.records(), &recs);
        assert_eq!(c.minos, 27 << 16);
        assert_eq!(c.text_size, t);
        assert_eq!(c.signature, None);
        // codesign's LC_CODE_SIGNATURE in the slack: accepted only right after __TEXT
        let mut signed = p;
        let end = HEADER_LEN + u32_at(&p, 20).unwrap() as usize;
        signed[16..20].copy_from_slice(&4u32.to_le_bytes());
        signed[20..24].copy_from_slice(&((end + 16 - HEADER_LEN) as u32).to_le_bytes());
        for (i, v) in [LC_CODE_SIGNATURE, 16, t as u32, 0x200]
            .into_iter()
            .enumerate()
        {
            signed[end + 4 * i..end + 4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        assert_eq!(
            parse(&signed, t + 0x200).unwrap().signature,
            Some((t as u32, 0x200))
        );
        assert!(parse(&signed, t + 0x1ff).is_err());
        signed[end + 8..end + 12].copy_from_slice(&(t as u32 + 0x10).to_le_bytes());
        assert!(parse(&signed, t + 0x400).is_err());
        assert_eq!(
            parse(&p, t - 1),
            Err(Invalid("file shorter than its __TEXT"))
        );
    }

    #[test]
    fn refuses_records_that_cannot_form_a_carrier() {
        let mut p = [0u8; PAGE as usize];
        let mut big = rec(0x10000, 0x1000);
        big.raw_size = 0x1001;
        let mut data = rec(0x10000, 0x1000);
        data.characteristics = 0x4000_0040;
        let cases: [&[Record]; 9] = [
            &[],
            &[rec(0x11000, 0x1000)],
            &[rec(0, 0x1000)],
            &[rec(0x10000, 0x1800)],
            &[rec(0x14000, 0x1000), rec(0x10000, 0x1000)],
            &[rec(0x10000, 0x5000), rec(0x14000, 0x1000)],
            &[rec(0x1c000, 0x8000)],
            &[big],
            &[data],
        ];
        for c in cases {
            assert!(encode_header(&mut p, &id(), c, 0).is_err(), "{c:?}");
        }
        let many = [rec(0x10000, 0x1000); MAX_SECTIONS + 1];
        assert_eq!(
            encode_header(&mut p, &id(), &many, 0),
            Err(Invalid("too many sections"))
        );
        let mut odd = id();
        odd.section_alignment = 0x200;
        assert!(encode_header(&mut p, &odd, &[rec(0x10000, 0x1000)], 0).is_err());
        assert!(encode_header(&mut p[..100], &id(), &[rec(0x10000, 0x1000)], 0).is_err());
    }

    #[test]
    fn parse_rejects_damage() {
        let (good, t) = page(&[rec(0x10000, 0x2000)]);
        let patch = |off: usize, b: &[u8]| {
            let mut p = good;
            p[off..off + b.len()].copy_from_slice(b);
            parse(&p, t)
        };
        assert!(patch(0, &[0]).is_err(), "Mach-O magic");
        assert!(patch(4, &7u32.to_le_bytes()).is_err(), "cpu type");
        assert!(patch(12, &6u32.to_le_bytes()).is_err(), "file type");
        assert!(patch(20, &0x900u32.to_le_bytes()).is_err(), "sizeofcmds");
        assert!(patch(META_OFF, b"X").is_err(), "metadata magic");
        assert!(patch(META_OFF + 8, &2u32.to_le_bytes()).is_err(), "version");
        assert!(patch(META_OFF + 12, &17u32.to_le_bytes()).is_err(), "count");
        assert!(
            patch(META_OFF + IDENTITY_LEN + 8, &0x11000u64.to_le_bytes()).is_err(),
            "rva"
        );
        // __TEXT vmsize, prot, the code section's offset; __LINKEDIT's file offset
        assert!(patch(HEADER_LEN + 32, &0x4000u64.to_le_bytes()).is_err());
        assert!(patch(HEADER_LEN + 56, &7u32.to_le_bytes()).is_err());
        assert!(
            patch(
                HEADER_LEN + SEGMENT_LEN + SECTION_LEN + 48,
                &0u32.to_le_bytes()
            )
            .is_err()
        );
        let le = HEADER_LEN + SEGMENT_LEN + 2 * SECTION_LEN + BUILD_VERSION_LEN;
        assert!(patch(le + 40, &0u64.to_le_bytes()).is_err());
        assert!(patch(le + 4, &3u32.to_le_bytes()).is_err(), "command size");
        assert!(parse(&good[..100], t).is_err());
        assert!(parse(&good, t).is_ok());
    }

    #[test]
    fn versions_and_section_names() {
        assert_eq!(parse_version("27.0"), Some(27 << 16));
        assert_eq!(parse_version("27"), Some(27 << 16));
        assert_eq!(parse_version("15.4.1"), Some(0x000f_0401));
        for bad in ["", "27.", "x", "27.0.0.0", "70000", "27.256", "-1"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert_eq!(&section_name(b".text\0\0\0"), b"__pe_text\0\0\0\0\0\0\0");
        assert_eq!(&section_name(b".a64x.rm"), b"__pe_a64x_rm\0\0\0\0");
        assert_eq!(&section_name(b"CODE\0\0\0\0"), b"__pe_CODE\0\0\0\0\0\0\0");
    }
}

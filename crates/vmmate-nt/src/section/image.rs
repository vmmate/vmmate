// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.4a/e: an image section's facts read from the file in the process (docs/designs/k5-sections.md
//! §6, §10). K5.4a compares them with the server's answer (`VMMATE_NT_VERIFY=image_parse`); K5.4e
//! creates image sections from them (section/local.rs).
//!
//! Written from the PE/COFF specification: the DOS header's `e_lfanew`, the COFF file header, the
//! PE32/PE32+ optional header and its data directories, the section table, and the export, CLR and
//! load-configuration directories read through the sections that hold them. Where the system's
//! answer has rules beyond the specification's fields (which images it maps, how it rounds, what
//! makes an image relocated or hybrid), they were found by comparing with the server's answer over
//! every image of a Windows system, Git for Windows and PowerShell, and are noted where applied.
//! No allocation: the headers are read into fixed buffers through a caller's reader.

/// `struct pe_image_info` (server/protocol.def), 96 bytes, little-endian.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeImageInfo {
    pub base: u64,
    pub map_addr: u64,
    pub stack_size: u64,
    pub stack_commit: u64,
    pub entry_point: u32,
    pub map_size: u32,
    pub alignment: u32,
    pub zerobits: u32,
    pub subsystem: u32,
    pub subsystem_minor: u16,
    pub subsystem_major: u16,
    pub osversion_major: u16,
    pub osversion_minor: u16,
    pub image_charact: u16,
    pub dll_charact: u16,
    pub machine: u16,
    /// contains_code:1, wine_builtin:1, wine_fakedll:1, is_hybrid:1
    pub bits: u8,
    pub image_flags: u8,
    pub loader_flags: u32,
    pub header_size: u32,
    pub header_map_size: u32,
    pub file_size: u32,
    pub checksum: u32,
    pub dbg_offset: u32,
    pub dbg_size: u32,
}
const _: () = assert!(core::mem::size_of::<PeImageInfo>() == 96);

pub const BIT_CODE: u8 = 1;
pub const BIT_BUILTIN: u8 = 2;
pub const BIT_FAKEDLL: u8 = 4;
pub const BIT_HYBRID: u8 = 8;

/// Why the process does not answer for an image (the server's answer, an error included, stands).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Short,
    NotMz,
    NotPe,
    Optional,
    Sections,
    /// A machine or layout the process leaves to the server (rejected or unusual there).
    Machine,
    Layout,
}

/// What an image section is, read from its file: the image facts, the export name the server
/// keeps for Wine's own builtins and placeholders, and whether it has shared writable sections
/// (the server then makes a shared copy and hands it out: the process does not create those).
#[derive(Clone, Copy)]
pub struct Parsed {
    pub info: PeImageInfo,
    pub exp: [u8; EXP_MAX],
    pub exp_len: usize,
    pub shared: bool,
}

/// Longest export name read (the name is cut at its NUL within this many bytes).
pub const EXP_MAX: usize = 1024;
const MAX_SECTIONS: usize = 96;
const PAGE_MASK: u64 = 0xfff;
/// The DOS header and the 32 bytes after it (where Wine's builds put their signature).
const MZ_READ: usize = 96;
/// The PE signature, the COFF header and the larger optional header.
const NT_READ: usize = 4 + 20 + 240;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// The DOS stub signatures Wine's builds put after the 64-byte DOS header (with their NUL).
const BUILTIN_SIG: &[u8] = b"Wine builtin DLL\0";
const FAKEDLL_SIG: &[u8] = b"Wine placeholder DLL\0";

const IMAGE_DIRECTORY_ENTRY_EXPORT: usize = 0;
const IMAGE_DIRECTORY_ENTRY_BASERELOC: usize = 5;
const IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG: usize = 10;
const IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR: usize = 14;
const IMAGE_FILE_MACHINE_I386: u16 = 0x14c;
const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_RELOCS_STRIPPED: u16 = 1;
const IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE: u16 = 0x40;
const IMAGE_DLLCHARACTERISTICS_NX_COMPAT: u16 = 0x100;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const IMAGE_SCN_MEM_SHARED: u32 = 0x1000_0000;
const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;
pub const IMAGE_FLAGS_COMPLUS_NATIVE_READY: u8 = 1;
pub const IMAGE_FLAGS_COMPLUS_IL_ONLY: u8 = 2;
pub const IMAGE_FLAGS_DYNAMICALLY_RELOCATED: u8 = 4;
pub const IMAGE_FLAGS_MAPPED_FLAT: u8 = 8;
pub const IMAGE_FLAGS_COMPLUS_PREFER32BIT: u8 = 0x20;
/// Bytes of the load configuration that matter: up to the 64-bit layout's end (0x140).
const LOAD_CONFIG_READ: usize = 0x140;
/// CHPEMetadataPointer in IMAGE_LOAD_CONFIG_DIRECTORY64 / 32.
const LOAD_CONFIG64_CHPE: usize = 0xc8;
const LOAD_CONFIG32_CHPE: usize = 0x7c;
/// IMAGE_COR20_HEADER: 72 bytes; runtime version at 4/6, Flags at 16.
const COR20: usize = 72;

/// A section header (the parts that matter).
#[derive(Clone, Copy, Default)]
struct Sec {
    vsize: u32,
    va: u32,
    raw_size: u32,
    raw_ptr: u32,
    charact: u32,
}

/// How a section lies in memory and in the file: (mapped size, file start, file size). The
/// mapped size is the virtual size (the raw size when 0) rounded to the image's alignment; the
/// file part starts at the raw pointer rounded down to a 512-byte sector and is cut at the
/// mapped size.
fn sec_sizes(s: &Sec, align_mask: u64) -> (u64, u64, u64) {
    let v = if s.vsize != 0 { s.vsize } else { s.raw_size } as u64;
    let map = (v + align_mask) & !align_mask;
    let start = (s.raw_ptr & !0x1ff) as u64;
    let file = ((s.raw_size as u64 + (s.raw_ptr & 0x1ff) as u64) + 0x1ff) & !0x1ff;
    (map, start, file.min(map))
}

/// Reads a data directory (`va`, `size`) into `out` through the section that holds it: the
/// directory must lie inside the section's mapped size; at most `out.len()` and the section's
/// file part are read. Returns the bytes read (0: none).
fn read_dir(
    read: &mut dyn FnMut(u64, &mut [u8]) -> usize,
    secs: &[Sec],
    align_mask: u64,
    va: u32,
    size: u32,
    out: &mut [u8],
) -> usize {
    if va == 0 || size == 0 {
        return 0;
    }
    let (va, mut size) = (va as u64, size as u64);
    for s in secs {
        let sva = s.va as u64;
        if va < sva || (s.vsize != 0 && va - sva >= s.vsize as u64) {
            continue;
        }
        let (map, start, file) = sec_sizes(s, align_mask);
        if size >= map || va - sva >= map - size {
            continue;
        }
        size = size.min(out.len() as u64).min(file);
        return read(start + (va - sva), &mut out[..size as usize]);
    }
    0
}

/// Reads an image's facts as an image section of it would have them (the PE/COFF headers,
/// the section table, the export, CLR and load-configuration directories). Anything the system
/// would refuse, or that the process leaves to the server, is a [`Reject`].
pub fn parse_image(
    read: &mut dyn FnMut(u64, &mut [u8]) -> usize,
    file_size: u64,
) -> Result<Parsed, Reject> {
    if file_size == 0 {
        return Err(Reject::Short);
    }
    let mut mz = [0u8; MZ_READ];
    let mz_len = read(0, &mut mz);
    if mz_len < 64 {
        return Err(Reject::Short);
    }
    if u16_at(&mz, 0) != Some(0x5a4d) {
        return Err(Reject::NotMz);
    }
    let lfanew = u32_at(&mz, 0x3c).ok_or(Reject::Short)? as i32;
    if lfanew < 0 {
        return Err(Reject::NotPe);
    }
    let pe = lfanew as u64;
    let mut nt = [0u8; NT_READ];
    let n = read(pe, &mut nt);
    if n < 24 {
        return Err(Reject::Short);
    }
    if u32_at(&nt, 0) != Some(0x4550) {
        return Err(Reject::NotPe);
    }
    let g16 = |o: usize| u16_at(&nt, o).unwrap_or(0);
    let g32 = |o: usize| u32_at(&nt, o).unwrap_or(0);
    let g64 = |o: usize| u64_at(&nt, o).unwrap_or(0);
    const FH: usize = 4;
    const OH: usize = 24;
    let machine = g16(FH);
    let nsec = g16(FH + 2) as usize;
    let opt_size = g16(FH + 16) as u64;
    let charact = g16(FH + 18);
    let pe64 = match g16(OH) {
        0x10b => false,
        0x20b => true,
        _ => return Err(Reject::Optional),
    };
    let dll_charact = g16(OH + 70);
    let alignment = g32(OH + 32);
    if pe64 {
        if machine != IMAGE_FILE_MACHINE_ARM64 && machine != IMAGE_FILE_MACHINE_AMD64 {
            return Err(Reject::Machine);
        }
        // the strict rules for images other than x86-64
        if machine != IMAGE_FILE_MACHINE_AMD64
            && (alignment as u64 & PAGE_MASK != 0
                || dll_charact & IMAGE_DLLCHARACTERISTICS_NX_COMPAT == 0
                || dll_charact & IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE == 0)
        {
            return Err(Reject::Machine);
        }
    } else if machine != IMAGE_FILE_MACHINE_I386 {
        return Err(Reject::Machine);
    }
    if alignment == 0 || !alignment.is_power_of_two() {
        return Err(Reject::Layout);
    }
    let (ndirs, dirs) = if pe64 {
        (g32(OH + 108), OH + 112)
    } else {
        (g32(OH + 92), OH + 96)
    };
    let dir = |i: usize| (g32(dirs + i * 8), g32(dirs + i * 8 + 4));
    let size_of_code = g32(OH + 4);
    let mut info = PeImageInfo {
        machine,
        image_charact: charact,
        dbg_offset: g32(FH + 8),
        dbg_size: g32(FH + 12),
        entry_point: g32(OH + 16),
        alignment,
        osversion_major: g16(OH + 40),
        osversion_minor: g16(OH + 42),
        subsystem_major: g16(OH + 48),
        subsystem_minor: g16(OH + 50),
        map_size: g32(OH + 56),
        header_size: g32(OH + 60),
        checksum: g32(OH + 64),
        subsystem: g16(OH + 68) as u32,
        dll_charact,
        file_size: file_size as u32,
        ..PeImageInfo::default()
    };
    if pe64 {
        info.base = g64(OH + 24);
        info.stack_size = g64(OH + 72);
        info.stack_commit = g64(OH + 80);
    } else {
        info.base = g32(OH + 28) as u64;
        info.stack_size = g32(OH + 72) as u64;
        info.stack_commit = g32(OH + 76) as u64;
    }
    let mut code = size_of_code != 0 || info.entry_point != 0 || alignment as u64 & PAGE_MASK != 0;
    let has_relocs = ndirs as usize > IMAGE_DIRECTORY_ENTRY_BASERELOC
        && dir(IMAGE_DIRECTORY_ENTRY_BASERELOC).0 != 0
        && dir(IMAGE_DIRECTORY_ENTRY_BASERELOC).1 != 0
        && charact & IMAGE_FILE_RELOCS_STRIPPED == 0;
    let (clr_va, clr_size) = if ndirs as usize > IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR {
        dir(IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR)
    } else {
        (0, 0)
    };
    let clr = clr_va != 0 && clr_size != 0;
    info.loader_flags = clr as u32;
    if mz_len == MZ_READ && mz[64..64 + BUILTIN_SIG.len()] == *BUILTIN_SIG {
        info.bits |= BIT_BUILTIN;
    }
    if mz_len == MZ_READ && mz[64..64 + FAKEDLL_SIG.len()] == *FAKEDLL_SIG {
        info.bits |= BIT_FAKEDLL;
    }
    // placement: an image aligned below a page is mapped as its file is; else one that asks for
    // ASLR, has something to relocate (relocations or code) and is not managed (the runtime
    // places those) is relocated dynamically
    if alignment as u64 & PAGE_MASK != 0 {
        info.image_flags |= IMAGE_FLAGS_MAPPED_FLAT;
    } else if dll_charact & IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE != 0
        && (has_relocs || code)
        && !clr
    {
        info.image_flags |= IMAGE_FLAGS_DYNAMICALLY_RELOCATED;
    }
    let align_mask = (alignment as u64 - 1).max(PAGE_MASK);
    let map_size = (info.map_size as u64 + align_mask) & !align_mask;
    if map_size > u32::MAX as u64 {
        return Err(Reject::Layout);
    }
    info.map_size = map_size as u32;

    // the section table
    if nsec > MAX_SECTIONS {
        return Err(Reject::Sections);
    }
    let st = pe + 24 + opt_size;
    let st_len = (nsec * 40) as u64;
    if st + st_len > map_size {
        return Err(Reject::Sections);
    }
    if st + st_len > info.header_size as u64 {
        info.header_size = (st + st_len) as u32;
    }
    let mut raw = [0u8; MAX_SECTIONS * 40];
    if read(st, &mut raw[..nsec * 40]) != nsec * 40 {
        return Err(Reject::Sections);
    }
    let mut secs = [Sec::default(); MAX_SECTIONS];
    let mut header_map = map_size;
    let mut shared = 0u64;
    for (i, s) in secs.iter_mut().enumerate().take(nsec) {
        let e = &raw[i * 40..i * 40 + 40];
        *s = Sec {
            vsize: u32_at(e, 8).unwrap_or(0),
            va: u32_at(e, 12).unwrap_or(0),
            raw_size: u32_at(e, 16).unwrap_or(0),
            raw_ptr: u32_at(e, 20).unwrap_or(0),
            charact: u32_at(e, 36).unwrap_or(0),
        };
        header_map = header_map.min(s.va as u64);
        if s.charact & IMAGE_SCN_MEM_EXECUTE != 0 {
            code = true;
        }
        if s.charact & IMAGE_SCN_MEM_SHARED != 0 && s.charact & IMAGE_SCN_MEM_WRITE != 0 {
            shared += sec_sizes(s, align_mask).0;
        }
    }
    let secs = &secs[..nsec];
    info.header_map_size = header_map as u32;
    if code {
        info.bits |= BIT_CODE;
    }

    // Wine's builtins and placeholders: the export directory's name
    let mut exp = [0u8; EXP_MAX];
    let mut exp_len = 0;
    if info.bits & (BIT_BUILTIN | BIT_FAKEDLL) != 0 {
        let (eva, esize) = dir(IMAGE_DIRECTORY_ENTRY_EXPORT);
        let mut ed = [0u8; 40];
        if read_dir(read, secs, align_mask, eva, esize, &mut ed) == 40 {
            let name = u32_at(&ed, 12).unwrap_or(0);
            if name != 0 && name > eva && (name as u64) < eva as u64 + esize as u64 {
                let n = read_dir(read, secs, align_mask, name, esize - (name - eva), &mut exp);
                if let Some(z) = exp[..n].iter().position(|&c| c == 0) {
                    exp_len = z;
                }
            }
        }
    }

    // the CLR header (runtime 2.5 or later): IL-only images and their 32-bit preferences
    if clr {
        let mut c = [0u8; COR20];
        let n = read_dir(read, secs, align_mask, clr_va, clr_size, &mut c);
        let (major, minor) = (u16_at(&c, 4).unwrap_or(0), u16_at(&c, 6).unwrap_or(0));
        if n > 0 && (major > 2 || (major == 2 && minor >= 5)) {
            let flags = u32_at(&c, 16).unwrap_or(0);
            if flags & 1 != 0 {
                info.image_flags |= IMAGE_FLAGS_COMPLUS_IL_ONLY;
                if !pe64 {
                    if flags & 2 == 0 {
                        info.image_flags |= IMAGE_FLAGS_COMPLUS_NATIVE_READY;
                    }
                    if flags & 0x20000 != 0 {
                        info.image_flags |= IMAGE_FLAGS_COMPLUS_PREFER32BIT;
                    }
                }
            }
        }
    }

    // the load configuration: a CHPE metadata pointer makes an image hybrid (ARM64X, ARM64EC);
    // only the part the configuration's own Size covers counts
    let (cva, csize) = dir(IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG);
    let mut lc = [0u8; LOAD_CONFIG_READ];
    let n = read_dir(read, secs, align_mask, cva, csize, &mut lc);
    if n >= 4 {
        let own = u32_at(&lc, 0).unwrap_or(0) as usize;
        let valid = n.min(own);
        lc[valid..].fill(0);
        let chpe = if pe64 {
            u64_at(&lc, LOAD_CONFIG64_CHPE).unwrap_or(0)
        } else {
            u32_at(&lc, LOAD_CONFIG32_CHPE).unwrap_or(0) as u64
        };
        if chpe != 0 {
            info.bits |= BIT_HYBRID;
        }
    }

    Ok(Parsed {
        info,
        exp,
        exp_len,
        shared: shared != 0,
    })
}

/// The image facts alone (K5.4a's comparison).
pub fn parse(
    read: &mut dyn FnMut(u64, &mut [u8]) -> usize,
    file_size: u64,
) -> Result<PeImageInfo, Reject> {
    parse_image(read, file_size).map(|p| p.info)
}

/// The fields that differ between two answers (map_addr excluded: the server assigns it later).
pub fn diff(a: &PeImageInfo, b: &PeImageInfo, out: &mut [&'static str; 24]) -> usize {
    let mut n = 0;
    let mut put = |c: bool, name: &'static str| {
        if c && n < out.len() {
            out[n] = name;
            n += 1;
        }
    };
    put(a.base != b.base, "base");
    put(a.stack_size != b.stack_size, "stack_size");
    put(a.stack_commit != b.stack_commit, "stack_commit");
    put(a.entry_point != b.entry_point, "entry_point");
    put(a.map_size != b.map_size, "map_size");
    put(a.alignment != b.alignment, "alignment");
    put(a.zerobits != b.zerobits, "zerobits");
    put(a.subsystem != b.subsystem, "subsystem");
    put(a.subsystem_minor != b.subsystem_minor, "subsystem_minor");
    put(a.subsystem_major != b.subsystem_major, "subsystem_major");
    put(a.osversion_major != b.osversion_major, "osversion_major");
    put(a.osversion_minor != b.osversion_minor, "osversion_minor");
    put(a.image_charact != b.image_charact, "image_charact");
    put(a.dll_charact != b.dll_charact, "dll_charact");
    put(a.machine != b.machine, "machine");
    put(a.bits & 0xf != b.bits & 0xf, "code/builtin/fakedll/hybrid");
    put(a.image_flags != b.image_flags, "image_flags");
    put(a.loader_flags != b.loader_flags, "loader_flags");
    put(a.header_size != b.header_size, "header_size");
    put(a.header_map_size != b.header_map_size, "header_map_size");
    put(a.file_size != b.file_size, "file_size");
    put(a.checksum != b.checksum, "checksum");
    put(a.dbg_offset != b.dbg_offset, "dbg_offset");
    put(a.dbg_size != b.dbg_size, "dbg_size");
    n
}

/// `PeImageInfo` from the 96 bytes the server sends.
pub fn from_bytes(b: &[u8]) -> Option<PeImageInfo> {
    if b.len() < core::mem::size_of::<PeImageInfo>() {
        return None;
    }
    // SAFETY: PeImageInfo is plain old data of exactly this size; unaligned read.
    Some(unsafe { core::ptr::read_unaligned(b.as_ptr().cast::<PeImageInfo>()) })
}

// ---------------------------------------------------------------- FFI (ntdll sync.c)

/// Verify-only (`VMMATE_NT_VERIFY=image_parse`): reads the image header of `fd` and compares it with
/// the server's answer `blob` (K5.2's kept record: header + pe_image_info + ...). Counts and logs
/// the differing fields. Returns 1 when equal.
///
/// # Safety
/// `blob` points to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_image_verify(fd: i32, blob: *const u8, len: u32) -> i32 {
    use super::{bump, ctr};
    if blob.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let blob = unsafe { core::slice::from_raw_parts(blob, len as usize) };
    let Some(server) = blob.get(super::info::HEADER..).and_then(from_bytes) else {
        return 0;
    };
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return 0;
    }
    let mut read = |off: u64, buf: &mut [u8]| -> usize {
        // SAFETY: pread into the caller's buffer.
        let r = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), off as libc::off_t) };
        if r < 0 { 0 } else { r as usize }
    };
    match parse(&mut read, st.st_size as u64) {
        Err(e) => {
            bump(ctr::IMAGE_REJECT);
            crate::log::line(format_args!(
                "image parse: rejected ({e:?}) where the server answered"
            ));
            0
        }
        Ok(mine) => {
            let mut names = [""; 24];
            let n = diff(&mine, &server, &mut names);
            if n == 0 {
                bump(ctr::IMAGE_SAME);
                return 1;
            }
            bump(ctr::IMAGE_DIFF);
            static LOGGED: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            if LOGGED.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 32 {
                use core::fmt::Write;
                let mut b = crate::log::Buf::<512>::new();
                let _ = write!(b, "image parse differs (machine {:#x}):", server.machine);
                for name in &names[..n] {
                    let _ = write!(b, " {name}");
                }
                let _ = write!(
                    b,
                    " | mine flags {:#x} bits {:#x} hms {:#x} map {:#x}, server flags {:#x} bits {:#x} hms {:#x} map {:#x}",
                    mine.image_flags,
                    mine.bits,
                    mine.header_map_size,
                    mine.map_size,
                    server.image_flags,
                    server.bits,
                    server.header_map_size,
                    server.map_size
                );
                crate::log::line(format_args!("{}", crate::log::Bytes(b.as_bytes())));
            }
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    /// A minimal image: DOS header, PE signature, COFF header, optional header, one section.
    fn image(pe64: bool, stub: &[u8], clr: bool) -> Vec<u8> {
        let mut f = std::vec![0u8; 0x1000];
        f[0..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        f[0x40..0x40 + stub.len()].copy_from_slice(stub);
        let pe = 0x80;
        f[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let fh = pe + 4;
        let opt = if pe64 { 240u16 } else { 224 };
        f[fh..fh + 2].copy_from_slice(&(if pe64 { 0x8664u16 } else { 0x14c }).to_le_bytes());
        f[fh + 2..fh + 4].copy_from_slice(&1u16.to_le_bytes());
        f[fh + 8..fh + 12].copy_from_slice(&0x1234u32.to_le_bytes());
        f[fh + 16..fh + 18].copy_from_slice(&opt.to_le_bytes());
        f[fh + 18..fh + 20].copy_from_slice(&0x2022u16.to_le_bytes()); // DLL | LARGE_ADDRESS | EXEC
        let oh = fh + 20;
        let w16 = |f: &mut Vec<u8>, o: usize, v: u16| {
            f[oh + o..oh + o + 2].copy_from_slice(&v.to_le_bytes())
        };
        let w32 = |f: &mut Vec<u8>, o: usize, v: u32| {
            f[oh + o..oh + o + 4].copy_from_slice(&v.to_le_bytes())
        };
        w16(&mut f, 0, if pe64 { 0x20b } else { 0x10b });
        w32(&mut f, 4, 0x200); // SizeOfCode
        w32(&mut f, 16, 0x1010); // entry
        w32(&mut f, 32, 0x1000);
        w16(&mut f, 40, 6);
        w16(&mut f, 48, 6);
        w16(&mut f, 50, 2);
        w32(&mut f, 56, 0x3000);
        w32(&mut f, 60, 0x400);
        w32(&mut f, 64, 0xabcd);
        w16(&mut f, 68, 3);
        w16(&mut f, 70, 0x0140); // DYNAMIC_BASE | NX
        let dirs = if pe64 {
            f[oh + 24..oh + 32].copy_from_slice(&0x1_8000_0000u64.to_le_bytes());
            f[oh + 72..oh + 80].copy_from_slice(&0x10_0000u64.to_le_bytes());
            f[oh + 80..oh + 88].copy_from_slice(&0x1000u64.to_le_bytes());
            w32(&mut f, 108, 16);
            112
        } else {
            w32(&mut f, 28, 0x1000_0000);
            w32(&mut f, 72, 0x10_0000);
            w32(&mut f, 76, 0x1000);
            w32(&mut f, 92, 16);
            96
        };
        w32(&mut f, dirs + 5 * 8, 0x2000); // relocations
        w32(&mut f, dirs + 5 * 8 + 4, 0x10);
        if clr {
            w32(&mut f, dirs + 14 * 8, 0x1100);
            w32(&mut f, dirs + 14 * 8 + 4, 0x48);
        }
        let st = oh + opt as usize;
        f[st..st + 5].copy_from_slice(b".text");
        f[st + 8..st + 12].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualSize
        f[st + 12..st + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        f[st + 16..st + 20].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfRawData
        f[st + 20..st + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
        f.resize(0x800, 0);
        // COR20 header at RVA 0x1100 = file 0x500: runtime 2.5, Flags ILONLY | 32BITPREFERRED
        f[0x504..0x506].copy_from_slice(&2u16.to_le_bytes());
        f[0x506..0x508].copy_from_slice(&5u16.to_le_bytes());
        f[0x500 + 16..0x500 + 20].copy_from_slice(&0x20001u32.to_le_bytes());
        f
    }

    /// Offsets in [`image`]'s file: the optional header and the section table.
    fn oh(pe64: bool) -> (usize, usize) {
        (0x80 + 24, 0x80 + 24 + if pe64 { 240 } else { 224 })
    }

    fn put32(f: &mut [u8], o: usize, v: u32) {
        f[o..o + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn parse_full(f: &[u8]) -> Result<Parsed, Reject> {
        let mut read = |off: u64, buf: &mut [u8]| {
            let off = off as usize;
            if off >= f.len() {
                return 0;
            }
            let n = buf.len().min(f.len() - off);
            buf[..n].copy_from_slice(&f[off..off + n]);
            n
        };
        parse_image(&mut read, f.len() as u64)
    }

    fn parse_vec(f: &[u8]) -> Result<PeImageInfo, Reject> {
        let mut read = |off: u64, buf: &mut [u8]| {
            let off = off as usize;
            if off >= f.len() {
                return 0;
            }
            let n = buf.len().min(f.len() - off);
            buf[..n].copy_from_slice(&f[off..off + n]);
            n
        };
        parse(&mut read, f.len() as u64)
    }

    #[test]
    fn pe32plus_fields() {
        let i = parse_vec(&image(true, b"Wine builtin DLL", false)).unwrap();
        assert_eq!(i.base, 0x1_8000_0000);
        assert_eq!((i.stack_size, i.stack_commit), (0x10_0000, 0x1000));
        assert_eq!(
            (i.entry_point, i.map_size, i.alignment, i.header_size),
            (0x1010, 0x3000, 0x1000, 0x400)
        );
        assert_eq!(
            (
                i.subsystem,
                i.subsystem_major,
                i.subsystem_minor,
                i.osversion_major
            ),
            (3, 6, 2, 6)
        );
        assert_eq!(
            (i.machine, i.image_charact, i.dll_charact),
            (0x8664, 0x2022, 0x140)
        );
        assert_eq!(
            (i.checksum, i.dbg_offset, i.file_size),
            (0xabcd, 0x1234, 0x800)
        );
        assert_eq!(i.bits, BIT_CODE | BIT_BUILTIN);
        assert_eq!(i.image_flags, IMAGE_FLAGS_DYNAMICALLY_RELOCATED);
        assert_eq!(i.loader_flags, 0);
    }

    #[test]
    fn pe32_with_clr() {
        let i = parse_vec(&image(false, b"Wine placeholder DLL", true)).unwrap();
        assert_eq!((i.base, i.machine), (0x1000_0000, 0x14c));
        assert_eq!(i.bits, BIT_CODE | BIT_FAKEDLL);
        assert_eq!(i.loader_flags, 1);
        // IL only (no relocation of its own), no 32-bit requirement: native ready
        assert_eq!(
            i.image_flags,
            IMAGE_FLAGS_COMPLUS_NATIVE_READY
                | IMAGE_FLAGS_COMPLUS_IL_ONLY
                | IMAGE_FLAGS_COMPLUS_PREFER32BIT
        );
    }

    #[test]
    fn rejects_and_diff() {
        assert_eq!(parse_vec(b"X"), Err(Reject::Short));
        assert_eq!(parse_vec(b"XXXX"), Err(Reject::Short));
        assert_eq!(parse_vec(&[b'X'; 64]), Err(Reject::NotMz));
        let mut f = image(true, b"", false);
        f[0x80] = b'X';
        assert_eq!(parse_vec(&f), Err(Reject::NotPe));
        let mut d = [""; 24];
        let a = parse_vec(&image(true, b"", false)).unwrap();
        let mut b = a;
        b.map_addr = 77;
        assert_eq!(diff(&a, &b, &mut d), 0, "map_addr is not compared");
        b.header_map_size = 1;
        assert_eq!((diff(&a, &b, &mut d), d[0]), (1, "header_map_size"));
    }

    #[test]
    fn builtin_export_name_and_header_map() {
        let mut f = image(true, b"Wine builtin DLL", false);
        let (oh, st) = oh(true);
        // export directory at RVA 0x1040 (file 0x440), 0x50 bytes, its name at RVA 0x1080
        put32(&mut f, oh + 112, 0x1040);
        put32(&mut f, oh + 112 + 4, 0x50);
        put32(&mut f, 0x440 + 12, 0x1080);
        f[0x480..0x488].copy_from_slice(b"foo.dll\0");
        let p = parse_full(&f).unwrap();
        assert_eq!(&p.exp[..p.exp_len], b"foo.dll");
        assert!(!p.shared);
        // the headers reach the first section; the section table grows the header size
        assert_eq!(p.info.header_map_size, 0x1000);
        assert_eq!(p.info.header_size, 0x400);
        // a placeholder has its name read too; a plain image does not
        let mut g = image(true, b"", false);
        g[0x480..0x488].copy_from_slice(b"foo.dll\0");
        put32(&mut g, oh + 112, 0x1040);
        put32(&mut g, oh + 112 + 4, 0x50);
        put32(&mut g, 0x440 + 12, 0x1080);
        assert_eq!(parse_full(&g).unwrap().exp_len, 0);
        // a name outside the directory is not taken
        put32(&mut f, 0x440 + 12, 0x1090);
        assert_eq!(parse_full(&f).unwrap().exp_len, 0);
        // the signature must be followed by its NUL
        let mut h = image(true, b"Wine builtin DLLx", false);
        h[0x40 + 17] = 0;
        assert_eq!(parse_full(&h).unwrap().info.bits & BIT_BUILTIN, 0);
        let _ = st;
    }

    #[test]
    fn shared_sections_executable_sections_and_strict_machines() {
        let (oh, st) = oh(true);
        let mut f = image(true, b"", false);
        put32(&mut f, st + 36, 0x9000_0040); // SHARED | WRITE | initialized data
        assert!(parse_full(&f).unwrap().shared);
        // no code in the header, but an executable section
        let mut g = image(true, b"", false);
        put32(&mut g, oh + 4, 0);
        put32(&mut g, oh + 16, 0);
        assert_eq!(parse_full(&g).unwrap().info.bits & BIT_CODE, 0);
        put32(&mut g, st + 36, 0x6000_0020); // CODE | EXECUTE | READ
        let p = parse_full(&g).unwrap();
        assert_eq!(p.info.bits & BIT_CODE, BIT_CODE);
        // ... which does not make it relocatable (decided from the headers alone): it has
        // relocations here, so it is
        assert_eq!(p.info.image_flags, IMAGE_FLAGS_DYNAMICALLY_RELOCATED);
        // ARM64 needs NX and DYNAMIC_BASE
        let mut a = image(true, b"", false);
        a[0x84..0x86].copy_from_slice(&0xaa64u16.to_le_bytes());
        assert!(parse_full(&a).is_ok());
        a[oh + 70..oh + 72].copy_from_slice(&0x40u16.to_le_bytes());
        assert_eq!(parse_full(&a).err(), Some(Reject::Machine));
        // the section table must fit in the image
        let mut t = image(true, b"", false);
        put32(&mut t, oh + 56, 0);
        assert_eq!(parse_full(&t).err(), Some(Reject::Sections));
        // a sub-page alignment maps the image flat
        let mut flat = image(false, b"", false);
        put32(&mut flat, oh + 32, 0x200);
        let p = parse_full(&flat).unwrap();
        assert_eq!(p.info.image_flags, IMAGE_FLAGS_MAPPED_FLAT);
        assert_eq!(p.info.map_size, 0x3000);
    }

    #[test]
    fn hybrid_from_the_load_configuration() {
        let (oh, _) = oh(true);
        let mut f = image(true, b"", false);
        f[0x84..0x86].copy_from_slice(&0xaa64u16.to_le_bytes());
        put32(&mut f, oh + 112 + 10 * 8, 0x10a0); // RVA 0x10a0 = file 0x4a0
        put32(&mut f, oh + 112 + 10 * 8 + 4, 0x140);
        put32(&mut f, 0x4a0, 0x140);
        f[0x4a0 + 0xc8..0x4a0 + 0xd0].copy_from_slice(&0x1_8000_2000u64.to_le_bytes());
        assert_eq!(parse_full(&f).unwrap().info.bits & BIT_HYBRID, BIT_HYBRID);
        // the configuration's own size stops short of the pointer: not hybrid
        put32(&mut f, 0x4a0, 0xc8);
        assert_eq!(parse_full(&f).unwrap().info.bits & BIT_HYBRID, 0);
    }
}

//! A PE image as [`Memory`], and the seeds its metadata names.

use std::collections::HashMap;

use vmmate_pe::exports::{Export, Exports};
use vmmate_pe::image::{Layout, machine};
use vmmate_pe::imports::{ImportRef, Imports};
use vmmate_pe::reloc::{Reloc, Relocs};
use vmmate_pe::{Pe, arm64x, loadcfg, tls};

use crate::{Error, Memory, Mode};

const SCN_CNT_CODE: u32 = 0x20;
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// Most entries read from one table (exports, guard table, SafeSEH, relocations).
pub const MAX_TABLE_ENTRIES: usize = 1 << 22;

/// A parsed PE image placed at `base` (the VA of RVA 0): the preferred image base for a file,
/// the actual load address for a mapped (and possibly relocated) image.
pub struct PeMemory<'a> {
    pub pe: Pe<'a>,
    pub base: u64,
    pub mode: Mode,
    /// Executable sections as VA ranges.
    pub exec: Vec<(u64, u64)>,
    /// Every section's VA range (mapped size) with its file-backed bytes, by address.
    sections: Vec<(u64, u64, &'a [u8])>,
}

impl<'a> PeMemory<'a> {
    /// A PE file as stored on disk, placed at its preferred image base.
    pub fn from_file(data: &'a [u8]) -> Result<Self, Error> {
        let pe = Pe::parse(data).map_err(|e| Error::Pe(format!("{e:?}")))?;
        let base = pe.image_base;
        Self::new(pe, base)
    }

    /// An image laid out by RVA (as a loader maps it) at load address `base`.
    pub fn from_mapped(data: &'a [u8], base: u64) -> Result<Self, Error> {
        let pe = Pe::parse_mapped(data).map_err(|e| Error::Pe(format!("{e:?}")))?;
        Self::new(pe, base)
    }

    /// `pe` placed at `base`. An ARM64X hybrid is read through its ARM64EC view (as an x86-64
    /// process loads it). A mapped image's own pointers (load config, TLS) are relocated for
    /// `base`, so its headers are read with `base` as the image base.
    pub fn new(mut pe: Pe<'a>, base: u64) -> Result<Self, Error> {
        if pe.machine == machine::ARM64
            && let Some(ec) = arm64x::ec_view(&pe)
        {
            pe = ec;
        }
        // every VA is base + a 32-bit RVA (+ a 32-bit length): keep that sum from wrapping
        if base > u64::MAX - (1 << 33) {
            return Err(Error::Pe(format!("image base {base:#x} out of range")));
        }
        if pe.layout() == Layout::Mapped {
            pe.image_base = base;
        }
        let mode = match pe.machine {
            machine::AMD64 if pe.is_64() => Mode::X64,
            machine::I386 if !pe.is_64() => Mode::X86,
            m => return Err(Error::Machine(m)),
        };
        let mut exec = Vec::new();
        let mut sections = Vec::new();
        for s in pe.sections() {
            let r = (
                base + s.virtual_address as u64,
                base + s.virtual_address as u64 + s.mapped_size() as u64,
            );
            let raw = pe.bytes_from(s.virtual_address, "section").unwrap_or(&[]);
            let raw = &raw[..raw.len().min(s.mapped_size() as usize)];
            sections.push((r.0, r.1, raw));
            if s.characteristics & (SCN_CNT_CODE | SCN_MEM_EXECUTE) != 0 {
                exec.push(r);
            }
        }
        exec.sort_unstable();
        sections.sort_unstable_by_key(|s| s.0);
        let mut m = PeMemory {
            pe,
            base,
            mode,
            exec,
            sections,
        };
        m.keep_amd64_code_ranges();
        Ok(m)
    }

    /// ARM64EC images, and the ARM64EC view of an ARM64X hybrid, are machine AMD64 but hold
    /// arm64 code: only the AMD64 ranges of the CHPE code map (`IMAGE_ARM64EC_METADATA.CodeMap`,
    /// the range type in the low two bits of each start: 0 arm64, 1 arm64ec, 2 amd64) are x64
    /// code. An unreadable code map leaves no executable range rather than decoding arm64 as x64.
    fn keep_amd64_code_ranges(&mut self) {
        if self.mode != Mode::X64 {
            return;
        }
        let Some(meta) = self.chpe_metadata() else {
            return;
        };
        let mut amd64 = Vec::new();
        if let (Some(map), Some(n)) = (self.u32_at(meta + 4), self.u32_at(meta + 8)) {
            for i in 0..u64::from(n).min(MAX_TABLE_ENTRIES as u64) {
                let e = self.va(map) + i * 8;
                let (Some(start), Some(len)) = (self.u32_at(e), self.u32_at(e + 4)) else {
                    amd64.clear();
                    break;
                };
                if start & 3 == 2 {
                    let s = self.va(start & !3);
                    amd64.push((s, s + u64::from(len)));
                }
            }
        }
        // merge both sides, then intersect in one sweep: at most |exec| + |amd64| ranges
        let merge = |mut v: Vec<(u64, u64)>| {
            v.sort_unstable();
            let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
            for (s, e) in v {
                match out.last_mut() {
                    Some(last) if s <= last.1 => last.1 = last.1.max(e),
                    _ => out.push((s, e)),
                }
            }
            out
        };
        let exec = merge(std::mem::take(&mut self.exec));
        let amd64 = merge(amd64);
        let (mut i, mut j) = (0, 0);
        while i < exec.len() && j < amd64.len() {
            let (lo, hi) = (exec[i].0.max(amd64[j].0), exec[i].1.min(amd64[j].1));
            if lo < hi {
                self.exec.push((lo, hi));
            }
            if exec[i].1 < amd64[j].1 {
                i += 1;
            } else {
                j += 1;
            }
        }
    }

    pub fn rva(&self, va: u64) -> Option<u32> {
        let r = va.checked_sub(self.base)?;
        (r < self.pe.size_of_image as u64).then_some(r as u32)
    }

    pub fn va(&self, rva: u32) -> u64 {
        self.base + rva as u64
    }

    /// Bytes of executable sections.
    pub fn exec_bytes(&self) -> u64 {
        self.exec.iter().map(|&(s, e)| e - s).sum()
    }

    /// The file-backed bytes of the section holding `va`, from `va` up to at most `len` bytes; the
    /// section's remaining bytes read as zeros. Scans use it instead of copying a section whose
    /// VirtualSize (not the file) sets its length.
    pub fn backed(&self, va: u64, len: u64) -> &'a [u8] {
        let Some(&(s, _, raw)) = self.section(va) else {
            return &[];
        };
        let raw = raw.get((va - s) as usize..).unwrap_or(&[]);
        &raw[..raw.len().min(usize::try_from(len).unwrap_or(usize::MAX))]
    }

    /// The VA of the image's `IMAGE_ARM64EC_METADATA` (ARM64EC images and ARM64X EC views).
    pub fn chpe_metadata(&self) -> Option<u64> {
        loadcfg::parse(&self.pe)
            .ok()
            .flatten()
            .and_then(|lc| lc.chpe_metadata_rva)
            .map(|r| self.va(r))
    }

    pub fn u32_at(&self, va: u64) -> Option<u32> {
        let mut b = [0u8; 4];
        (self.read(va, &mut b) == 4).then(|| u32::from_le_bytes(b))
    }

    pub fn ptr_at(&self, va: u64) -> Option<u64> {
        if self.mode == Mode::X64 {
            let mut b = [0u8; 8];
            (self.read(va, &mut b) == 8).then(|| u64::from_le_bytes(b))
        } else {
            self.u32_at(va).map(u64::from)
        }
    }

    /// The preferred-base VA a stored pointer means, converted to this placement: a file holds
    /// pointers for the preferred image base; a mapped image holds relocated ones already.
    pub fn stored_ptr_to_va(&self, p: u64) -> u64 {
        if self.pe.layout() == Layout::File {
            p.wrapping_sub(self.pe.image_base).wrapping_add(self.base)
        } else {
            p
        }
    }

    /// The entry point, if the image has one in executable code.
    pub fn entry(&self) -> Option<u64> {
        let e = self.pe.entry_point;
        (e != 0 && self.is_exec(self.va(e))).then(|| self.va(e))
    }

    /// Exported code addresses (forwarders and data exports skipped).
    pub fn exports(&self) -> Vec<u64> {
        let mut out = Vec::new();
        let Ok(Some(ex)) = Exports::new(&self.pe) else {
            return out;
        };
        for i in 0..ex.n_functions.min(MAX_TABLE_ENTRIES as u32) {
            if let Ok(Some(Export::Rva(r))) = ex.by_index(i) {
                let va = self.va(r);
                if self.is_exec(va) {
                    out.push(va);
                }
            }
        }
        out
    }

    pub fn tls_callbacks(&self) -> Vec<u64> {
        match tls::parse(&self.pe) {
            Ok(Some(t)) => t
                .callbacks
                .iter()
                .map(|&r| self.va(r))
                .filter(|&v| self.is_exec(v))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The Control Flow Guard function table and the i386 SafeSEH handler table.
    pub fn load_config_tables(&self) -> (Vec<u64>, Vec<u64>) {
        let (mut guard, mut seh) = (Vec::new(), Vec::new());
        let Ok(Some(lc)) = loadcfg::parse(&self.pe) else {
            return (guard, seh);
        };
        if let Some((t, n)) = lc.guard_cf_function_table {
            // IMAGE_GUARD_CF_FUNCTION_TABLE_SIZE_MASK: extra metadata bytes per entry
            let stride = 4 + ((lc.guard_flags.unwrap_or(0) >> 28) & 0xf) as u64;
            for i in 0..(n as usize).min(MAX_TABLE_ENTRIES) as u64 {
                let Some(r) = self.u32_at(self.va(t) + i * stride) else {
                    break;
                };
                let va = self.va(r);
                if self.is_exec(va) {
                    guard.push(va);
                }
            }
        }
        if let Some((t, n)) = lc.se_handler_table {
            for i in 0..(n as usize).min(MAX_TABLE_ENTRIES) as u64 {
                let Some(r) = self.u32_at(self.va(t) + i * 4) else {
                    break;
                };
                let va = self.va(r);
                if self.is_exec(va) {
                    seh.push(va);
                }
            }
        }
        (guard, seh)
    }

    /// Import address table slots (VA) with their symbol names (empty for ordinals).
    pub fn import_slots(&self) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for dll in Imports::new(&self.pe).flatten() {
            for t in dll.thunks(&self.pe) {
                let Ok(t) = t else { break };
                let name = match t.what {
                    ImportRef::Name { name, .. } => String::from_utf8_lossy(name).into_owned(),
                    _ => String::new(),
                };
                out.insert(self.va(t.iat_rva), name);
                if out.len() >= MAX_TABLE_ENTRIES {
                    return out;
                }
            }
        }
        out
    }

    /// Code addresses stored in relocated slots (absolute pointers into executable sections),
    /// with the slot address.
    pub fn reloc_code_pointers(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let Ok(Some(relocs)) = Relocs::new(&self.pe) else {
            return out;
        };
        for r in relocs.take(MAX_TABLE_ENTRIES) {
            let Ok(r) = r else { break };
            let slot = self.va(r.rva());
            let p = match r {
                Reloc::HighLow { .. } => self.u32_at(slot).map(u64::from),
                Reloc::Dir64 { .. } => self.ptr_at(slot),
                _ => None,
            };
            if let Some(p) = p {
                let va = self.stored_ptr_to_va(p);
                if self.is_exec(va) {
                    out.push((slot, va));
                }
            }
        }
        out
    }

    /// Relocated slots (VA) of the image: a value read from one in a file is a preferred-base VA.
    pub fn is_file_layout(&self) -> bool {
        self.pe.layout() == Layout::File
    }

    /// The section VA range holding `va`.
    pub fn section_of(&self, va: u64) -> Option<(u64, u64)> {
        self.section(va).map(|s| (s.0, s.1))
    }

    fn section(&self, va: u64) -> Option<&(u64, u64, &'a [u8])> {
        let i = self.sections.partition_point(|s| s.0 <= va);
        (i > 0 && va < self.sections[i - 1].1).then(|| &self.sections[i - 1])
    }
}

impl Memory for PeMemory<'_> {
    fn read(&self, va: u64, buf: &mut [u8]) -> usize {
        let Some(rva) = self.rva(va) else {
            return 0;
        };
        // section bytes past the file's raw data are zero-filled, as a loader maps them
        let Some(&(sstart, send, raw)) = self.section(va) else {
            return match self.pe.bytes_from(rva, "read") {
                Ok(b) => {
                    let n = b.len().min(buf.len());
                    buf[..n].copy_from_slice(&b[..n]);
                    n
                }
                Err(_) => 0,
            };
        };
        let n = ((send - va) as usize).min(buf.len());
        let raw = raw.get((va - sstart) as usize..).unwrap_or(&[]);
        let m = raw.len().min(n);
        buf[..m].copy_from_slice(&raw[..m]);
        buf[m..n].fill(0);
        n
    }

    fn is_exec(&self, va: u64) -> bool {
        let i = self.exec.partition_point(|&(s, _)| s <= va);
        i > 0 && va < self.exec[i - 1].1
    }
}

/// Import names that never return (process and thread exit, aborts, throws, fail-fast).
pub fn noreturn_import(name: &str) -> bool {
    matches!(
        name,
        "ExitProcess"
            | "ExitThread"
            | "FreeLibraryAndExitThread"
            | "RtlExitUserThread"
            | "RtlExitUserProcess"
            | "RaiseFailFastException"
            | "FatalExit"
            | "FatalAppExitA"
            | "FatalAppExitW"
            | "abort"
            | "exit"
            | "_exit"
            | "_Exit"
            | "quick_exit"
            | "_assert"
            | "_wassert"
            | "longjmp"
            | "_longjmp"
            | "_CxxThrowException"
            | "__std_terminate"
            | "_invalid_parameter_noinfo_noreturn"
            | "_invoke_watson"
            | "__cxa_throw"
            | "__cxa_rethrow"
            | "_Unwind_Resume"
            | "__stack_chk_fail"
            | "__chk_fail"
            | "?terminate`YAXXZ"
    )
}

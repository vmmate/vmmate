//! Unwind data as function bounds: x64 `.pdata` `RUNTIME_FUNCTION` entries and their `UNWIND_INFO`, with
//! chained entries (`UNW_FLAG_CHAININFO`) resolved to the primary function they continue.
//!
//! Layout from the x64 exception-handling specification (Microsoft Learn, "x64 exception
//! handling"): a `RUNTIME_FUNCTION` is three RVAs (begin, end, unwind info); `UNWIND_INFO` is
//! version:3 flags:5, prolog size, code count, frame register:4 offset:4, the unwind codes
//! (padded to an even count), then a handler RVA (EHANDLER/UHANDLER) or a chained
//! `RUNTIME_FUNCTION` (CHAININFO).
//!
//! i386 (and any) images built by GCC or Clang for MinGW with DWARF unwinding carry an
//! `.eh_frame` section instead: each FDE names one function's (or one cold part's) exact code
//! range (pc_begin, pc_range), so its entries fill the same table (System V ABI / LSB "Exception
//! Frames"; FETCH, DSN 2021, uses the same source for function starts).

use vmmate_pe::image::dir;

use crate::Memory;
use crate::image::PeMemory;

pub const UNW_FLAG_EHANDLER: u8 = 1;
pub const UNW_FLAG_UHANDLER: u8 = 2;
pub const UNW_FLAG_CHAININFO: u8 = 4;

/// The deepest chain followed (Windows' unwinder has no fixed limit; real images use 1 or 2).
pub const MAX_CHAIN: usize = 32;

/// One `RUNTIME_FUNCTION`, as VAs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeFunction {
    pub begin: u64,
    pub end: u64,
    pub unwind: u64,
}

/// The parts of `UNWIND_INFO` discovery uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnwindInfo {
    pub version: u8,
    pub flags: u8,
    pub prolog_size: u8,
    pub code_count: u8,
    pub frame_register: u8,
    pub frame_offset: u8,
    /// Exception or termination handler (EHANDLER/UHANDLER).
    pub handler: Option<u64>,
    /// The entry this one continues (CHAININFO).
    pub chained: Option<RuntimeFunction>,
}

pub fn parse_unwind(m: &PeMemory<'_>, va: u64) -> Option<UnwindInfo> {
    let mut h = [0u8; 4];
    if m.read(va, &mut h) != 4 {
        return None;
    }
    let (version, flags) = (h[0] & 7, h[0] >> 3);
    if !(1..=2).contains(&version) {
        return None;
    }
    let tail = va + 4 + 2 * ((h[2] as u64 + 1) & !1);
    let mut info = UnwindInfo {
        version,
        flags,
        prolog_size: h[1],
        code_count: h[2],
        frame_register: h[3] & 15,
        frame_offset: h[3] >> 4,
        handler: None,
        chained: None,
    };
    if flags & UNW_FLAG_CHAININFO != 0 {
        let mut b = [0u8; 12];
        if m.read(tail, &mut b) != 12 {
            return None;
        }
        let w = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        info.chained = Some(RuntimeFunction {
            begin: m.va(w(0)),
            end: m.va(w(4)),
            unwind: m.va(w(8)),
        });
    } else if flags & (UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER) != 0 {
        info.handler = m.u32_at(tail).map(|r| m.va(r));
    }
    Some(info)
}

/// The exception directory of an x64 image, sorted by begin address.
pub struct Pdata {
    /// Filled from `.eh_frame` FDEs, not `.pdata`.
    pub from_eh_frame: bool,
    pub entries: Vec<RuntimeFunction>,
    /// For each entry, the index of its primary entry (itself when not chained; `None` when
    /// the chain is broken, loops or is too deep).
    pub primary: Vec<Option<usize>>,
    /// Handler addresses named by unwind info.
    pub handlers: Vec<u64>,
}

impl Pdata {
    pub fn empty() -> Pdata {
        Pdata {
            from_eh_frame: false,
            entries: Vec::new(),
            primary: Vec::new(),
            handlers: Vec::new(),
        }
    }

    pub fn parse(m: &PeMemory<'_>) -> Pdata {
        let mut p = Pdata::empty();
        if m.mode != crate::Mode::X64 {
            return Self::eh_frame(m);
        }
        // on ARM64EC the exception directory holds the x64 entries; the arm64 ones (8 bytes each)
        // are in the CHPE metadata's ExtraRFETable, which is not read
        let Some(d) = m.pe.dir(dir::EXCEPTION) else {
            return Self::eh_frame(m);
        };
        let n = (d.size / 12) as u64;
        let mut buf = [0u8; 12];
        for i in 0..n.min(crate::image::MAX_TABLE_ENTRIES as u64) {
            if m.read(m.va(d.rva) + i * 12, &mut buf) != 12 {
                break;
            }
            let w = |i: usize| u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
            let (b, e, u) = (w(0), w(4), w(8));
            if b >= e || !m.is_exec(m.va(b)) || !m.is_exec(m.va(e - 1)) {
                continue;
            }
            p.entries.push(RuntimeFunction {
                begin: m.va(b),
                end: m.va(e),
                unwind: m.va(u),
            });
        }
        p.entries.sort_unstable_by_key(|r| r.begin);
        p.entries.dedup_by_key(|r| r.begin);
        let infos: Vec<Option<UnwindInfo>> = p
            .entries
            .iter()
            .map(|r| parse_unwind(m, r.unwind))
            .collect();
        for info in infos.iter().flatten() {
            if let Some(h) = info.handler
                && m.is_exec(h)
            {
                p.handlers.push(h);
            }
        }
        p.handlers.sort_unstable();
        p.handlers.dedup();
        for i in 0..p.entries.len() {
            let mut cur = i;
            let mut ok = None;
            for _ in 0..MAX_CHAIN {
                match infos[cur] {
                    Some(UnwindInfo {
                        chained: Some(c), ..
                    }) => match p.find_begin(c.begin) {
                        Some(j) if j != cur => cur = j,
                        _ => break,
                    },
                    Some(_) => {
                        ok = Some(cur);
                        break;
                    }
                    None => break,
                }
            }
            p.primary.push(ok);
        }
        p
    }

    /// FDE ranges of an `.eh_frame` section (personality routines as handlers).
    pub fn eh_frame(m: &PeMemory<'_>) -> Pdata {
        let mut p = Pdata::empty();
        p.from_eh_frame = true;
        // GNU ld names it through the COFF string table ("/4"), which a mapped image lacks and
        // MS-style linkers truncate (".eh_fram"): parse every such candidate, keep the best
        let mut best: (Vec<(u64, u64)>, Vec<u64>) = (Vec::new(), Vec::new());
        for sec in m.pe.sections() {
            let name = sec.name_str();
            if !(name.starts_with(b".eh_fram") || name.starts_with(b"/"))
                || sec.characteristics & 0x2000_0000 != 0
            {
                continue;
            }
            let va = m.va(sec.virtual_address);
            let buf = m.backed(va, (sec.mapped_size() as u64).min(64 << 20));
            let mut h = Vec::new();
            let r = parse_eh_frame(m, buf, va, &mut h);
            if r.len() > best.0.len() {
                best = (r, h);
            }
        }
        let (mut ranges, handlers) = best;
        p.handlers = handlers;
        ranges.sort_unstable();
        ranges.dedup_by_key(|r| r.0);
        p.entries = ranges
            .into_iter()
            .map(|(begin, end)| RuntimeFunction {
                begin,
                end,
                unwind: 0,
            })
            .collect();
        p.primary = (0..p.entries.len()).map(Some).collect();
        p.handlers.sort_unstable();
        p.handlers.dedup();
        p
    }

    pub fn find_begin(&self, va: u64) -> Option<usize> {
        self.entries.binary_search_by_key(&va, |r| r.begin).ok()
    }

    /// The entry whose range holds `va`.
    pub fn containing(&self, va: u64) -> Option<usize> {
        let i = self.entries.partition_point(|r| r.begin <= va);
        (i > 0 && va < self.entries[i - 1].end).then(|| i - 1)
    }

    /// Whether entry `i` is a primary function entry (not a chained fragment).
    pub fn is_primary(&self, i: usize) -> bool {
        self.primary[i] == Some(i)
    }
}

/// Most FDEs read from one `.eh_frame`.
const MAX_FDES: usize = 1 << 20;

struct Rd<'b> {
    b: &'b [u8],
    p: usize,
}

impl Rd<'_> {
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let s = self.b.get(self.p..self.p.checked_add(N)?)?;
        self.p += N;
        s.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes::<1>().map(|b| b[0])
    }
    fn uleb(&mut self) -> Option<u64> {
        let (mut v, mut sh) = (0u64, 0);
        loop {
            let b = self.u8()?;
            if sh < 64 {
                v |= ((b & 0x7f) as u64) << sh;
            }
            sh += 7;
            if b & 0x80 == 0 {
                return Some(v);
            }
            if sh > 70 {
                return None;
            }
        }
    }
    fn sleb(&mut self) -> Option<i64> {
        let (mut v, mut sh) = (0i64, 0);
        loop {
            let b = self.u8()?;
            if sh < 64 {
                v |= ((b & 0x7f) as i64) << sh;
            }
            sh += 7;
            if b & 0x80 == 0 {
                if sh < 64 && b & 0x40 != 0 {
                    v |= -1i64 << sh;
                }
                return Some(v);
            }
            if sh > 70 {
                return None;
            }
        }
    }
    fn encoded_raw(&mut self, fmt: u8, m: &PeMemory<'_>) -> Option<u64> {
        Some(match fmt {
            0x00 if m.mode == crate::Mode::X64 => u64::from_le_bytes(self.bytes::<8>()?),
            0x00 | 0x03 | 0x0b => u32::from_le_bytes(self.bytes::<4>()?) as u64,
            0x01 => self.uleb()?,
            0x02 | 0x0a => u16::from_le_bytes(self.bytes::<2>()?) as u64,
            0x04 | 0x0c => u64::from_le_bytes(self.bytes::<8>()?),
            _ => return None,
        })
    }

    /// A DW_EH_PE-encoded pointer whose field sits at `field_va`: absolute and PC-relative
    /// applications only (an indirect or text/data-relative one is refused).
    fn encoded(&mut self, enc: u8, field_va: u64, m: &PeMemory<'_>) -> Option<u64> {
        if enc == 0xff || enc & 0x80 != 0 {
            return None;
        }
        let v: u64 = match enc & 0x0f {
            0x00 if m.mode == crate::Mode::X64 => u64::from_le_bytes(self.bytes::<8>()?),
            0x00 => u32::from_le_bytes(self.bytes::<4>()?) as u64,
            0x01 => self.uleb()?,
            0x02 => u16::from_le_bytes(self.bytes::<2>()?) as u64,
            0x03 => u32::from_le_bytes(self.bytes::<4>()?) as u64,
            0x04 | 0x0c => u64::from_le_bytes(self.bytes::<8>()?),
            0x09 => self.sleb()? as u64,
            0x0a => i16::from_le_bytes(self.bytes::<2>()?) as i64 as u64,
            0x0b => i32::from_le_bytes(self.bytes::<4>()?) as i64 as u64,
            _ => return None,
        };
        match enc & 0x70 {
            0x00 => Some(m.stored_ptr_to_va(v)),
            0x10 => Some(field_va.wrapping_add(v)),
            _ => None,
        }
    }
}

/// Walk the CIE/FDE records of an `.eh_frame` at `va`; returns FDE code ranges inside
/// executable memory and adds CIE personality routines to `handlers`.
fn parse_eh_frame(m: &PeMemory<'_>, b: &[u8], va: u64, handlers: &mut Vec<u64>) -> Vec<(u64, u64)> {
    use std::collections::HashMap;
    let mut out = Vec::new();
    // CIE offset -> FDE pointer encoding
    let mut cies: HashMap<usize, u8> = HashMap::new();
    let mut pos = 0usize;
    while pos + 4 <= b.len() && out.len() < MAX_FDES {
        let len = u32::from_le_bytes([b[pos], b[pos + 1], b[pos + 2], b[pos + 3]]) as usize;
        if len == 0 || len == 0xffff_ffff {
            break;
        }
        let start = pos + 4;
        let Some(end) = start.checked_add(len).filter(|&e| e <= b.len()) else {
            break;
        };
        let mut r = Rd {
            b: &b[..end],
            p: start,
        };
        let Some(id) = r.bytes::<4>().map(u32::from_le_bytes) else {
            break;
        };
        if id == 0 {
            if let Some(enc) = parse_cie(&mut r, m, va, handlers) {
                cies.insert(pos, enc);
            }
        } else if let Some(&enc) = start.checked_sub(id as usize).and_then(|c| cies.get(&c)) {
            let field = va + r.p as u64;
            let begin = r.encoded(enc, field, m);
            // pc_range has the format of the encoding, never its application
            let range = r.encoded_raw(enc & 0x0f, m);
            if let (Some(bg), Some(n)) = (begin, range)
                && n > 0
                && n < 1 << 28
                && m.is_exec(bg)
                && m.is_exec(bg + n - 1)
            {
                out.push((bg, bg + n));
            }
        }
        pos = end;
    }
    out
}

/// A CIE's FDE pointer encoding ('R', default absolute); records its personality routine.
fn parse_cie(r: &mut Rd<'_>, m: &PeMemory<'_>, va: u64, handlers: &mut Vec<u64>) -> Option<u8> {
    let version = r.u8()?;
    let s = r.p;
    while r.u8()? != 0 {}
    let aug = r.b[s..r.p - 1].to_vec();
    if aug.starts_with(b"eh") {
        r.encoded(0, 0, m)?;
    }
    r.uleb()?;
    r.sleb()?;
    if version == 1 {
        r.u8()?;
    } else {
        r.uleb()?;
    }
    let mut enc = 0u8;
    if aug.first() == Some(&b'z') {
        r.uleb()?;
        for &c in &aug[1..] {
            match c {
                b'R' => enc = r.u8()?,
                b'L' => {
                    r.u8()?;
                }
                b'P' => {
                    let penc = r.u8()?;
                    let field = va + r.p as u64;
                    if let Some(h) = r.encoded(penc, field, m)
                        && m.is_exec(h)
                    {
                        handlers.push(h);
                    }
                }
                b'S' | b'B' | b'G' => {}
                _ => return None,
            }
        }
    }
    Some(enc)
}

//! The persistent translated-code cache's file format and storage (x86-emulator.md 10.10,
//! increment 2; 10.32 for format 7). One file per (image identity, load base) in a directory per
//! codegen key: `<root>/<key>/<stamp>-<size>-<checksum>-<base>.tc`.
//!
//! Two formats; a process writes and reads one ([`super::tc`]'s `VMMATE_X86_TC_FORMAT`). The
//! codegen key covers the format's version, so the two never share a directory: a file of the
//! other format is never parsed, and the version field refuses one put there by hand.
//!
//! **Format 7 (the default): mapped, every record authenticated on its own.**
//! - A 128-byte header: [`MAGIC`], [`V7`], the codegen key, the image identity, the block count,
//!   the index and blob extents, at 96..112 a 16-byte HMAC-SHA256 tag over the header (domain
//!   `VMMXTC7H`, the tag field zero) under the environment's secret, and at 112..128 a random
//!   nonce (never zero; a file without one predates chained segments and is not used). A file
//!   whose header tag does not verify is not used at all (another environment's, a clone's).
//! - The index: one (rva, offset, length) per block, ascending by rva (a hint: see below).
//! - The blob: per block a 16-byte tag, then the record ([`encode_block`]). The tag is
//!   HMAC-SHA256 (domain `VMMXTC7R`) over the codegen key, the image identity, the rva and the
//!   record, so a record verifies only as itself: for that rva of that image under that key.
//! - The file is mapped read-only and shared ([`File::open7`]): the page cache holds one copy
//!   for every process of the environment, none of it in their dirty memory. Nothing is ever
//!   read from the mapping but through a fault-safe copy ([`super::xcopy`]) into private
//!   memory, and a record is verified after it is copied and used only as copied: whatever
//!   another process does to the file later (writes in place, truncation) changes nothing that
//!   was verified, and makes later reads fail or refuse, never crash. The index and header are
//!   never trusted: the header is copied and checked once, each index entry is copied and
//!   bounds-checked when read, and a record found through a wrong entry fails its tag.
//! - **Appended segments** (hygiene-3 lane): new blocks for a file
//!   that exists are appended after its valid end as one segment ([`append7`]), never by
//!   rewriting the file: a 64-byte segment header (magic `VMMXTCS7`, its own offset, the entry
//!   count and blob length, a 16-byte HMAC-SHA256 tag, domain `VMMXTC7C`, over the codegen key,
//!   the image identity, the previous tag in the chain (the file header's for the first
//!   segment, then the previous segment's), the header and the segment's index), the index, the
//!   blob of tagged records. The chain keeps a segment cut from an older version of the file
//!   from being spliced onto a newer one. A reader walks the segments after the header's extent ([`File::open7`]); the first
//!   one that does not verify, or reaches past the end, ends the walk: a torn tail (a writer
//!   killed mid-append, a power loss) is ignored and later overwritten. Bytes are only ever
//!   added past every mapping's verified range (the body is written before its header), so a
//!   mapping keeps what it verified. A later segment's record for an rva wins (one refused and
//!   recorded again). The file is rewritten whole ([`write7`], a compaction) only when it has
//!   [`SEGS_COMPACT`] segments or superseded records over a quarter of it.
//! - Rewrites never change a file in place: a new one is renamed over it ([`write_private_with`]),
//!   so a mapping keeps the file it mapped. Old records are copied into the new file with their
//!   tags as they are (never re-tagged): a merge launders nothing.
//!
//! **Format 6 (the fallback): read whole into memory, authenticated as a whole.**
//! - The same header but its 96..100 a CRC32C over the header (checksum field zero) and
//!   everything after it; the index; the blob of records without tags;
//! - on disk, a 32-byte HMAC-SHA256 trailer over everything before it under the environment's
//!   secret ([`seal`], [`unseal`]; x86-emulator.md 10.16). A file whose MAC does not verify is
//!   not read at all.
//!
//! Every offset, length and count is bounds-checked when read ([`File::parse`],
//! [`File::record`]); anything malformed is "no such block". The MACs guard against files this
//! environment's emulator did not write (planted by another environment's guest, or inherited by
//! a clone: each environment has its own secret).

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

pub(crate) const MAGIC: [u8; 8] = *b"VMMXTC\0\x01";
/// The format read whole into memory (the fallback).
pub(crate) const VERSION: u32 = 6;
/// The mapped format with a tag per record (the default).
pub(crate) const V7: u32 = 7;
pub(crate) const HEADER: usize = 128;
/// Files larger than this are neither read nor written.
pub(crate) const MAX_FILE: u64 = 512 << 20;
/// Bounds on one block record's parts (far above what the translator produces).
const MAX_CODE_WORDS: usize = 1 << 16;
const MAX_RUN_BYTES: usize = 1 << 16;
const MAX_LIST: usize = 1 << 14;
const MAX_DIGESTS: usize = 16;
/// The largest record [`BlockView::parse`] accepts (its fixed fields and every list at its bound).
pub(crate) const MAX_RECORD: usize = 56
    + 4 * (1 + MAX_CODE_WORDS)
    + 4 + 8 * MAX_LIST // relocs
    + 4 + 16 * MAX_LIST // hrelocs
    + 4 + 4 * MAX_LIST // grelocs
    + 4 + 12 * MAX_LIST // bounds
    + 4 + 8 * MAX_LIST // deps
    + 4 + 8 * MAX_LIST // ec
    + 4 + 12 * MAX_LIST // slots
    + 4 + 8 * MAX_LIST // ics
    + 4 + 8 * MAX_LIST // conts
    + 4 + 28 * MAX_DIGESTS
    + 4 + 12 * MAX_LIST + MAX_RUN_BYTES; // runs

/// The base a position-independent record's guest addresses are stored against
/// (x86-tso-cache.md): `CANON + rva` for an address in the block's image. Never a user address
/// (x64 user space is below 2^47), and it fits a fixed 48-bit immediate.
pub(crate) const CANON: u64 = 1 << 47;

/// What a host-address relocation stands for (translate::HostRel's kinds).
pub(crate) mod rel {
    pub const HINST: u8 = 0;
    pub const NATIVE_FN: u8 = 1;
    pub const NATIVE_AUX: u8 = 2;
    pub const BODY_SLOT: u8 = 3;
    pub const SYSCALL_EC: u8 = 4;
    pub const NATIVE_CTX: u8 = 5;
    /// A tier-2 function counter (translate::HostRel::T2Count): not an address, its slot is
    /// resolved at publish (tier2/func.rs).
    pub const T2_COUNT: u8 = 6;
    pub const COUNT: u8 = 7;
}

/// A PE image as found in memory: its header's identity fields and where it is mapped.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct ImageId {
    pub stamp: u32,
    pub size: u32,
    pub checksum: u32,
    pub base: u64,
}

impl ImageId {
    /// The file name of this image's cache.
    pub fn file_name(&self) -> String {
        format!(
            "{:08x}-{:08x}-{:08x}-{:x}.tc",
            self.stamp, self.size, self.checksum, self.base
        )
    }

    /// The file name of this image's hot-function profile (`hot/<stem>.hp`).
    pub fn hot_file_name(&self) -> String {
        format!(
            "{:08x}-{:08x}-{:08x}-{:x}.hp",
            self.stamp, self.size, self.checksum, self.base
        )
    }
}

// ---- CRC32C ----

/// CRC32C (Castagnoli) of `parts` concatenated.
pub(crate) fn crc32c(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for p in parts {
        c = crc_update(c, p);
    }
    !c
}

#[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
fn crc_update(mut c: u32, b: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let (words, rest) = b.as_chunks::<8>();
    for w in words {
        // SAFETY: the crc target feature is enabled for this build.
        c = unsafe { __crc32cd(c, u64::from_le_bytes(*w)) };
    }
    for &x in rest {
        // SAFETY: as above.
        c = unsafe { __crc32cb(c, x) };
    }
    c
}

#[cfg(not(all(target_arch = "aarch64", target_feature = "crc")))]
fn crc_update(mut c: u32, b: &[u8]) -> u32 {
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82f6_3b78
            } else {
                c >> 1
            };
        }
    }
    c
}

// ---- block records ----

/// A block to encode: its translation (unplaced: the stub-branch words are 0) and what a load
/// must check. `runs` are the guest (address, length) ranges it read, in any order and
/// overlapping (they are merged); `read` copies guest bytes (false: unreadable).
pub(crate) struct BlockIn<'a> {
    pub rva: u32,
    pub ninsts: u16,
    pub nhelpers: u16,
    pub body: Option<u32>,
    /// The translation's extent was limited by a page not execute-verified yet.
    pub limited: bool,
    pub hash: u64,
    pub guest_lo: u64,
    pub guest_end: u64,
    /// HeapT0's layout as the translation saw it (0: none registered).
    pub heap: u64,
    pub code: &'a [u32],
    /// (byte offset, BL rather than B, stub id)
    pub relocs: &'a [(u32, bool, u8)],
    /// (byte offset of the fixed sequence, [`rel`] kind, guest address)
    pub hrelocs: &'a [(u32, u8, u64)],
    /// Word offsets of the fixed 48-bit guest addresses (translate::Out::grelocs).
    pub grelocs: &'a [u32],
    /// 0: position-independent (guest addresses in the image as `CANON + rva`); else the image
    /// base the record's absolute addresses belong to (loaded only there).
    pub bound: u64,
    pub bounds: &'a [(u32, u64)],
    pub deps: &'a [u64],
    /// ARM64EC targets it transfers to directly (the native predicate's positive answers).
    pub ec: &'a [u64],
    /// Link slots: (byte offset, guest target, BL).
    pub slots: &'a [(u32, u64, bool)],
    /// Inline caches: (byte offset of the link slot, byte offset of the 8-byte literal)
    /// (translate::Out::ics; the literal is saved empty).
    pub ics: &'a [(u32, u32)],
    /// Call continuations: (byte offset of the continuation's NOP, byte offset of its dispatch
    /// exit) (translate::Out::conts, Config::call_cont).
    pub conts: &'a [(u32, u32)],
    pub digests: &'a [(ImageId, u64)],
    pub runs: &'a [(u64, u32)],
}

fn put32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// `runs` sorted and merged (overlapping or adjacent ranges become one).
pub(crate) fn merge_runs(runs: &[(u64, u32)]) -> Vec<(u64, u32)> {
    let mut v: Vec<(u64, u64)> = runs
        .iter()
        .filter(|r| r.1 != 0)
        .map(|&(a, n)| (a, a.saturating_add(n as u64)))
        .collect();
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for (a, e) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(e),
            _ => out.push((a, e)),
        }
    }
    out.into_iter()
        .map(|(a, e)| (a, (e - a).min(u32::MAX as u64) as u32))
        .collect()
}

/// Append `b`'s record to `out`. False (nothing appended) when a part is out of bounds or the
/// guest bytes cannot be read. `nstubs`: the number of stub ids (debug builds also refuse a
/// record that does not parse back).
pub(crate) fn encode_block(
    out: &mut Vec<u8>,
    b: &BlockIn,
    nstubs: u8,
    mut read: impl FnMut(&mut [u8], u64) -> bool,
) -> bool {
    let runs = merge_runs(b.runs);
    let run_bytes: usize = runs.iter().map(|r| r.1 as usize).sum();
    if b.code.is_empty()
        || b.code.len() > MAX_CODE_WORDS
        || runs.is_empty()
        || run_bytes > MAX_RUN_BYTES
        || b.relocs.len() > MAX_LIST
        || b.hrelocs.len() > MAX_LIST
        || b.grelocs.len() > MAX_LIST
        || b.bounds.len() > MAX_LIST
        || b.deps.len() > MAX_LIST
        || b.ec.len() > MAX_LIST
        || b.slots.len() > MAX_LIST
        || b.ics.len() > MAX_LIST
        || b.conts.len() > MAX_LIST
        || runs.len() > MAX_LIST
        || b.digests.len() > MAX_DIGESTS
    {
        return false;
    }
    let start = out.len();
    put32(out, b.rva);
    put32(out, b.ninsts as u32 | (b.nhelpers as u32) << 16);
    put32(out, b.body.is_some() as u32 | (b.limited as u32) << 1);
    put32(out, b.body.unwrap_or(0));
    put64(out, b.hash);
    put64(out, b.guest_lo);
    put64(out, b.guest_end);
    put64(out, b.heap);
    put64(out, b.bound);
    put32(out, b.code.len() as u32);
    for &w in b.code {
        put32(out, w);
    }
    put32(out, b.relocs.len() as u32);
    for &(off, bl, stub) in b.relocs {
        put32(out, off);
        put32(out, bl as u32 | (stub as u32) << 8);
    }
    put32(out, b.hrelocs.len() as u32);
    for &(off, kind, a) in b.hrelocs {
        put32(out, off);
        put32(out, kind as u32);
        put64(out, a);
    }
    put32(out, b.grelocs.len() as u32);
    for &w in b.grelocs {
        put32(out, w);
    }
    put32(out, b.bounds.len() as u32);
    for &(h, g) in b.bounds {
        put32(out, h);
        put64(out, g);
    }
    put32(out, b.deps.len() as u32);
    for &d in b.deps {
        put64(out, d);
    }
    put32(out, b.ec.len() as u32);
    for &d in b.ec {
        put64(out, d);
    }
    put32(out, b.slots.len() as u32);
    for &(off, t, call) in b.slots {
        put32(out, off | call as u32);
        put64(out, t);
    }
    put32(out, b.ics.len() as u32);
    for &(slot, lit) in b.ics {
        put32(out, slot);
        put32(out, lit);
    }
    put32(out, b.conts.len() as u32);
    for &(nop, exit) in b.conts {
        put32(out, nop);
        put32(out, exit);
    }
    put32(out, b.digests.len() as u32);
    for (id, d) in b.digests {
        put32(out, id.stamp);
        put32(out, id.size);
        put32(out, id.checksum);
        put64(out, id.base);
        put64(out, *d);
    }
    put32(out, runs.len() as u32);
    for &(a, n) in &runs {
        put64(out, a);
        put32(out, n);
        let at = out.len();
        out.resize(at + n as usize, 0);
        if !read(&mut out[at..], a) {
            out.truncate(start);
            return false;
        }
    }
    // (debug builds: a record that would not parse back is not kept)
    if cfg!(debug_assertions) && BlockView::parse(&out[start..], nstubs).is_none() {
        out.truncate(start);
        return false;
    }
    true
}

/// A bounds-checked reader over a byte slice.
struct Rd<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.b.get(self.at..end)?;
        self.at = end;
        Some(s)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    /// A count (at most `max`) and that many `size`-byte entries.
    fn list(&mut self, size: usize, max: usize) -> Option<(usize, &'a [u8])> {
        let n = self.u32()? as usize;
        if n > max {
            return None;
        }
        Some((n, self.take(n.checked_mul(size)?)?))
    }
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn le64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// A validated block record, borrowing the file's bytes.
#[derive(Clone, Copy)]
pub(crate) struct BlockView<'a> {
    pub rva: u32,
    pub ninsts: u16,
    pub nhelpers: u16,
    pub body: Option<u32>,
    pub limited: bool,
    pub hash: u64,
    pub guest_lo: u64,
    pub guest_end: u64,
    pub heap: u64,
    /// 0: position-independent; else the only image base it loads at.
    pub bound: u64,
    /// The image base a position-independent record is read for ([`BlockView::at`]; 0: as
    /// stored).
    base: u64,
    code: &'a [u8],
    relocs: &'a [u8],
    hrelocs: &'a [u8],
    grelocs: &'a [u8],
    bounds: &'a [u8],
    deps: &'a [u8],
    ec: &'a [u8],
    slots: &'a [u8],
    ics: &'a [u8],
    conts: &'a [u8],
    digests: &'a [u8],
    runs: &'a [u8],
    nruns: usize,
}

impl<'a> BlockView<'a> {
    /// Parse and validate one record. `nstubs`: the number of stub ids.
    pub fn parse(b: &'a [u8], nstubs: u8) -> Option<BlockView<'a>> {
        let mut r = Rd { b, at: 0 };
        let rva = r.u32()?;
        let n = r.u32()?;
        let flags = r.u32()?;
        let (has_body, limited) = (flags & 1, flags & 2 != 0);
        let body = r.u32()?;
        let hash = r.u64()?;
        let guest_lo = r.u64()?;
        let guest_end = r.u64()?;
        let heap = r.u64()?;
        let bound = r.u64()?;
        let (ncode, code) = r.list(4, MAX_CODE_WORDS)?;
        let (_, relocs) = r.list(8, MAX_LIST)?;
        let (_, hrelocs) = r.list(16, MAX_LIST)?;
        let (_, grelocs) = r.list(4, MAX_LIST)?;
        let (_, bounds) = r.list(12, MAX_LIST)?;
        let (_, deps) = r.list(8, MAX_LIST)?;
        let (_, ec) = r.list(8, MAX_LIST)?;
        let (_, slots) = r.list(12, MAX_LIST)?;
        let (_, ics) = r.list(8, MAX_LIST)?;
        let (_, conts) = r.list(8, MAX_LIST)?;
        let (_, digests) = r.list(28, MAX_DIGESTS)?;
        let nruns = r.u32()? as usize;
        if nruns == 0 || nruns > MAX_LIST {
            return None;
        }
        let runs_at = r.at;
        let mut total = 0usize;
        for _ in 0..nruns {
            r.u64()?;
            let len = r.u32()? as usize;
            total = total.checked_add(len)?;
            if len == 0 || total > MAX_RUN_BYTES {
                return None;
            }
            r.take(len)?;
        }
        let runs = &b[runs_at..r.at];
        if r.at != b.len() || ncode == 0 || flags > 3 || guest_lo > guest_end {
            return None;
        }
        let code_bytes = 4 * ncode as u64;
        if has_body == 1 && (body as u64 >= code_bytes || body % 4 != 0) {
            return None;
        }
        let word = |k: usize| le32(code, 4 * k);
        for e in relocs.as_chunks::<8>().0.iter() {
            let (off, x) = (le32(e, 0), le32(e, 4));
            // a stub branch: word aligned, in the code, encoded as 0 until placed
            if off % 4 != 0
                || off as u64 >= code_bytes
                || x & !0xffff != 0
                || x & 0xfe != 0
                || (x >> 8) as u8 >= nstubs
                || word(off as usize / 4) != 0
            {
                return None;
            }
        }
        for e in hrelocs.as_chunks::<16>().0.iter() {
            let (off, kind) = (le32(e, 0), le32(e, 4));
            if off % 4 != 0 || off as u64 + 16 > code_bytes || kind >= rel::COUNT as u32 {
                return None;
            }
            let k = off as usize / 4;
            if kind == rel::T2_COUNT as u32 {
                // (the countdown's six words: NOP or its patch, then the ADD the resolve checks)
                if off as u64 + 24 > code_bytes || word(k + 1) != super::tier2::func::ADD_X16 {
                    return None;
                }
                continue;
            }
            let ws: [u32; 4] = std::array::from_fn(|j| word(k + j));
            super::a64::mov_imm_fixed_value(&ws, 0)?;
        }
        for e in grelocs.as_chunks::<4>().0.iter() {
            // a fixed MOVZ + 2 MOVK inside the code
            let k = le32(e, 0) as usize;
            if k as u64 + 3 > ncode as u64 {
                return None;
            }
            let ws: [u32; 3] = std::array::from_fn(|j| word(k + j));
            super::a64::mov_imm_fixed48_value(&ws, 0)?;
        }
        let mut last = 0u32;
        for (i, e) in bounds.as_chunks::<12>().0.iter().enumerate() {
            let h = le32(e, 0);
            if h as u64 >= code_bytes || (i > 0 && h < last) {
                return None;
            }
            last = h;
        }
        for e in slots.as_chunks::<12>().0 {
            // a slot: word aligned (bit 0: BL), in the code, a B or BL (to its exit stub)
            let x = le32(e, 0);
            let off = x & !3;
            if x & 2 != 0 || off as u64 >= code_bytes {
                return None;
            }
            let w = word(off as usize / 4);
            if w & 0x7c00_0000 != 0x1400_0000 || (w >> 31 == 1) != (x & 1 != 0) {
                return None;
            }
        }
        for e in ics.as_chunks::<8>().0 {
            // an inline cache: its link slot a B or BL in the code, its literal 8 bytes inside
            // it, 8-aligned (the block starts 16-aligned: CodeCache::push)
            let (slot, lit) = (le32(e, 0), le32(e, 4));
            if slot % 4 != 0
                || slot as u64 >= code_bytes
                || word(slot as usize / 4) & 0x7c00_0000 != 0x1400_0000
                || lit % 8 != 0
                || lit as u64 + 8 > code_bytes
            {
                return None;
            }
        }
        for e in conts.as_chunks::<8>().0 {
            // a call continuation: a NOP in the code (a drop turns it into a branch to its
            // exit), its exit a word after it inside the block (exit tails follow the body,
            // and a branch to itself would hang the thread that returns there)
            let (nop, exit) = (le32(e, 0), le32(e, 4));
            if nop % 4 != 0
                || nop as u64 >= code_bytes
                || word(nop as usize / 4) != super::a64::NOP
                || exit % 4 != 0
                || exit <= nop
                || exit as u64 >= code_bytes
            {
                return None;
            }
        }
        Some(BlockView {
            rva,
            ninsts: n as u16,
            nhelpers: (n >> 16) as u16,
            body: (has_body == 1).then_some(body),
            limited,
            hash,
            guest_lo,
            guest_end,
            heap,
            bound,
            base: 0,
            code,
            relocs,
            hrelocs,
            grelocs,
            bounds,
            deps,
            ec,
            slots,
            ics,
            conts,
            digests,
            runs,
            nruns,
        })
    }

    /// This record as read for the image at `base`: a position-independent one with its guest
    /// addresses moved there; a base-bound one only at its own base (None elsewhere).
    pub fn at(self, base: u64) -> Option<BlockView<'a>> {
        if self.bound != 0 {
            return (self.bound == base).then_some(self);
        }
        if base == 0 || base >= CANON {
            return None;
        }
        let mut v = self;
        v.base = base;
        v.guest_lo = v.g(v.guest_lo);
        v.guest_end = v.g(v.guest_end);
        Some(v)
    }

    /// A stored guest address as read for this view's base.
    pub fn g(&self, a: u64) -> u64 {
        if self.base != 0 && a >= CANON {
            // (wrapping: a record is trusted only as far as its tag; a value past the image
            // becomes an address the page and byte checks refuse)
            a.wrapping_sub(CANON).wrapping_add(self.base)
        } else {
            a
        }
    }

    /// Word offsets of the fixed 48-bit guest addresses in the code.
    pub fn grelocs(&self) -> impl Iterator<Item = u32> + 'a {
        self.grelocs.as_chunks::<4>().0.iter().map(|e| le32(e, 0))
    }

    /// The (unplaced) code.
    pub fn code(&self) -> impl Iterator<Item = u32> + 'a {
        self.code.as_chunks::<4>().0.iter().map(|w| le32(w, 0))
    }

    /// (byte offset, BL, stub id)
    pub fn relocs(&self) -> impl Iterator<Item = (u32, bool, u8)> + 'a {
        self.relocs
            .as_chunks::<8>()
            .0
            .iter()
            .map(|e| (le32(e, 0), e[4] & 1 != 0, e[5]))
    }

    /// (byte offset, kind, guest address)
    pub fn hrelocs(&self) -> impl Iterator<Item = (u32, u8, u64)> + 'a {
        let v = *self;
        self.hrelocs
            .as_chunks::<16>()
            .0
            .iter()
            .map(move |e| (le32(e, 0), e[4], v.g(le64(e, 8))))
    }

    pub fn bounds(&self) -> impl Iterator<Item = (u32, u64)> + 'a {
        let v = *self;
        self.bounds
            .as_chunks::<12>()
            .0
            .iter()
            .map(move |e| (le32(e, 0), v.g(le64(e, 4))))
    }

    /// (byte offset, guest target, BL)
    /// Inline caches: (link slot, literal) byte offsets.
    pub fn ics(&self) -> impl Iterator<Item = (u32, u32)> + 'a {
        self.ics
            .as_chunks::<8>()
            .0
            .iter()
            .map(|e| (le32(e, 0), le32(e, 4)))
    }

    /// Call continuations: (NOP, exit) byte offsets.
    pub fn conts(&self) -> impl Iterator<Item = (u32, u32)> + 'a {
        self.conts
            .as_chunks::<8>()
            .0
            .iter()
            .map(|e| (le32(e, 0), le32(e, 4)))
    }

    pub fn slots(&self) -> impl Iterator<Item = (u32, u64, bool)> + 'a {
        let v = *self;
        self.slots
            .as_chunks::<12>()
            .0
            .iter()
            .map(move |e| (le32(e, 0) & !3, v.g(le64(e, 4)), le32(e, 0) & 1 != 0))
    }

    pub fn ec(&self) -> impl Iterator<Item = u64> + 'a {
        let v = *self;
        self.ec
            .as_chunks::<8>()
            .0
            .iter()
            .map(move |e| v.g(le64(e, 0)))
    }

    pub fn deps(&self) -> impl Iterator<Item = u64> + 'a {
        let v = *self;
        self.deps
            .as_chunks::<8>()
            .0
            .iter()
            .map(move |e| v.g(le64(e, 0)))
    }

    pub fn digests(&self) -> impl Iterator<Item = (ImageId, u64)> + 'a {
        let v = *self;
        self.digests.as_chunks::<28>().0.iter().map(move |e| {
            (
                ImageId {
                    stamp: le32(e, 0),
                    size: le32(e, 4),
                    checksum: le32(e, 8),
                    base: v.g(le64(e, 12)),
                },
                le64(e, 20),
            )
        })
    }

    /// The guest bytes the translation read: (address, bytes).
    pub fn runs(&self) -> Runs<'a> {
        Runs {
            b: self.runs,
            left: self.nruns,
            view: *self,
        }
    }
}

/// Iterator over a record's runs (validated by [`BlockView::parse`]).
pub(crate) struct Runs<'a> {
    b: &'a [u8],
    left: usize,
    view: BlockView<'a>,
}

impl<'a> Iterator for Runs<'a> {
    type Item = (u64, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let a = self.view.g(le64(self.b, 0));
        let n = le32(self.b, 8) as usize;
        let bytes = &self.b[12..12 + n];
        self.b = &self.b[12 + n..];
        Some((a, bytes))
    }
}

// ---- files ----

/// Where a file's bytes are: a private copy (format 6, verified whole; or format 7 when it could
/// not be mapped), or a read-only shared mapping (format 7), which another process may change
/// or truncate under us: it is only ever read through [`super::xcopy::copy`].
enum Store {
    Heap(Vec<u8>),
    Map { at: *const u8, len: usize },
}

// SAFETY: the mapping is read-only, never written through, unmapped only when dropped; every
// read of it is a fault-safe copy, so any thread may read it concurrently.
unsafe impl Send for Store {}
// SAFETY: as above.
unsafe impl Sync for Store {}

impl Store {
    fn len(&self) -> usize {
        match self {
            Store::Heap(v) => v.len(),
            Store::Map { len, .. } => *len,
        }
    }

    /// Copy `dst.len()` bytes at `off`; false when out of bounds or (a mapping truncated by
    /// another process) the copy faulted.
    fn read(&self, off: usize, dst: &mut [u8]) -> bool {
        let Some(end) = off.checked_add(dst.len()) else {
            return false;
        };
        if end > self.len() {
            return false;
        }
        match self {
            Store::Heap(v) => {
                dst.copy_from_slice(&v[off..end]);
                true
            }
            Store::Map { at, .. } => super::xcopy::copy(dst, *at as u64 + off as u64),
        }
    }

    /// Write `len` bytes at `off` to `f` (a mapping's pages straight from the page cache: a
    /// truncated one fails with EFAULT, no signal).
    fn write_to(&self, f: &mut std::fs::File, off: usize, len: usize) -> bool {
        let Some(end) = off.checked_add(len) else {
            return false;
        };
        if end > self.len() {
            return false;
        }
        match self {
            Store::Heap(v) => f.write_all(&v[off..end]).is_ok(),
            Store::Map { at, .. } => {
                use std::os::fd::AsRawFd;
                let mut done = 0usize;
                while done < len {
                    // SAFETY: inside our live mapping; the kernel copies it (EFAULT where the
                    // file no longer has pages).
                    let r = unsafe {
                        libc::write(
                            f.as_raw_fd(),
                            at.add(off + done) as *const libc::c_void,
                            (len - done).min(64 << 20),
                        )
                    };
                    if r <= 0 {
                        if r < 0
                            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
                        {
                            continue;
                        }
                        return false;
                    }
                    done += r as usize;
                }
                true
            }
        }
    }

    fn is_mapped(&self) -> bool {
        matches!(self, Store::Map { .. })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Store::Map { at, len } = *self {
            // SAFETY: our own mapping of `len` bytes, dropped once.
            unsafe { libc::munmap(at as *mut libc::c_void, len) };
        }
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// mach/mach_vm.h.
    fn mach_vm_protect(
        target_task: libc::mach_port_t,
        address: u64,
        size: u64,
        set_maximum: libc::boolean_t,
        new_protection: libc::vm_prot_t,
    ) -> libc::kern_return_t;
}

/// Lower the maximum protection of `[at, at+len)` (our mapping) to read-only, so it can never
/// be made writable or executable.
#[cfg(target_os = "macos")]
fn read_only_max(at: u64, len: usize) -> bool {
    // SAFETY: a range of our own mapping in our own task.
    unsafe {
        #[allow(
            deprecated,
            reason = "libc marks its Mach bindings deprecated in favour of the mach2 crate; these calls are stable kernel ABI"
        )]
        let task = libc::mach_task_self();
        mach_vm_protect(task, at, len as u64, 1, libc::VM_PROT_READ) == 0
    }
}

/// Linux has no maximum protection: the mapping is made read-only (the Linux build is a test
/// harness).
#[cfg(not(target_os = "macos"))]
fn read_only_max(at: u64, len: usize) -> bool {
    // SAFETY: a range of our own mapping.
    unsafe { libc::mprotect(at as *mut libc::c_void, len, libc::PROT_READ) == 0 }
}

/// Format 7's per-file authentication: the environment's secret and the codegen key the tags
/// bind.
struct Auth {
    secret: [u8; 32],
    key: [u8; 16],
}

/// A cache file, its header validated: format 6 in memory (verified whole, index validated),
/// or format 7, mapped or in memory, whose index entries and records are checked one by one
/// when read ([`File::record`]).
pub(crate) struct File {
    store: Store,
    pub id: ImageId,
    /// the header's extent: its index and blob (entries `0..n`)
    index_at: usize,
    n: usize,
    blob_at: usize,
    blob_len: usize,
    /// format 7 (None: format 6)
    auth: Option<Auth>,
    /// format 7: the appended segments' blobs (offset, length), oldest first
    segs: Vec<(usize, usize)>,
    /// their entries (entries `n..`), by rva, the newest segment's for an rva
    extra: Vec<Extra>,
    /// bytes of segment records a later segment superseded
    seg_garbage: u64,
    /// the end of the last segment that verified (where the next one goes)
    end: usize,
    /// format 7: the tag the next segment's tag chains from (the header's, then each
    /// verified segment's in turn)
    chain: [u8; TAG],
    /// (device, inode) of the file opened
    ident: (u64, u64),
}

/// An appended segment's index entry, copied when the file is opened.
#[derive(Clone, Copy, Debug)]
struct Extra {
    rva: u32,
    seg: u32,
    off: u32,
    len: u32,
}

/// Length of an appended segment's header.
pub(crate) const SEG_HEADER: usize = 64;
const SEG_MAGIC: &[u8; 8] = b"VMMXTCS7";
/// (`VMMXTC7S` was hygiene-3's, before the chain: its segments no longer verify, so they are a
/// torn tail, cut by the next append and their blocks recorded again)
const DOMAIN_SEG: &[u8; 8] = b"VMMXTC7C";
/// Segments a reader walks at most (a writer compacts long before: [`SEGS_COMPACT`]).
const SEGS_MAX: usize = 256;
/// A file with this many segments is rewritten whole by its next writer.
pub(crate) const SEGS_COMPACT: usize = 64;

/// One block's record, copied out of its file and (format 7) verified: the rva its index entry
/// names, and the record bytes.
pub(crate) struct Record {
    pub rva: u32,
    buf: Vec<u8>,
    at: usize,
}

impl Record {
    /// A record held in memory (a staged one): `buf` is the record itself.
    pub(crate) fn owned(rva: u32, buf: Vec<u8>) -> Record {
        Record { rva, buf, at: 0 }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf[self.at..]
    }

    /// The record validated; None when malformed or its rva disagrees with the index.
    pub fn view(&self, nstubs: u8) -> Option<BlockView<'_>> {
        BlockView::parse(self.bytes(), nstubs).filter(|b| b.rva == self.rva)
    }
}

/// Why [`File::record`] has no record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RecErr {
    /// no such entry, or its extent is outside the blob
    Bounds,
    /// the copy faulted (the mapped file was truncated)
    Fault,
    /// format 7: its tag does not verify
    Mac,
}

/// Why [`File::open7`] has no file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum OpenErr {
    /// no file, not a private regular file, unreadable
    Missing,
    /// a malformed header, another version, key or image
    Malformed,
    /// the header's tag does not verify (another secret)
    Mac,
}

impl File {
    /// Validate `data` (format 6, its MAC already checked) as the file of image `id` for
    /// codegen key `key`.
    pub fn parse(data: Vec<u8>, key: &[u8; 16], id: &ImageId) -> Option<File> {
        if data.len() < HEADER || data.len() as u64 > MAX_FILE {
            return None;
        }
        let h = &data[..HEADER];
        if h[..8] != MAGIC || le32(h, 8) != VERSION || h[16..32] != key[..] {
            return None;
        }
        let fid = ImageId {
            stamp: le32(h, 32),
            size: le32(h, 36),
            checksum: le32(h, 40),
            base: le64(h, 48),
        };
        // (padding must be zero: free for fields of a later version)
        if fid != *id
            || h[12..16] != [0; 4]
            || h[44..48] != [0; 4]
            || h[60..64] != [0; 4]
            || h[100..HEADER].iter().any(|&b| b != 0)
        {
            return None;
        }
        let n = le32(h, 56) as usize;
        let (io, il, bo, bl) = (le64(h, 64), le64(h, 72), le64(h, 80), le64(h, 88));
        let len = data.len() as u64;
        if io != HEADER as u64
            || il != 12 * n as u64
            || bo != io.checked_add(il)?
            || bo.checked_add(bl)? != len
            || bl > u32::MAX as u64
        {
            return None;
        }
        let mut hz = [0u8; HEADER];
        hz.copy_from_slice(h);
        hz[96..100].fill(0);
        if crc32c(&[&hz, &data[HEADER..]]) != le32(h, 96) {
            return None;
        }
        let f = File {
            index_at: io as usize,
            n,
            blob_at: bo as usize,
            blob_len: bl as usize,
            id: fid,
            store: Store::Heap(data),
            auth: None,
            segs: Vec::new(),
            extra: Vec::new(),
            seg_garbage: 0,
            end: len as usize,
            chain: [0; TAG],
            ident: (0, 0),
        };
        // strictly ascending rvas, records inside the blob
        let mut last = None;
        for k in 0..n {
            let (rva, off, rl) = f.entry(k)?;
            if last.is_some_and(|l| rva <= l) || off as u64 + rl as u64 > f.blob_len as u64 {
                return None;
            }
            last = Some(rva);
        }
        Some(f)
    }

    /// Open `path` as the format-7 file of image `id` for codegen key `key` under `secret`: a
    /// private regular file (as [`read_private`] requires), its header copied and checked
    /// (tag included). `map`: map it read-only and shared (only when a fault in a fault-safe
    /// copy ends the copy, [`super::fault::copies_recover`]), else (or if mapping fails) read it
    /// into memory. Nothing past the header is checked here.
    pub fn open7(
        path: &std::path::Path,
        key: &[u8; 16],
        id: &ImageId,
        secret: &[u8; 32],
        map: bool,
    ) -> Result<File, OpenErr> {
        Self::open7_of(path, key, id, secret, map, uid())
    }

    fn open7_of(
        path: &std::path::Path,
        key: &[u8; 16],
        id: &ImageId,
        secret: &[u8; 32],
        map: bool,
        owner: u32,
    ) -> Result<File, OpenErr> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::FileExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| OpenErr::Missing)?;
        let m = f.metadata().map_err(|_| OpenErr::Missing)?;
        if !m.file_type().is_file()
            || m.uid() != owner
            || m.permissions().mode() & 0o077 != 0
            || m.len() > MAX_FILE
        {
            return Err(OpenErr::Missing);
        }
        let len = m.len() as usize;
        if len < HEADER {
            return Err(OpenErr::Malformed);
        }
        let mut h = [0u8; HEADER];
        f.read_exact_at(&mut h, 0).map_err(|_| OpenErr::Missing)?;
        let (n, blob_len) = check_header7(&h, key, id, secret, len)?;
        let ident = (m.dev(), m.ino());
        let mapped = if map {
            // SAFETY: a fresh read-only shared mapping of our open file (never executable,
            // never MAP_JIT, never handed to a VM); unmapped by Store's drop.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            // the mapping's maximum protection lowered to read-only (a shared mapping of a file
            // opened read-only may otherwise be made executable later): if that fails, the
            // mapping is not used
            if p != libc::MAP_FAILED && !read_only_max(p as u64, len) {
                // SAFETY: our own fresh mapping, not used.
                unsafe { libc::munmap(p, len) };
                return Self::open7_heap(f, len, n, blob_len, key, id, secret, ident);
            }
            if p != libc::MAP_FAILED {
                // the index and records are read under the translation lock too (lookups,
                // loads at a link and of successors): the file's pages are brought into the
                // page cache now, ahead of that (read-ahead only, no wait; no more I/O than
                // format 6's whole read, and none at all when another process has them)
                // SAFETY: our own mapping.
                unsafe {
                    libc::madvise(p, len, libc::MADV_WILLNEED);
                }
            }
            (p != libc::MAP_FAILED).then_some(Store::Map {
                at: p as *const u8,
                len,
            })
        } else {
            None
        };
        let store = match mapped {
            Some(s) => s,
            None => return Self::open7_heap(f, len, n, blob_len, key, id, secret, ident),
        };
        Ok(Self::of7(store, id, n, blob_len, key, secret, ident))
    }

    /// A format-7 file in `store` (its header checked: `n` entries, `blob_len` bytes of blob),
    /// with the appended segments that verify.
    fn of7(
        store: Store,
        id: &ImageId,
        n: usize,
        blob_len: usize,
        key: &[u8; 16],
        secret: &[u8; 32],
        ident: (u64, u64),
    ) -> File {
        let mut f = File {
            store,
            id: *id,
            index_at: HEADER,
            n,
            blob_at: HEADER + 12 * n,
            blob_len,
            auth: Some(Auth {
                secret: *secret,
                key: *key,
            }),
            segs: Vec::new(),
            extra: Vec::new(),
            seg_garbage: 0,
            end: HEADER + 12 * n + blob_len,
            chain: [0; TAG],
            ident,
        };
        f.walk_segments();
        f
    }

    /// Read the segments appended after the header's extent: each one's header and index
    /// copied and verified (tag, order, extents); the first that does not ends the walk (a torn
    /// tail). Fills `segs`, `extra` (newest wins), `seg_garbage` and `end`.
    fn walk_segments(&mut self) {
        let Some(a) = &self.auth else { return };
        let (secret, key) = (a.secret, a.key);
        let len = self.store.len();
        // the chain starts at the header's tag (verified when the file was opened)
        let mut chain = [0u8; TAG];
        if !self.store.read(96, &mut chain) {
            return;
        }
        let mut all: Vec<Extra> = Vec::new();
        let mut pos = self.end;
        while self.segs.len() < SEGS_MAX && pos + SEG_HEADER <= len {
            let mut h = [0u8; SEG_HEADER];
            if !self.store.read(pos, &mut h) {
                break;
            }
            let n = le32(&h, 16) as usize;
            let bl = le64(&h, 24);
            let room = (len - pos - SEG_HEADER) as u64;
            if &h[..8] != SEG_MAGIC
                || le64(&h, 8) != pos as u64
                || h[20..24] != [0; 4]
                || h[48..].iter().any(|&b| b != 0)
                || n == 0
                || 12 * n as u64 > room
                || bl > room - 12 * n as u64
                || bl > u32::MAX as u64
            {
                break;
            }
            let mut idx = vec![0u8; 12 * n];
            if !self.store.read(pos + SEG_HEADER, &mut idx) {
                break;
            }
            if !ct_eq(
                &seg_tag(&secret, &key, &self.id, &chain, &h, &idx),
                &h[32..32 + TAG],
            ) {
                break;
            }
            // records back to back, ascending rvas (as [`append7`] writes them)
            let seg = self.segs.len() as u32;
            let mut at = 0u64;
            let mut last = None;
            let mut ents = Vec::with_capacity(n);
            for e in idx.as_chunks::<12>().0 {
                let (rva, off, rl) = (le32(e, 0), le32(e, 4), le32(e, 8));
                if last.is_some_and(|l| rva <= l)
                    || rl as usize <= TAG
                    || rl as usize > TAG + MAX_RECORD
                    || off as u64 != at
                {
                    break;
                }
                last = Some(rva);
                at += rl as u64;
                ents.push(Extra {
                    rva,
                    seg,
                    off,
                    len: rl,
                });
            }
            if ents.len() != n || at != bl {
                break;
            }
            let blob_at = pos + SEG_HEADER + 12 * n;
            self.segs.push((blob_at, bl as usize));
            all.extend(ents);
            pos = blob_at + bl as usize;
            chain.copy_from_slice(&h[32..32 + TAG]);
        }
        self.end = pos;
        self.chain = chain;
        // by rva, the newest segment's first: the older ones are garbage
        all.sort_by(|x, y| x.rva.cmp(&y.rva).then(y.seg.cmp(&x.seg)));
        let mut garbage = 0u64;
        all.dedup_by(|later, kept| {
            let dup = later.rva == kept.rva;
            if dup {
                garbage += later.len as u64;
            }
            dup
        });
        self.extra = all;
        self.seg_garbage = garbage;
    }

    /// Appended segments that verified.
    #[cfg(test)]
    pub fn segments(&self) -> usize {
        self.segs.len()
    }

    /// Bytes of the file past its last verified segment (a torn tail).
    #[cfg(test)]
    pub fn torn(&self) -> usize {
        self.store.len().saturating_sub(self.end)
    }

    /// Bytes of records a later segment's record for the same rva superseded.
    pub fn garbage(&self) -> u64 {
        let mut g = self.seg_garbage;
        for e in &self.extra {
            if let Some(k) = self.find_base(e.rva)
                && let Some((_, _, l)) = self.entry(k)
            {
                g += l as u64;
            }
        }
        g
    }

    /// Should the next writer rewrite the file whole (many segments, or a quarter of it
    /// superseded)?
    pub fn wants_compaction(&self) -> bool {
        self.segs.len() >= SEGS_COMPACT || self.garbage().saturating_mul(4) > self.end as u64
    }

    /// [`File::open7`] into memory: the length the header was checked against, or nothing.
    #[allow(
        clippy::too_many_arguments,
        reason = "the parts of a checked header, passed on"
    )]
    fn open7_heap(
        f: std::fs::File,
        len: usize,
        n: usize,
        blob_len: usize,
        key: &[u8; 16],
        id: &ImageId,
        secret: &[u8; 32],
        ident: (u64, u64),
    ) -> Result<File, OpenErr> {
        use std::io::{Read, Seek};
        let mut f = f;
        f.seek(std::io::SeekFrom::Start(0))
            .map_err(|_| OpenErr::Missing)?;
        let mut v = Vec::with_capacity(len);
        (&f).take(len as u64 + 1)
            .read_to_end(&mut v)
            .map_err(|_| OpenErr::Missing)?;
        if v.len() != len {
            return Err(OpenErr::Malformed);
        }
        Ok(Self::of7(
            Store::Heap(v),
            id,
            n,
            blob_len,
            key,
            secret,
            ident,
        ))
    }

    /// Is the file mapped (not a private copy)?
    pub fn mapped(&self) -> bool {
        self.store.is_mapped()
    }

    /// The file's size in bytes.
    pub fn size(&self) -> usize {
        self.store.len()
    }

    /// Index entry `k`: (rva, offset, length), copied (None: `k` out of range, or the copy
    /// faulted). Format 7's entries are hints: [`File::record`] checks what it reads.
    fn entry(&self, k: usize) -> Option<(u32, u32, u32)> {
        if k >= self.n {
            let e = self.extra.get(k - self.n)?;
            return Some((e.rva, e.off, e.len));
        }
        let mut e = [0u8; 12];
        if !self.store.read(self.index_at + 12 * k, &mut e) {
            return None;
        }
        Some((le32(&e, 0), le32(&e, 4), le32(&e, 8)))
    }

    pub fn len(&self) -> usize {
        self.n + self.extra.len()
    }

    /// Entry `k`'s blob: (offset, length).
    fn blob_of(&self, k: usize) -> (usize, usize) {
        match k.checked_sub(self.n) {
            None => (self.blob_at, self.blob_len),
            Some(x) => self
                .extra
                .get(x)
                .map_or((0, 0), |e| self.segs[e.seg as usize]),
        }
    }

    /// The index entry of the block at `rva`: an appended segment's (the newest), else the
    /// header's (binary search; in an index damaged out of order it may miss, never find
    /// another rva).
    pub fn find(&self, rva: u32) -> Option<usize> {
        if let Ok(x) = self.extra.binary_search_by_key(&rva, |e| e.rva) {
            return Some(self.n + x);
        }
        self.find_base(rva)
    }

    /// [`File::find`] in the header's index only.
    fn find_base(&self, rva: u32) -> Option<usize> {
        let (mut lo, mut hi) = (0usize, self.n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let r = self.entry(mid)?.0;
            if r == rva {
                return Some(mid);
            }
            if r < rva {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        None
    }

    /// Index entry `k`'s rva, as the index says now.
    pub fn entry_rva(&self, k: usize) -> Option<u32> {
        self.entry(k).map(|e| e.0)
    }

    /// Block `k`'s rva (format 6, validated by [`File::parse`]).
    pub fn rva(&self, k: usize) -> u32 {
        self.entry(k).map_or(0, |e| e.0)
    }

    /// Block `k`'s record bytes in place (format 6: not validated; `k` < [`File::len`]).
    pub fn raw(&self, k: usize) -> &[u8] {
        let Store::Heap(data) = &self.store else {
            return &[];
        };
        let Some((_, off, len)) = self.entry(k) else {
            return &[];
        };
        let at = self.blob_of(k).0 + off as usize;
        &data[at..at + len as usize]
    }

    /// Block `k`'s record copied into private memory, and (format 7) its tag verified on that
    /// copy: what is returned is what was verified, whatever happens to the file afterwards.
    pub fn record(&self, k: usize) -> Result<Record, RecErr> {
        let (rva, off, len) = self.entry(k).ok_or(RecErr::Bounds)?;
        let (off, len) = (off as usize, len as usize);
        let (blob_at, blob_len) = self.blob_of(k);
        if off.checked_add(len).is_none_or(|e| e > blob_len) {
            return Err(RecErr::Bounds);
        }
        let Some(a) = &self.auth else {
            return Ok(Record {
                rva,
                buf: self.raw(k).to_vec(),
                at: 0,
            });
        };
        // (the index is untrusted: no extent larger than any record that parses is copied)
        if len <= TAG || len > TAG + MAX_RECORD {
            return Err(RecErr::Bounds);
        }
        let mut buf = vec![0u8; len];
        if !self.store.read(blob_at + off, &mut buf) {
            return Err(RecErr::Fault);
        }
        let t = record_tag(&a.secret, &a.key, &self.id, rva, &buf[TAG..]);
        if !ct_eq(&t, &buf[..TAG]) {
            return Err(RecErr::Mac);
        }
        Ok(Record { rva, buf, at: TAG })
    }

    /// Format 7: every live record as (rva, offset in the file, length), by rva: the header's
    /// index entries (if they are strictly ascending by rva and each extent is inside the blob
    /// and holds a tag and a record; None: not so, or a copy faulted), an appended segment's
    /// replacing one for the same rva. What a merge copies the old records by ([`write7`]);
    /// the records themselves are not verified here.
    pub fn entries7(&self) -> Option<Vec<(u32, u64, u32)>> {
        let base = self.entries7_base()?;
        let mut out = Vec::with_capacity(base.len() + self.extra.len());
        let mut x = self.extra.iter().peekable();
        let abs = |e: &Extra| {
            (
                e.rva,
                (self.segs[e.seg as usize].0 + e.off as usize) as u64,
                e.len,
            )
        };
        for (rva, off, len) in base {
            while let Some(e) = x.next_if(|e| e.rva < rva) {
                out.push(abs(e));
            }
            match x.next_if(|e| e.rva == rva) {
                Some(e) => out.push(abs(e)),
                None => out.push((rva, (self.blob_at + off as usize) as u64, len)),
            }
        }
        out.extend(x.map(abs));
        Some(out)
    }

    /// [`File::entries7`] of the header's index alone (offsets in its blob).
    fn entries7_base(&self) -> Option<Vec<(u32, u32, u32)>> {
        self.auth.as_ref()?;
        let mut idx = vec![0u8; 12 * self.n];
        if !self.store.read(self.index_at, &mut idx) {
            return None;
        }
        let mut out: Vec<(u32, u32, u32)> = Vec::with_capacity(self.n);
        // records back to back from the blob's start to its end, as [`write7`] writes them
        // (overlapping extents would make a merge exceed [`MAX_FILE`] forever)
        let mut at = 0u64;
        for e in idx.as_chunks::<12>().0 {
            let (rva, off, len) = (le32(e, 0), le32(e, 4), le32(e, 8));
            if out.last().is_some_and(|l| rva <= l.0)
                || len as usize <= TAG
                || len as usize > TAG + MAX_RECORD
                || off as u64 != at
            {
                return None;
            }
            at += len as u64;
            out.push((rva, off, len));
        }
        (at == self.blob_len as u64).then_some(out)
    }
}

/// A file of `blocks` ((rva, record) pairs; for a repeated rva the first one is kept). None
/// when it would exceed [`MAX_FILE`].
pub(crate) fn build(
    key: &[u8; 16],
    id: &ImageId,
    blocks: &mut Vec<(u32, &[u8])>,
) -> Option<Vec<u8>> {
    blocks.sort_by_key(|b| b.0);
    blocks.dedup_by_key(|b| b.0);
    let n = blocks.len();
    let index_len = 12 * n;
    let blob_len: usize = blocks.iter().map(|b| b.1.len()).sum();
    if (HEADER + index_len + blob_len) as u64 > MAX_FILE {
        return None;
    }
    let mut out = Vec::with_capacity(HEADER + index_len + blob_len);
    out.extend_from_slice(&header_fields(VERSION, key, id, n, blob_len));
    let mut off = 0u32;
    for (rva, r) in blocks.iter() {
        put32(&mut out, *rva);
        put32(&mut out, off);
        put32(&mut out, r.len() as u32);
        off += r.len() as u32;
    }
    for (_, r) in blocks.iter() {
        out.extend_from_slice(r);
    }
    let crc = crc32c(&[&out[..HEADER], &out[HEADER..]]);
    out[96..100].copy_from_slice(&crc.to_le_bytes());
    Some(out)
}

/// A header of format `version` with its 96..128 zero (the CRC or the tag go there).
fn header_fields(version: u32, key: &[u8; 16], id: &ImageId, n: usize, blob_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER);
    out.extend_from_slice(&MAGIC);
    put32(&mut out, version);
    put32(&mut out, 0);
    out.extend_from_slice(key);
    put32(&mut out, id.stamp);
    put32(&mut out, id.size);
    put32(&mut out, id.checksum);
    put32(&mut out, 0);
    put64(&mut out, id.base);
    put32(&mut out, n as u32);
    put32(&mut out, 0);
    put64(&mut out, HEADER as u64);
    put64(&mut out, 12 * n as u64);
    put64(&mut out, (HEADER + 12 * n) as u64);
    put64(&mut out, blob_len as u64);
    out.resize(HEADER, 0);
    if version == V7 {
        // a nonce under the header's tag: every file written has its own tag, which its
        // segments chain from ([`seg_tag`])
        super::host::random_bytes(&mut out[NONCE..HEADER]);
    }
    out
}

/// Where format 7's header nonce starts (to [`HEADER`]; after the header tag at 96).
const NONCE: usize = 96 + TAG;

// ---- format 7 ----

/// Length of format 7's tags (HMAC-SHA256 truncated to 128 bits).
pub(crate) const TAG: usize = 16;
const DOMAIN_HEADER: &[u8; 8] = b"VMMXTC7H";
const DOMAIN_RECORD: &[u8; 8] = b"VMMXTC7R";

/// Equal, compared in constant time.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

pub(crate) fn id_bytes(id: &ImageId) -> [u8; 20] {
    let mut b = [0u8; 20];
    b[..4].copy_from_slice(&id.stamp.to_le_bytes());
    b[4..8].copy_from_slice(&id.size.to_le_bytes());
    b[8..12].copy_from_slice(&id.checksum.to_le_bytes());
    b[12..].copy_from_slice(&id.base.to_le_bytes());
    b
}

/// The tag of the record `body` for `rva` of image `id` under codegen key `key`.
pub(crate) fn record_tag(
    secret: &[u8; 32],
    key: &[u8; 16],
    id: &ImageId,
    rva: u32,
    body: &[u8],
) -> [u8; TAG] {
    let m = mac_parts(
        secret,
        &[DOMAIN_RECORD, key, &id_bytes(id), &rva.to_le_bytes(), body],
    );
    m[..TAG].try_into().unwrap()
}

/// The tag of header `h` (its tag field taken as zero).
fn header_tag(secret: &[u8; 32], h: &[u8; HEADER]) -> [u8; TAG] {
    let mut z = *h;
    z[96..96 + TAG].fill(0);
    let m = mac_parts(secret, &[DOMAIN_HEADER, &z]);
    m[..TAG].try_into().unwrap()
}

/// A format-7 header for a file `len` bytes long: (block count, blob length) if every field is
/// as [`write7`] makes it and the tag verifies.
fn check_header7(
    h: &[u8; HEADER],
    key: &[u8; 16],
    id: &ImageId,
    secret: &[u8; 32],
    len: usize,
) -> Result<(usize, usize), OpenErr> {
    let bad = Err(OpenErr::Malformed);
    if h[..8] != MAGIC || le32(h, 8) != V7 || h[16..32] != key[..] {
        return bad;
    }
    let fid = ImageId {
        stamp: le32(h, 32),
        size: le32(h, 36),
        checksum: le32(h, 40),
        base: le64(h, 48),
    };
    if fid != *id
        || h[12..16] != [0; 4]
        || h[44..48] != [0; 4]
        || h[60..64] != [0; 4]
        // no nonce: a file written before segments were chained (hygiene-3b), whose segments
        // could be spliced onto a later version of it: not used, rewritten by its next writer
        || h[NONCE..].iter().all(|&b| b == 0)
    {
        return bad;
    }
    let n = le32(h, 56) as u64;
    let (io, il, bo, bl) = (le64(h, 64), le64(h, 72), le64(h, 80), le64(h, 88));
    if io != HEADER as u64
        || il != 12 * n
        || Some(bo) != io.checked_add(il)
        || bo.checked_add(bl).is_none_or(|e| e > len as u64)
        || bl > u32::MAX as u64
    {
        return bad;
    }
    if !ct_eq(&header_tag(secret, h), &h[96..96 + TAG]) {
        return Err(OpenErr::Mac);
    }
    Ok((n as usize, bl as usize))
}

/// What [`write7`] wrote: blocks in the file, of them new, and its size.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Written {
    pub blocks: usize,
    pub new: usize,
    pub bytes: usize,
}

/// Replace `path` with a format-7 file of `old`'s records (copied with their tags as they are,
/// straight from its mapping) and `new` ((rva, record) pairs, any order; tagged here): for an
/// rva in both, the new record (callers pass one only when the old one was refused).
/// `old`: the file now at `path`, opened under the same key and image (its entries are used
/// only if they are in order and in bounds, [`File::entries7`]; else it is replaced whole).
/// None when nothing new would be written, the file would exceed [`MAX_FILE`], or the write
/// fails. Writers hold [`lock`] on `path`.
pub(crate) fn write7(
    path: &std::path::Path,
    key: &[u8; 16],
    id: &ImageId,
    secret: &[u8; 32],
    old: Option<&File>,
    new: &mut Vec<(u32, &[u8])>,
) -> Option<Written> {
    new.sort_by_key(|b| b.0);
    new.dedup_by_key(|b| b.0);
    if new.is_empty() {
        return None;
    }
    let tags: Vec<[u8; TAG]> = new
        .iter()
        .map(|&(rva, body)| record_tag(secret, key, id, rva, body))
        .collect();
    let old_entries = old.and_then(|f| f.entries7()).unwrap_or_default();
    let old = old.filter(|_| !old_entries.is_empty());
    // the merged order: (rva, Ok(new index) | Err(old index))
    let mut order: Vec<(u32, Result<usize, usize>)> =
        Vec::with_capacity(old_entries.len() + new.len());
    let (mut i, mut j) = (0usize, 0usize);
    while i < old_entries.len() || j < new.len() {
        let o = old_entries.get(i).map(|e| e.0);
        let n = new.get(j).map(|e| e.0);
        match (o, n) {
            (Some(a), Some(b)) if a == b => {
                order.push((b, Ok(j)));
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) if a < b => {
                order.push((a, Err(i)));
                i += 1;
            }
            (Some(a), None) => {
                order.push((a, Err(i)));
                i += 1;
            }
            (_, Some(b)) => {
                order.push((b, Ok(j)));
                j += 1;
            }
            (None, None) => unreachable!(),
        }
    }
    let len_of = |p: &Result<usize, usize>| match *p {
        Ok(j) => (TAG + new[j].1.len()) as u64,
        Err(i) => old_entries[i].2 as u64,
    };
    // (a file's appended segments are folded in: the rewrite is its compaction)
    let blob_len: u64 = order.iter().map(|(_, p)| len_of(p)).sum();
    let n = order.len();
    let total = HEADER as u64 + 12 * n as u64 + blob_len;
    if total > MAX_FILE || n > u32::MAX as usize {
        return None;
    }
    let mut head = header_fields(V7, key, id, n, blob_len as usize);
    head.reserve(12 * n);
    let mut off = 0u64;
    for (rva, p) in &order {
        put32(&mut head, *rva);
        put32(&mut head, off as u32);
        put32(&mut head, len_of(p) as u32);
        off += len_of(p);
    }
    let h: &mut [u8; HEADER] = (&mut head[..HEADER]).try_into().unwrap();
    let t = header_tag(secret, h);
    h[96..96 + TAG].copy_from_slice(&t);
    let ok = write_private_with(path, |f| {
        if f.write_all(&head).is_err() {
            return false;
        }
        // consecutive old records adjacent in the old blob go in one write
        let mut run: Option<(usize, usize)> = None;
        let flush = |f: &mut std::fs::File, run: &mut Option<(usize, usize)>| match run.take() {
            Some((at, len)) => old.is_some_and(|o| o.store.write_to(f, at, len)),
            None => true,
        };
        for (_, p) in &order {
            match *p {
                Err(i) => {
                    let (_, o, l) = old_entries[i];
                    let (o, l) = (o as usize, l as usize);
                    match &mut run {
                        Some((at, len)) if *at + *len == o => *len += l,
                        _ => {
                            if !flush(f, &mut run) {
                                return false;
                            }
                            run = Some((o, l));
                        }
                    }
                }
                Ok(j) => {
                    if !flush(f, &mut run)
                        || f.write_all(&tags[j]).is_err()
                        || f.write_all(new[j].1).is_err()
                    {
                        return false;
                    }
                }
            }
        }
        flush(f, &mut run)
    });
    ok.then(|| Written {
        blocks: n,
        new: order.iter().filter(|p| p.1.is_ok()).count(),
        bytes: total as usize,
    })
}

/// Why [`append7`] wrote no segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AppendErr {
    /// no new record (or `old` is not format 7)
    Nothing,
    /// the file at `path` is no longer the one `old` opened (replaced, shorter than its valid
    /// end, another owner or mode, gone): what `old` holds is stale, nothing is written
    Stale,
    /// the file would exceed [`MAX_FILE`]
    TooBig,
    /// the write failed (what was written is a torn tail: ignored by readers)
    Io,
}

/// The tag of an appended segment: header `h` (its tag field taken as zero) and index `idx`,
/// chained from `prev` (the file header's tag for the first segment, the previous segment's tag
/// after it), so a segment verifies only after the header and segments it was appended to: one
/// cut from an older version of the file (before a compaction) cannot be spliced onto a newer.
fn seg_tag(
    secret: &[u8; 32],
    key: &[u8; 16],
    id: &ImageId,
    prev: &[u8; TAG],
    h: &[u8; SEG_HEADER],
    idx: &[u8],
) -> [u8; TAG] {
    let mut z = *h;
    z[32..32 + TAG].fill(0);
    let m = mac_parts(secret, &[DOMAIN_SEG, key, &id_bytes(id), prev, &z, idx]);
    m[..TAG].try_into().unwrap()
}

/// Append `new` ((rva, record) pairs, any order; tagged here) to the format-7 file `old` at
/// `path` as one segment after its valid end (a torn tail past it is cut first). Nothing that
/// is there changes: the segment's body is written, then its header. Writers hold [`lock`] on
/// `path`.
pub(crate) fn append7(
    path: &std::path::Path,
    key: &[u8; 16],
    id: &ImageId,
    secret: &[u8; 32],
    old: &File,
    new: &mut Vec<(u32, &[u8])>,
) -> Result<Written, AppendErr> {
    use std::os::unix::fs::FileExt;
    if old.auth.is_none() {
        return Err(AppendErr::Nothing);
    }
    new.sort_by_key(|b| b.0);
    new.dedup_by_key(|b| b.0);
    if new.is_empty() {
        return Err(AppendErr::Nothing);
    }
    let n = new.len();
    let blob_len: u64 = new.iter().map(|(_, r)| (TAG + r.len()) as u64).sum();
    let at = old.end as u64;
    let seg_len = SEG_HEADER as u64 + 12 * n as u64 + blob_len;
    if at + seg_len > MAX_FILE || blob_len > u32::MAX as u64 {
        return Err(AppendErr::TooBig);
    }
    let mut body = Vec::with_capacity((seg_len as usize) - SEG_HEADER);
    let mut off = 0u32;
    for (rva, r) in new.iter() {
        put32(&mut body, *rva);
        put32(&mut body, off);
        put32(&mut body, (TAG + r.len()) as u32);
        off += (TAG + r.len()) as u32;
    }
    for &(rva, r) in new.iter() {
        body.extend_from_slice(&record_tag(secret, key, id, rva, r));
        body.extend_from_slice(r);
    }
    let mut h = [0u8; SEG_HEADER];
    h[..8].copy_from_slice(SEG_MAGIC);
    h[8..16].copy_from_slice(&at.to_le_bytes());
    h[16..20].copy_from_slice(&(n as u32).to_le_bytes());
    h[24..32].copy_from_slice(&blob_len.to_le_bytes());
    let t = seg_tag(secret, key, id, &old.chain, &h, &body[..12 * n]);
    h[32..32 + TAG].copy_from_slice(&t);
    let stale = Err(AppendErr::Stale);
    let Ok(f) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    else {
        return stale;
    };
    let Ok(m) = f.metadata() else {
        return stale;
    };
    if !m.file_type().is_file()
        || m.uid() != uid()
        || m.permissions().mode() & 0o077 != 0
        || (m.dev(), m.ino()) != old.ident
        || m.len() < at
    {
        return stale;
    }
    if m.len() > at && f.set_len(at).is_err() {
        return Err(AppendErr::Io);
    }
    if f.write_all_at(&body, at + SEG_HEADER as u64).is_err() || f.write_all_at(&h, at).is_err() {
        return Err(AppendErr::Io);
    }
    Ok(Written {
        blocks: old.len() + n,
        new: n,
        bytes: seg_len as usize,
    })
}

// ---- authentication ----

/// Length of the MAC trailer ([`seal`]).
pub(crate) const MAC_LEN: usize = 32;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// CommonCrypto (libSystem): one-shot HMAC.
    fn CCHmac(
        algorithm: u32,
        key: *const u8,
        key_len: usize,
        data: *const u8,
        data_len: usize,
        mac_out: *mut u8,
    );
}

#[cfg(target_os = "macos")]
/// kCCHmacAlgSHA256.
const HMAC_SHA256: u32 = 2;

#[cfg(target_os = "macos")]
/// CCHmacContext (CommonHMAC.h: `uint32_t ctx[CC_HMAC_CONTEXT_SIZE]`, 96 words; room to spare).
#[repr(C, align(16))]
struct HmacCtx([u32; 128]);

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn CCHmacInit(ctx: *mut HmacCtx, algorithm: u32, key: *const u8, key_len: usize);
    fn CCHmacUpdate(ctx: *mut HmacCtx, data: *const u8, data_len: usize);
    fn CCHmacFinal(ctx: *mut HmacCtx, mac_out: *mut u8);
}

#[cfg(target_os = "macos")]
/// HMAC-SHA256 of `parts` concatenated under `secret`.
pub(crate) fn mac_parts(secret: &[u8; 32], parts: &[&[u8]]) -> [u8; MAC_LEN] {
    let mut ctx = HmacCtx([0; 128]);
    let mut out = [0u8; MAC_LEN];
    // SAFETY: a context larger than CommonCrypto's, live slices; Final writes 32 bytes.
    unsafe {
        CCHmacInit(&mut ctx, HMAC_SHA256, secret.as_ptr(), secret.len());
        for p in parts {
            CCHmacUpdate(&mut ctx, p.as_ptr(), p.len());
        }
        CCHmacFinal(&mut ctx, out.as_mut_ptr());
    }
    out
}

#[cfg(target_os = "macos")]
/// HMAC-SHA256 of `data` under `secret`.
pub(crate) fn mac(secret: &[u8; 32], data: &[u8]) -> [u8; MAC_LEN] {
    let mut out = [0u8; MAC_LEN];
    // SAFETY: pointers and lengths of live slices; CCHmac writes 32 bytes for SHA-256.
    unsafe {
        CCHmac(
            HMAC_SHA256,
            secret.as_ptr(),
            secret.len(),
            data.as_ptr(),
            data.len(),
            out.as_mut_ptr(),
        )
    };
    out
}

/// HMAC-SHA256 of `parts` concatenated under `secret` (vmmate-crypto: Linux has no CommonCrypto).
#[cfg(not(target_os = "macos"))]
pub(crate) fn mac_parts(secret: &[u8; 32], parts: &[&[u8]]) -> [u8; MAC_LEN] {
    let mut h = vmmate_crypto::hmac::Hmac::new(vmmate_crypto::hash::Alg::Sha256, secret);
    for p in parts {
        h.update(p);
    }
    let mut out = [0u8; MAC_LEN];
    h.finish_into(&mut out);
    out
}

/// HMAC-SHA256 of `data` under `secret`.
#[cfg(not(target_os = "macos"))]
pub(crate) fn mac(secret: &[u8; 32], data: &[u8]) -> [u8; MAC_LEN] {
    mac_parts(secret, &[data])
}

/// `data` with its MAC appended (what is written to disk).
pub(crate) fn seal(secret: &[u8; 32], mut data: Vec<u8>) -> Vec<u8> {
    let m = mac(secret, &data);
    data.extend_from_slice(&m);
    data
}

/// The file's content without its trailer, if the MAC verifies (compared in constant time).
pub(crate) fn unseal(secret: &[u8; 32], mut raw: Vec<u8>) -> Option<Vec<u8>> {
    let n = raw.len().checked_sub(MAC_LEN)?;
    let m = mac(secret, &raw[..n]);
    let diff = m.iter().zip(&raw[n..]).fold(0u8, |d, (a, b)| d | (a ^ b));
    if diff != 0 {
        return None;
    }
    raw.truncate(n);
    Some(raw)
}

// ---- storage ----

fn uid() -> u32 {
    // SAFETY: plain libc query.
    unsafe { libc::getuid() }
}

/// `dir` exists (created 0700 if missing), is a directory, not a symbolic link, ours, and not
/// accessible to group or others.
pub(crate) fn private_dir(dir: &std::path::Path) -> bool {
    private_dir_of(dir, uid())
}

/// [`private_dir`] for owner `owner` (the tests' foreign owner).
fn private_dir_of(dir: &std::path::Path, owner: u32) -> bool {
    if std::fs::symlink_metadata(dir).is_err() {
        let _ = std::fs::DirBuilder::new().mode(0o700).create(dir);
    }
    match std::fs::symlink_metadata(dir) {
        Ok(m) => m.file_type().is_dir() && m.uid() == owner && m.permissions().mode() & 0o077 == 0,
        Err(_) => false,
    }
}

/// The cache directory for codegen key `key` under `root` (each made private if new; `root`'s
/// parent must exist), or None when it or `root` is not private.
pub(crate) fn key_dir(root: &std::path::Path, key: &[u8; 16]) -> Option<std::path::PathBuf> {
    if !private_dir(root) {
        return None;
    }
    let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let d = root.join(hex);
    private_dir(&d).then_some(d)
}

/// The key-independent hot-function profile directory (`<root>/hot`, made private if new), or
/// None when it or `root` is not private.
pub(crate) fn hot_dir(root: &std::path::Path) -> Option<std::path::PathBuf> {
    if !private_dir(root) {
        return None;
    }
    let d = root.join("hot");
    private_dir(&d).then_some(d)
}

/// Check that `dir` already exists, is a directory, not a symbolic link, ours, and mode 0700 or
/// stricter (does not create it).
pub(crate) fn existing_private_dir(dir: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(dir) {
        Ok(m) => m.file_type().is_dir() && m.uid() == uid() && m.permissions().mode() & 0o077 == 0,
        Err(_) => false,
    }
}

/// Read `path`: a regular file (not followed if a symbolic link), ours, mode 0600 or
/// stricter, at most [`MAX_FILE`] bytes.
pub(crate) fn read_private(path: &std::path::Path) -> Option<Vec<u8>> {
    read_private_of(path, uid())
}

/// Read `path` with an explicit byte bound `max` (O_NOFOLLOW, owner and mode 0600 checks).
pub(crate) fn read_private_bounded(path: &std::path::Path, max: u64) -> Option<Vec<u8>> {
    read_private_bounded_of(path, uid(), max)
}

/// [`read_private`] for owner `owner` (the tests' foreign owner).
fn read_private_of(path: &std::path::Path, owner: u32) -> Option<Vec<u8>> {
    read_private_bounded_of(path, owner, MAX_FILE)
}

fn read_private_bounded_of(path: &std::path::Path, owner: u32, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    // (O_NONBLOCK: a FIFO there must not block the open)
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let m = f.metadata().ok()?;
    if !m.file_type().is_file()
        || m.uid() != owner
        || m.permissions().mode() & 0o077 != 0
        || m.len() > max
    {
        return None;
    }
    let mut v = Vec::with_capacity(m.len() as usize);
    f.take(max.saturating_add(1)).read_to_end(&mut v).ok()?;
    (v.len() as u64 <= max).then_some(v)
}

/// An exclusive lock on `<path>.lock` (released when dropped; [`lock_wait`]).
pub(crate) struct Lock(
    #[allow(
        dead_code,
        reason = "never read: the open file holds the flock until the Lock is dropped"
    )]
    std::fs::File,
);

/// [`Lock`] with the checkpoints' wait (~1 s; the tests').
#[cfg(test)]
pub(crate) fn lock(path: &std::path::Path) -> Option<Lock> {
    lock_tries(path, 100, &|| true)
}

/// [`Lock`] with `tries` tries 10 ms apart (at least one), while `go()` holds (checked before
/// each later try: a checkpoint stops waiting when the exit starts).
pub(crate) fn lock_wait(path: &std::path::Path, tries: u32, go: &dyn Fn() -> bool) -> Option<Lock> {
    lock_tries(path, tries.max(1), go)
}

/// [`Lock`] if it is free now.
pub(crate) fn lock_now(path: &std::path::Path) -> Option<Lock> {
    lock_tries(path, 1, &|| true)
}

fn lock_tries(path: &std::path::Path, tries: u32, go: &dyn Fn() -> bool) -> Option<Lock> {
    use std::os::fd::AsRawFd;
    let mut p = path.as_os_str().to_owned();
    p.push(".lock");
    let open = || {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&p)
            .ok()?;
        let m = f.metadata().ok()?;
        (m.file_type().is_file() && m.uid() == uid()).then_some((f, m))
    };
    let (mut f, mut m) = open()?;
    for k in 0..tries {
        if k > 0 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            if !go() {
                return None;
            }
        }
        // SAFETY: flock on our own descriptor.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            // the lock counts only on the file the path still names: an evictor may have
            // unlinked this one while we waited (then a new one may be locked by another)
            match std::fs::symlink_metadata(&p) {
                Ok(n) if n.dev() == m.dev() && n.ino() == m.ino() => return Some(Lock(f)),
                _ => (f, m) = open()?,
            }
        }
    }
    None
}

/// Replace `path` with `bytes`: a new temporary file (O_EXCL, O_NOFOLLOW, 0600) renamed over
/// it (no fsync: a lost write costs only translations). Writers hold [`lock`] on `path`.
pub(crate) fn write_private(path: &std::path::Path, bytes: &[u8]) -> bool {
    if bytes.len() as u64 > MAX_FILE {
        return false;
    }
    write_private_with(path, |f| f.write_all(bytes).is_ok())
}

/// [`write_private`] of what `fill` writes into the new file (false: nothing replaced). A file is
/// never changed in place: a process that mapped the old one keeps it.
pub(crate) fn write_private_with(
    path: &std::path::Path,
    fill: impl FnOnce(&mut std::fs::File) -> bool,
) -> bool {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let tmp = std::path::PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)
    else {
        return false;
    };
    if !fill(&mut f) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    drop(f);
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

// ---- the size cap ----

/// The default cap on one root (one environment): 1 GiB. It was 256 MiB, below one big app's
/// working set (VSCodium's files 380 MiB, Firefox's 330 MiB after a minute): the LRU then evicted
/// what another process of the app had just written, and every start translated again (idle
/// lane). Files are mapped read-only and shared (10.32), so the cap costs
/// disk, not process memory.
pub(crate) const DEFAULT_CAP: u64 = 1 << 30;
/// Files unused this long are removed whatever the cap (old codegen keys' among them). The cap
/// is shared by every codegen key in the root (an environment's x64 and i386 processes have
/// different keys); `VMMATE_X86_TC_CAP_MIB=0` evicts every file at each write (tests).
pub(crate) const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 86400);
/// An empty directory of another codegen key this old is removed.
const DIR_AGE: std::time::Duration = std::time::Duration::from_secs(86400);
/// A temporary file this old is stale even if a process with its writer's pid lives (a
/// reused pid): writing one takes milliseconds.
const TMP_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Mark `path` as used now (its mtime: the cap's LRU order), without following a link.
pub(crate) fn touch(path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: a valid NUL-terminated path; a null `times` means now.
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            std::ptr::null(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

/// Is `pid` gone? Only a definite "no such process" counts (another sandbox's process
/// answers EPERM: alive).
fn pid_dead(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0
        && unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The writer pid in a temporary file's name (`<file>.<pid>.<seq>.tmp`, [`write_private`]).
fn tmp_pid(name: &str) -> Option<i32> {
    let stem = name.strip_suffix(".tmp")?;
    let mut parts = stem.rsplitn(3, '.');
    let _seq: u64 = parts.next()?.parse().ok()?;
    parts.next()?.parse().ok()
}

/// What [`evict`] did: files evicted (and their bytes), stale temporary files removed, bytes
/// kept.
#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct Evicted {
    pub files: usize,
    pub bytes: u64,
    pub tmps: usize,
    pub kept: u64,
}

/// Keep `root` (every codegen key's directory in it) within `cap` bytes of cache files: the
/// least recently used ones (by mtime, see [`touch`]) go first, and any unused for
/// [`MAX_AGE`]. Temporary files whose writer died (or older than an hour) are removed, and
/// empty directories of other codegen keys unchanged for a day. Only our own regular files and private
/// directories are looked at, symbolic links never followed. A file is evicted under its
/// [`lock`] (taken without waiting: one being written now stays), and its lock file with it.
/// `keep`: the directory this process writes to (never removed, even when empty).
pub(crate) fn evict(root: &std::path::Path, keep: &std::path::Path, cap: u64) -> Evicted {
    evict_at(root, keep, cap, std::time::SystemTime::now())
}

fn evict_at(
    root: &std::path::Path,
    keep: &std::path::Path,
    cap: u64,
    now: std::time::SystemTime,
) -> Evicted {
    let mut out = Evicted::default();
    let me = uid();
    let ok = |m: &std::fs::Metadata| m.uid() == me && m.permissions().mode() & 0o077 == 0;
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.file_type().is_dir() && ok(&m) => {}
        _ => return out,
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return out;
    };
    let age = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default()
    };
    // (mtime, size, inode, path)
    let mut files: Vec<(std::time::SystemTime, u64, u64, std::path::PathBuf)> = Vec::new();
    let mut locks = Vec::new();
    let mut dirs = Vec::new();
    for d in rd.flatten() {
        // (only codegen-key directories: 32 lowercase hex digits, as [`key_dir`] names them)
        let is_key = d.file_name().to_str().is_some_and(|n| {
            n.len() == 32
                && n.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !is_key {
            continue;
        }
        let dp = d.path();
        match std::fs::symlink_metadata(&dp) {
            Ok(m) if m.file_type().is_dir() && ok(&m) => {}
            _ => continue,
        }
        let Ok(rd) = std::fs::read_dir(&dp) else {
            continue;
        };
        dirs.push(dp.clone());
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let p = e.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if !m.file_type().is_file() || m.uid() != me {
                continue;
            }
            if name.ends_with(".tmp") {
                if (tmp_pid(name).is_some_and(pid_dead) || age(&m) > TMP_AGE)
                    && std::fs::remove_file(&p).is_ok()
                {
                    out.tmps += 1;
                }
            } else if name.ends_with(".tc") {
                files.push((m.modified().unwrap_or(now), m.len(), m.ino(), p));
            } else if let Some(tc) = name.strip_suffix(".lock") {
                locks.push(dp.join(tc));
            }
        }
    }
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    for (t, len, ino, p) in &files {
        let old = now.duration_since(*t).unwrap_or_default() > MAX_AGE;
        if total <= cap && !old {
            // (sorted oldest first: none of the rest is older)
            break;
        }
        // (a file being written now stays; no waiting at exit)
        let Some(l) = lock_now(p) else {
            continue;
        };
        // (rewritten since it was listed: a writer renamed a new one in; it stays)
        let same = std::fs::symlink_metadata(p)
            .is_ok_and(|m| m.ino() == *ino && m.modified().ok() == Some(*t));
        if !same {
            // (counted at its new size, if it is still there)
            total = total - len + std::fs::symlink_metadata(p).map_or(0, |m| m.len());
            continue;
        }
        if std::fs::remove_file(p).is_ok() {
            out.files += 1;
            out.bytes += len;
            total -= len;
        }
        let mut lp = p.as_os_str().to_owned();
        lp.push(".lock");
        let _ = std::fs::remove_file(std::path::PathBuf::from(lp));
        drop(l);
    }
    // lock files left without their file (a write that failed, an eviction that raced one)
    for tc in &locks {
        if std::fs::symlink_metadata(tc).is_err()
            && let Some(l) = lock_now(tc)
        {
            if std::fs::symlink_metadata(tc).is_err() {
                let mut lp = tc.as_os_str().to_owned();
                lp.push(".lock");
                let _ = std::fs::remove_file(std::path::PathBuf::from(lp));
            }
            drop(l);
        }
    }
    // other keys' directories once empty and unchanged for a day (lock files of evicted files
    // are gone with them). Not sooner: the other key may be live (a 32-bit process of this
    // environment), its directory just made and about to be written.
    for d in dirs.iter().filter(|d| d.as_path() != keep) {
        if std::fs::symlink_metadata(d).is_ok_and(|m| age(&m) > DIR_AGE) {
            let _ = std::fs::remove_dir(d);
        }
    }
    out.kept = total;
    out
}

/// Default disk cap on `<root>/hot/*.hp` files (independent of the `.tc` cap).
pub(crate) const HOT_DEFAULT_CAP: u64 = 16 << 20;

/// Keep `<root>/hot/` within `cap` bytes of `.hp` files (LRU by mtime, and [`MAX_AGE`]) and
/// clean stale `.tmp` and orphan `.lock` files. Independent of `.tc` eviction.
pub(crate) fn evict_hot(root: &std::path::Path, cap: u64) -> Evicted {
    evict_hot_at(root, cap, std::time::SystemTime::now())
}

fn evict_hot_at(root: &std::path::Path, cap: u64, now: std::time::SystemTime) -> Evicted {
    let mut out = Evicted::default();
    let me = uid();
    let ok = |m: &std::fs::Metadata| m.uid() == me && m.permissions().mode() & 0o077 == 0;
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.file_type().is_dir() && ok(&m) => {}
        _ => return out,
    }
    let dp = root.join("hot");
    match std::fs::symlink_metadata(&dp) {
        Ok(m) if m.file_type().is_dir() && ok(&m) => {}
        _ => return out,
    }
    let Ok(rd) = std::fs::read_dir(&dp) else {
        return out;
    };
    let age = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .unwrap_or_default()
    };
    let mut files: Vec<(std::time::SystemTime, u64, u64, std::path::PathBuf)> = Vec::new();
    let mut locks = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let p = e.path();
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !m.file_type().is_file() || m.uid() != me {
            continue;
        }
        if name.ends_with(".tmp") {
            if (tmp_pid(name).is_some_and(pid_dead) || age(&m) > TMP_AGE)
                && std::fs::remove_file(&p).is_ok()
            {
                out.tmps += 1;
            }
        } else if name.ends_with(".hp") {
            files.push((m.modified().unwrap_or(now), m.len(), m.ino(), p));
        } else if let Some(hp) = name.strip_suffix(".lock") {
            locks.push(dp.join(hp));
        }
    }
    files.sort();
    let mut total: u64 = files.iter().fold(0u64, |acc, f| acc.saturating_add(f.1));
    for (t, len, ino, p) in &files {
        let old = now.duration_since(*t).unwrap_or_default() > MAX_AGE;
        if total <= cap && !old {
            break;
        }
        let Some(l) = lock_now(p) else {
            continue;
        };
        let same = std::fs::symlink_metadata(p)
            .is_ok_and(|m| m.ino() == *ino && m.modified().ok() == Some(*t));
        if !same {
            total = total
                .saturating_sub(*len)
                .saturating_add(std::fs::symlink_metadata(p).map_or(0, |m| m.len()));
            continue;
        }
        if std::fs::remove_file(p).is_ok() {
            out.files += 1;
            out.bytes = out.bytes.saturating_add(*len);
            total = total.saturating_sub(*len);
        }
        let mut lp = p.as_os_str().to_owned();
        lp.push(".lock");
        let _ = std::fs::remove_file(std::path::PathBuf::from(lp));
        drop(l);
    }
    for hp in &locks {
        if std::fs::symlink_metadata(hp).is_err()
            && let Some(l) = lock_now(hp)
        {
            if std::fs::symlink_metadata(hp).is_err() {
                let mut lp = hp.as_os_str().to_owned();
                lp.push(".lock");
                let _ = std::fs::remove_file(std::path::PathBuf::from(lp));
            }
            drop(l);
        }
    }
    out.kept = total;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = [7; 16];
    const ID: ImageId = ImageId {
        stamp: 0x5f00_0001,
        size: 0x2_0000,
        checksum: 0x1234,
        base: 0x1_8000_0000,
    };

    fn code() -> Vec<u32> {
        let mut a = super::super::a64::Asm::new();
        a.movz(true, 3, 1, 0);
        a.mov_imm_fixed(17, 0x1_0234_5678);
        a.e(0); // a stub branch, placed later
        a.code
    }

    fn record(rva: u32, guest: &[u8]) -> Vec<u8> {
        let c = code();
        let base = guest.as_ptr() as u64;
        let b = BlockIn {
            rva,
            ninsts: 2,
            nhelpers: 1,
            body: Some(4),
            limited: true,
            hash: 0xfeed,
            guest_lo: base,
            guest_end: base + 8,
            heap: 0,
            code: &c,
            relocs: &[(20, false, 1)],
            hrelocs: &[(4, rel::HINST, base + 2)],
            grelocs: &[],
            bound: base,
            bounds: &[(0, base), (4, base + 2)],
            deps: &[base + 0x100],
            ec: &[base + 0x200],
            slots: &[],
            ics: &[],
            conts: &[],
            digests: &[(ID, 0xabc)],
            runs: &[(base + 2, 3), (base, 2), (base + 1, 2), (base + 6, 2)],
        };
        let mut out = Vec::new();
        assert!(encode_block(&mut out, &b, 4, |d, a| {
            let o = (a - base) as usize;
            d.copy_from_slice(&guest[o..o + d.len()]);
            true
        }));
        out
    }

    #[test]
    fn runs_merge() {
        assert_eq!(
            merge_runs(&[(10, 2), (12, 3), (5, 1), (11, 1), (20, 0), (30, 4)]),
            vec![(5, 1), (10, 5), (30, 4)]
        );
    }

    #[test]
    fn block_round_trip() {
        let guest = [0x90u8, 0x48, 0x89, 0xc8, 0xc3, 0xcc, 0x0f, 0x05];
        let r = record(0x1000, &guest);
        let v = BlockView::parse(&r, 4).expect("valid");
        let base = guest.as_ptr() as u64;
        assert_eq!(
            (v.rva, v.ninsts, v.nhelpers, v.body),
            (0x1000, 2, 1, Some(4))
        );
        assert_eq!((v.hash, v.guest_lo, v.guest_end), (0xfeed, base, base + 8));
        assert_eq!(v.code().collect::<Vec<_>>(), code());
        assert_eq!(v.relocs().collect::<Vec<_>>(), vec![(20, false, 1)]);
        assert_eq!(
            v.hrelocs().collect::<Vec<_>>(),
            vec![(4, rel::HINST, base + 2)]
        );
        assert_eq!(
            v.bounds().collect::<Vec<_>>(),
            vec![(0, base), (4, base + 2)]
        );
        assert_eq!(v.deps().collect::<Vec<_>>(), vec![base + 0x100]);
        assert_eq!(v.ec().collect::<Vec<_>>(), vec![base + 0x200]);
        assert_eq!(v.digests().collect::<Vec<_>>(), vec![(ID, 0xabc)]);
        let runs: Vec<(u64, Vec<u8>)> = v.runs().map(|(a, b)| (a, b.to_vec())).collect();
        assert_eq!(
            runs,
            vec![(base, guest[..5].to_vec()), (base + 6, guest[6..].to_vec())]
        );
        // a stub id out of range, a nonzero stub word, a missing fixed sequence
        assert!(BlockView::parse(&r, 1).is_none());
        let mut bad = r.clone();
        let code_at = 4 * 4 + 8 * 5 + 4;
        bad[code_at + 20] = 1;
        assert!(BlockView::parse(&bad, 4).is_none());
        let mut bad = r.clone();
        bad[code_at + 8 + 3] ^= 0x80;
        assert!(BlockView::parse(&bad, 4).is_none());
        // a body offset off an instruction boundary
        let mut bad = r.clone();
        bad[12] = 5;
        assert!(BlockView::parse(&bad, 4).is_none());
        // every truncation and every extension is refused
        for n in 0..r.len() {
            assert!(BlockView::parse(&r[..n], 4).is_none(), "truncated to {n}");
        }
        let mut long = r.clone();
        long.push(0);
        assert!(BlockView::parse(&long, 4).is_none());
    }

    /// Call continuations (Config::call_cont) round-trip, and one whose word is not a NOP (a
    /// patched or foreign word) or whose exit lies outside the code is refused.
    #[test]
    fn call_continuations_round_trip() {
        // record()'s block with a NOP and a RET after it: words 6 and 7
        let mut c = code();
        let (nop, exit) = (4 * c.len() as u32, 4 * (c.len() as u32 + 1));
        c.extend([super::super::a64::NOP, 0xd65f_03c0]);
        let guest = [0x90u8, 0x48, 0x89, 0xc8, 0xc3, 0xcc, 0x0f, 0x05];
        let base = guest.as_ptr() as u64;
        let enc = |c: &[u32], conts: &[(u32, u32)]| {
            let b = BlockIn {
                rva: 0x40,
                ninsts: 2,
                nhelpers: 1,
                body: Some(4),
                limited: true,
                hash: 0xfeed,
                guest_lo: base,
                guest_end: base + 8,
                heap: 0,
                code: c,
                relocs: &[(20, false, 1)],
                hrelocs: &[(4, rel::HINST, base + 2)],
                grelocs: &[],
                bound: base,
                bounds: &[(0, base), (4, base + 2)],
                deps: &[base + 0x100],
                ec: &[base + 0x200],
                slots: &[],
                ics: &[],
                conts,
                digests: &[(ID, 0xabc)],
                runs: &[(base, 8)],
            };
            // (a debug build's encode refuses a record that would not parse back: then empty)
            let mut out = Vec::new();
            encode_block(&mut out, &b, 4, |d, a| {
                let o = (a - base) as usize;
                d.copy_from_slice(&guest[o..o + d.len()]);
                true
            });
            out
        };
        let r = enc(&c, &[(nop, exit)]);
        let v = BlockView::parse(&r, 4).expect("valid");
        assert_eq!(v.conts().collect::<Vec<_>>(), vec![(nop, exit)]);
        assert!(BlockView::parse(&enc(&c, &[]), 4).is_some());
        assert!(
            BlockView::parse(&enc(&c, &[(exit, nop)]), 4).is_none(),
            "not a NOP"
        );
        assert!(
            BlockView::parse(&enc(&c, &[(nop, exit + 4)]), 4).is_none(),
            "exit outside"
        );
        assert!(
            BlockView::parse(&enc(&c, &[(nop + 2, exit)]), 4).is_none(),
            "unaligned"
        );
        c[0] = super::super::a64::NOP;
        assert!(
            BlockView::parse(&enc(&c, &[(4, 0)]), 4).is_none(),
            "exit before its NOP"
        );
        c[0] = 0xd280_0023;
        c[nop as usize / 4] = 0x1400_0001;
        assert!(
            BlockView::parse(&enc(&c, &[(nop, exit)]), 4).is_none(),
            "patched"
        );
    }

    #[test]
    fn unreadable_guest_bytes_encode_nothing() {
        let c = code();
        let b = BlockIn {
            rva: 0,
            ninsts: 1,
            nhelpers: 0,
            body: None,
            limited: false,
            hash: 0,
            guest_lo: 0x1000,
            guest_end: 0x1001,
            heap: 0,
            code: &c,
            relocs: &[],
            hrelocs: &[],
            grelocs: &[],
            bound: 0,
            bounds: &[(0, 0x1000)],
            deps: &[],
            ec: &[],
            slots: &[],
            ics: &[],
            conts: &[],
            digests: &[],
            runs: &[(0x1000, 1)],
        };
        let mut out = vec![1, 2, 3];
        assert!(!encode_block(&mut out, &b, 4, |_, _| false));
        assert_eq!(out, vec![1, 2, 3]);
        let b = BlockIn { runs: &[], ..b };
        assert!(!encode_block(&mut out, &b, 4, |_, _| true));
    }

    #[test]
    fn file_round_trip_and_corruption() {
        let guest = [0x90u8, 0x48, 0x89, 0xc8, 0xc3, 0xcc, 0x0f, 0x05];
        let (a, b, c) = (
            record(0x30, &guest),
            record(0x10, &guest),
            record(0x20, &guest),
        );
        let dup = record(0x10, &[0xccu8; 8]);
        let mut blocks: Vec<(u32, &[u8])> = vec![(0x30, &a), (0x10, &b), (0x20, &c), (0x10, &dup)];
        let data = build(&KEY, &ID, &mut blocks).unwrap();
        let f = File::parse(data.clone(), &KEY, &ID).expect("valid file");
        assert_eq!(f.len(), 3);
        assert_eq!((f.rva(0), f.rva(1), f.rva(2)), (0x10, 0x20, 0x30));
        assert_eq!(f.find(0x20), Some(1));
        assert_eq!(f.find(0x21), None);
        assert_eq!(f.find(0), None);
        // the first record for a repeated rva is kept
        assert_eq!(f.raw(0), &b[..]);
        assert_eq!(
            f.record(2).ok().and_then(|r| r.view(4).map(|v| v.rva)),
            Some(0x30)
        );
        assert!(f.record(3).is_err());
        // a record under another rva than the index's is refused
        let mut blocks: Vec<(u32, &[u8])> = vec![(0x40, &a)];
        let f2 = File::parse(build(&KEY, &ID, &mut blocks).unwrap(), &KEY, &ID).unwrap();
        assert!(f2.record(0).unwrap().view(4).is_none());
        // another key or image, any flipped bit, any truncation: refused
        assert!(File::parse(data.clone(), &[8; 16], &ID).is_none());
        assert!(File::parse(data.clone(), &KEY, &ImageId { base: 0, ..ID }).is_none());
        for k in (0..data.len()).step_by(7) {
            let mut d = data.clone();
            d[k] ^= 0x10;
            assert!(File::parse(d, &KEY, &ID).is_none(), "bit flip at {k}");
        }
        for n in [0, 1, HEADER - 1, HEADER, data.len() - 1] {
            assert!(
                File::parse(data[..n].to_vec(), &KEY, &ID).is_none(),
                "len {n}"
            );
        }
        // an empty file is valid
        let f3 = File::parse(build(&KEY, &ID, &mut Vec::new()).unwrap(), &KEY, &ID).unwrap();
        assert_eq!((f3.len(), f3.find(0)), (0, None));
    }

    #[test]
    fn hmac_sha256_known_value_and_sealing() {
        // RFC 4231 test case 2 has a 4-byte key; with our fixed 32-byte keys, check against a
        // value computed independently (`openssl dgst -sha256 -mac HMAC -macopt hexkey:...`)
        let secret = [0x0bu8; 32];
        let m = mac(&secret, b"Hi There");
        assert_eq!(
            m.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "198a607eb44bfbc69903a0f1cf2bbdc5ba0aa3f3d9ae3c1c7a3b1696a0b68cf7"
        );
        let sealed = seal(&secret, b"payload".to_vec());
        assert_eq!(sealed.len(), 7 + MAC_LEN);
        assert_eq!(
            unseal(&secret, sealed.clone()).as_deref(),
            Some(&b"payload"[..])
        );
        // another secret, a flipped bit anywhere, a truncation: refused
        assert!(unseal(&[1u8; 32], sealed.clone()).is_none());
        for k in 0..sealed.len() {
            let mut b = sealed.clone();
            b[k] ^= 1;
            assert!(unseal(&secret, b).is_none(), "bit flip at {k}");
        }
        assert!(unseal(&secret, sealed[..sealed.len() - 1].to_vec()).is_none());
        assert!(unseal(&secret, vec![0; 10]).is_none());
    }

    #[test]
    fn crc32c_known_value() {
        // the standard check value of CRC-32C
        assert_eq!(crc32c(&[b"123456789"]), 0xe306_9283);
        assert_eq!(crc32c(&[b"1234", b"56789"]), 0xe306_9283);
    }

    #[test]
    fn storage_is_private() {
        let root = std::env::temp_dir().join(format!("vmm-tcfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let tc = root.join("x86tc");
        let d = key_dir(&tc, &KEY).expect("private dirs");
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&tc), mode(&d)), (0o700, 0o700));
        let p = d.join(ID.file_name());
        let _l = lock(&p).expect("lock");
        assert!(write_private(&p, b"hello"));
        assert_eq!(mode(&p), 0o600);
        assert_eq!(read_private(&p).as_deref(), Some(&b"hello"[..]));
        // a group-readable file, a symbolic link: refused
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_private(&p).is_none());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = d.join("link.tc");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(read_private(&link).is_none());
        assert!(!write_private(&link, b"x") || std::fs::read(&p).unwrap() == b"hello");
        // a group-accessible directory is not used
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(key_dir(&tc, &KEY).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Set `p`'s mtime to `secs` before now.
    fn age(p: &std::path::Path, secs: u64) {
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(t).unwrap();
    }

    #[test]
    fn foreign_owner_and_wrong_modes_are_refused() {
        let root = std::env::temp_dir().join(format!("vmm-tcown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let d = key_dir(&root.join("x86tc"), &KEY).expect("private dirs");
        let p = d.join(ID.file_name());
        assert!(write_private(&p, b"hello"));
        // owned by someone else (the seam: no root needed to make a foreign file)
        let other = uid().wrapping_add(1);
        assert!(read_private(&p).is_some());
        assert!(read_private_of(&p, other).is_none());
        assert!(private_dir(&d));
        assert!(!private_dir_of(&d, other));
        // any group or other bit on the file
        for mode in [0o640, 0o604, 0o620, 0o602, 0o610, 0o601, 0o666] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(read_private(&p).is_none(), "file mode {mode:o}");
        }
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(read_private(&p).is_some(), "stricter than 0600 is fine");
        // any group or other bit on a directory
        for mode in [0o750, 0o705, 0o701, 0o710, 0o777] {
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(!private_dir(&d), "dir mode {mode:o}");
            assert!(key_dir(&root.join("x86tc"), &KEY).is_none());
        }
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        // the root a symbolic link to a private directory: not used
        let link = root.join("linkroot");
        std::os::unix::fs::symlink(root.join("x86tc"), &link).unwrap();
        assert!(key_dir(&link, &KEY).is_none());
        // a FIFO in a file's place: refused without blocking
        let fifo = d.join("fifo.tc");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_private(&fifo).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A tiny deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// Re-seal `d` with a valid checksum (as an attacker who can write the file would).
    fn reseal(d: &mut [u8]) {
        if d.len() < HEADER {
            return;
        }
        d[96..100].fill(0);
        let crc = crc32c(&[&d[..HEADER], &d[HEADER..]]);
        d[96..100].copy_from_slice(&crc.to_le_bytes());
    }

    /// Everything a load reads of a file: never a panic, whatever the bytes.
    fn walk(d: Vec<u8>) -> usize {
        let Some(f) = File::parse(d, &KEY, &ID) else {
            return 0;
        };
        walk_file(&f)
    }

    /// [`walk`] of an opened file.
    fn walk_file(f: &File) -> usize {
        let mut n = 0;
        for k in 0..f.len() + 1 {
            let _ = (f.rva(k.min(f.len().saturating_sub(1))), f.find(k as u32));
            let Ok(r) = f.record(k) else {
                continue;
            };
            if let Some(b) = r.view(4) {
                n += 1;
                let _ = b.code().count()
                    + b.relocs().count()
                    + b.hrelocs().count()
                    + b.bounds().count()
                    + b.slots().count()
                    + b.ec().count()
                    + b.deps().count()
                    + b.digests().count();
                for (_, bytes) in b.runs() {
                    let _ = bytes.len();
                }
            }
        }
        n
    }

    #[test]
    fn corrupt_and_truncated_files_are_misses_never_crashes() {
        let guest = [0x90u8, 0x48, 0x89, 0xc8, 0xc3, 0xcc, 0x0f, 0x05];
        let recs: Vec<Vec<u8>> = (0..6).map(|k| record(0x10 * (k + 1), &guest)).collect();
        let mut blocks: Vec<(u32, &[u8])> = recs
            .iter()
            .enumerate()
            .map(|(k, r)| (0x10 * (k as u32 + 1), &r[..]))
            .collect();
        let good = build(&KEY, &ID, &mut blocks).unwrap();
        assert_eq!(walk(good.clone()), 6);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut parsed, mut blocks_ok) = (0, 0);
        for round in 0..20_000 {
            let mut d = good.clone();
            match round % 4 {
                // flipped bits, checksum not fixed: always refused
                0 => {
                    let k = (rng.next() as usize) % d.len();
                    d[k] ^= 1 << (rng.next() % 8);
                    assert!(File::parse(d, &KEY, &ID).is_none());
                    continue;
                }
                // truncated or extended, checksum fixed
                1 => {
                    let n = (rng.next() as usize) % (d.len() + 64);
                    d.resize(n, rng.next() as u8);
                }
                // bytes overwritten in the records or the index, checksum fixed
                _ => {
                    for _ in 0..1 + rng.next() % 8 {
                        let k = HEADER + (rng.next() as usize) % (d.len() - HEADER);
                        d[k] = rng.next() as u8;
                    }
                }
            }
            reseal(&mut d);
            if File::parse(d.clone(), &KEY, &ID).is_some() {
                parsed += 1;
            }
            blocks_ok += walk(d);
        }
        // (the walk ran over many accepted files: the record parser saw the damage)
        assert!(parsed > 1000 && blocks_ok > 0, "{parsed} {blocks_ok}");
        // every truncation of a sealed file: refused
        for n in 0..good.len() {
            let mut d = good[..n].to_vec();
            reseal(&mut d);
            assert!(File::parse(d, &KEY, &ID).is_none(), "len {n}");
        }
    }

    #[test]
    fn the_cap_evicts_least_recently_used_files_and_stale_temporaries() {
        let root = std::env::temp_dir().join(format!("vmm-tcevict-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let tc = root.join("x86tc");
        let d = key_dir(&tc, &KEY).expect("private dirs");
        let old_key = key_dir(&tc, &[9; 16]).expect("private dirs");
        let kb = vec![0u8; 1024];
        // four files of 1 KiB, used 40, 30, 20 and 10 s ago; one of an old key 10 s ago
        let f: Vec<_> = (0..4).map(|k| d.join(format!("f{k}.tc"))).collect();
        for (k, p) in f.iter().enumerate() {
            let _l = lock(p).unwrap();
            assert!(write_private(p, &kb));
            age(p, 40 - 10 * k as u64);
        }
        let o = old_key.join("o.tc");
        assert!(write_private(&o, &kb));
        age(&o, 10);
        // temporaries: a dead writer's, a live one's (ours), an hour-old live one's
        // (macOS never hands out pid 99999: PID_MAX, pids wrap below it)
        let dead = 99999;
        assert!(pid_dead(dead));
        let me = std::process::id();
        let t_dead = d.join(format!("f0.tc.{dead}.0.tmp"));
        let t_live = d.join(format!("f0.tc.{me}.7.tmp"));
        let t_old = d.join(format!("f1.tc.{me}.8.tmp"));
        for t in [&t_dead, &t_live, &t_old] {
            std::fs::write(t, b"x").unwrap();
        }
        age(&t_old, 2 * 3600);
        // a symbolic link to a big file outside, and a file of another name: not counted
        std::fs::write(root.join("big"), vec![0u8; 8192]).unwrap();
        std::os::unix::fs::symlink(root.join("big"), d.join("big.tc")).unwrap();
        std::fs::write(d.join("note.txt"), vec![0u8; 8192]).unwrap();
        // an orphan lock file
        std::fs::write(d.join("gone.tc.lock"), b"").unwrap();
        // a directory not named as a codegen key (empty, and one with a .tc): left alone
        let other = tc.join("stats");
        std::fs::create_dir(&other).unwrap();
        let other2 = tc.join("notakey");
        std::fs::create_dir(&other2).unwrap();
        std::fs::write(other2.join("x.tc"), vec![0u8; 8192]).unwrap();

        // under the cap: only the stale temporaries and the orphan lock go
        let e = evict(&tc, &d, 10 << 10);
        assert_eq!((e.files, e.tmps, e.kept), (0, 2, 5 << 10), "{e:?}");
        assert!(!t_dead.exists() && t_live.exists() && !t_old.exists());
        assert!(!d.join("gone.tc.lock").exists());

        // a cap of 3 KiB: the two least recently used go (f0, f1), with their lock files
        let e = evict(&tc, &d, 3 << 10);
        assert_eq!((e.files, e.bytes, e.kept), (2, 2 << 10, 3 << 10), "{e:?}");
        assert!(!f[0].exists() && !f[1].exists() && f[2].exists() && f[3].exists() && o.exists());
        assert!(!d.join("f0.tc.lock").exists());
        // a file being written (its lock held) is not evicted
        let held = lock(&f[2]).unwrap();
        let e = evict(&tc, &d, 0);
        assert!(f[2].exists() && !f[3].exists() && !o.exists(), "{e:?}");
        drop(held);
        // the old key's directory goes once empty and a day old; ours stays even then
        assert!(old_key.is_dir());
        evict(&tc, &d, 0);
        assert!(old_key.is_dir(), "changed just now");
        let day = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        std::fs::File::open(&old_key)
            .unwrap()
            .set_modified(day)
            .unwrap();
        std::fs::File::open(&d).unwrap().set_modified(day).unwrap();
        evict(&tc, &d, 0);
        assert!(!old_key.exists());
        // (a child another test forked meanwhile holds f2's lock open until its exec)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut e = evict(&tc, &d, 0);
        while e.kept != 0 && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
            e = evict(&tc, &d, 0);
        }
        assert_eq!(e.kept, 0);
        assert!(!f[2].exists() && d.is_dir());
        assert!(root.join("big").exists() && d.join("note.txt").exists());
        assert!(other.is_dir() && other2.join("x.tc").exists());

        // unused for 30 days: evicted whatever the cap
        let p = d.join("stale.tc");
        assert!(write_private(&p, &kb));
        age(&p, 31 * 86400);
        let q = d.join("fresh.tc");
        assert!(write_private(&q, &kb));
        let e = evict(&tc, &d, DEFAULT_CAP);
        assert_eq!(e.files, 1);
        assert!(!p.exists() && q.exists());
        // touch makes a file the most recently used
        age(&q, 100);
        touch(&q);
        let m = std::fs::metadata(&q).unwrap().modified().unwrap();
        assert!(m.elapsed().unwrap() < std::time::Duration::from_secs(50));
        // a root that is not private is left alone
        std::fs::set_permissions(&tc, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(evict(&tc, &d, 0), Evicted::default());
        assert!(q.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- format 7 ----

    const SECRET: [u8; 32] = [0x5e; 32];

    /// A scratch directory of this test (removed first).
    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-tc7-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    /// Genuine records: block `k` at rva 0x100 * (k + 1), each different guest bytes.
    fn genuine(n: usize) -> Vec<(u32, Vec<u8>)> {
        (0..n)
            .map(|k| {
                let guest: [u8; 8] = std::array::from_fn(|j| (k * 8 + j) as u8);
                let rva = 0x100 * (k as u32 + 1);
                (rva, record(rva, &guest))
            })
            .collect()
    }

    /// Write a format-7 file of `recs` (merged into `old`) at `path`.
    fn write_recs(path: &std::path::Path, old: Option<&File>, recs: &[(u32, Vec<u8>)]) -> Written {
        let mut new: Vec<(u32, &[u8])> = recs.iter().map(|(r, b)| (*r, &b[..])).collect();
        write7(path, &KEY, &ID, &SECRET, old, &mut new).expect("written")
    }

    /// Map files: faults in fault-safe copies end the copy (as in an emulator process).
    fn arm() {
        super::super::fault::install();
        assert!(super::super::fault::copies_recover());
    }

    /// Every record of `f` that verifies is a genuine one, for its own rva; returns how many
    /// verified. Never panics, whatever the file holds.
    fn check_all(f: &File, genuine: &std::collections::HashMap<u32, Vec<u8>>) -> usize {
        let mut ok = 0;
        for k in 0..f.len() + 2 {
            if let Ok(r) = f.record(k) {
                assert_eq!(
                    genuine.get(&r.rva).map(|g| &g[..]),
                    Some(r.bytes()),
                    "a record that verifies is the genuine one for its rva"
                );
                ok += 1;
            }
            let _ = f.find(0x100 * k as u32);
        }
        let _ = walk_file(f);
        ok
    }

    #[test]
    fn v7_round_trip_and_merge() {
        arm();
        let d = scratch("rt");
        let p = d.join(ID.file_name());
        let g = genuine(6);
        let w = write_recs(&p, None, &g[..4]);
        assert_eq!((w.blocks, w.new), (4, 4));
        assert_eq!(std::fs::metadata(&p).unwrap().len() as usize, w.bytes);
        for map in [true, false] {
            let f = File::open7(&p, &KEY, &ID, &SECRET, map).expect("opens");
            assert_eq!((f.mapped(), f.len()), (map, 4));
            if let Store::Map { at, len } = f.store {
                // the mapping can never be made writable or executable (its maximum
                // protection is read-only)
                for prot in [
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::PROT_READ | libc::PROT_EXEC,
                ] {
                    // SAFETY: our own mapping; the call is expected to fail.
                    let r = unsafe { libc::mprotect(at as *mut libc::c_void, len, prot) };
                    assert_ne!(r, 0, "prot {prot:#x}");
                }
            }
            for (k, (rva, body)) in g[..4].iter().enumerate() {
                assert_eq!(f.find(*rva), Some(k));
                let r = f.record(k).unwrap();
                assert_eq!((r.rva, r.bytes()), (*rva, &body[..]));
                assert_eq!(r.view(4).map(|v| v.rva), Some(*rva));
            }
            assert_eq!(f.find(0x150), None);
            assert_eq!(f.record(4).err(), Some(RecErr::Bounds));
        }
        // a merge: the old records copied as they are (tags and all), new ones added, and a
        // new record for an old rva replaces it
        let old = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        let before = std::fs::read(&p).unwrap();
        let other = record(0x200, &[0xcc; 8]);
        let more = vec![g[5].clone(), g[4].clone(), (0x200, other.clone())];
        let w = write_recs(&p, Some(&old), &more);
        assert_eq!((w.blocks, w.new), (6, 3));
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        let after = std::fs::read(&p).unwrap();
        let mut want: Vec<(u32, Vec<u8>)> = g.clone();
        want[1].1 = other;
        for (k, (rva, body)) in want.iter().enumerate() {
            let r = f.record(k).unwrap();
            assert_eq!((r.rva, r.bytes()), (*rva, &body[..]), "block {k}");
        }
        // (the old file's tag and record bytes of 0x100 are in the new file unchanged)
        let ext = |d: &[u8], k: usize| {
            let n = le32(d, 56) as usize;
            let e = HEADER + 12 * k;
            let at = HEADER + 12 * n + le32(d, e + 4) as usize;
            d[at..at + le32(d, e + 8) as usize].to_vec()
        };
        assert_eq!(ext(&before, 0), ext(&after, 0));
        // the old mapping still reads the old file (replaced by rename, never in place)
        assert_eq!(old.record(1).unwrap().bytes(), &g[1].1[..]);
        // nothing new: nothing written
        let mut none: Vec<(u32, &[u8])> = Vec::new();
        assert!(write7(&p, &KEY, &ID, &SECRET, Some(&f), &mut none).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_refuses_other_secrets_keys_images_and_formats() {
        let d = scratch("refuse");
        let p = d.join(ID.file_name());
        write_recs(&p, None, &genuine(3));
        let open = |key: &[u8; 16], id: &ImageId, secret: &[u8; 32]| {
            File::open7(&p, key, id, secret, false).err()
        };
        assert_eq!(open(&KEY, &ID, &SECRET), None);
        assert_eq!(open(&KEY, &ID, &[1; 32]), Some(OpenErr::Mac));
        assert_eq!(open(&[8; 16], &ID, &SECRET), Some(OpenErr::Malformed));
        assert_eq!(
            open(&KEY, &ImageId { base: 0, ..ID }, &SECRET),
            Some(OpenErr::Malformed)
        );
        // a format-7 file is not a format-6 one, and the other way round (the version field;
        // each process reads one format, from its own directory)
        let raw = std::fs::read(&p).unwrap();
        assert!(File::parse(raw.clone(), &KEY, &ID).is_none());
        assert!(unseal(&SECRET, raw).is_none());
        let g = genuine(2);
        let mut blocks: Vec<(u32, &[u8])> = g.iter().map(|(r, b)| (*r, &b[..])).collect();
        let v6 = seal(&SECRET, build(&KEY, &ID, &mut blocks).unwrap());
        assert!(write_private(&p, &v6));
        assert_eq!(open(&KEY, &ID, &SECRET), Some(OpenErr::Malformed));
        // a record's tag under another rva, image or key does not verify
        let body = &g[0].1;
        let t = record_tag(&SECRET, &KEY, &ID, g[0].0, body);
        assert_ne!(t, record_tag(&SECRET, &KEY, &ID, g[0].0 + 1, body));
        assert_ne!(
            t,
            record_tag(&SECRET, &KEY, &ImageId { stamp: 1, ..ID }, g[0].0, body)
        );
        assert_ne!(t, record_tag(&SECRET, &[8; 16], &ID, g[0].0, body));
        // not a private regular file: missing
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(open(&KEY, &ID, &SECRET), Some(OpenErr::Missing));
        assert_eq!(
            File::open7_of(&p, &KEY, &ID, &SECRET, false, uid().wrapping_add(1)).err(),
            Some(OpenErr::Missing)
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn mac_parts_is_hmac_of_the_concatenation() {
        let s = [0x0bu8; 32];
        assert_eq!(
            mac_parts(&s, &[b"Hi ", b"", b"There"]),
            mac(&s, b"Hi There")
        );
    }

    /// Re-tag a damaged header (an index or extents damaged under a header that verifies:
    /// the index is a hint, never trusted).
    fn retag(d: &mut [u8]) {
        if d.len() >= HEADER {
            let h: &mut [u8; HEADER] = (&mut d[..HEADER]).try_into().unwrap();
            let t = header_tag(&SECRET, h);
            h[96..96 + TAG].copy_from_slice(&t);
        }
    }

    #[test]
    fn v7_tampered_truncated_and_extended_files_never_yield_a_forged_record() {
        arm();
        let d = scratch("fuzz");
        let p = d.join(ID.file_name());
        let g = genuine(8);
        write_recs(&p, None, &g);
        let good = std::fs::read(&p).unwrap();
        let gm: std::collections::HashMap<u32, Vec<u8>> = g.iter().cloned().collect();
        let n = le32(&good, 56) as usize;
        let blob = HEADER + 12 * n;
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let (mut opened, mut verified, mut refused) = (0usize, 0usize, 0usize);
        for round in 0..6000 {
            let mut f = good.clone();
            let pick = |rng: &mut Rng, lo: usize, hi: usize| lo + (rng.next() as usize) % (hi - lo);
            match round % 8 {
                // a bit flipped anywhere (the header's tag refuses the header's)
                0 => {
                    let k = pick(&mut rng, 0, f.len());
                    f[k] ^= 1 << (rng.next() % 8);
                }
                // bytes overwritten in the blob (tags and records)
                1 | 2 => {
                    for _ in 0..1 + rng.next() % 4 {
                        let k = pick(&mut rng, blob, f.len());
                        f[k] = rng.next() as u8;
                    }
                }
                // index entries overwritten, the header re-tagged
                3 | 4 => {
                    for _ in 0..1 + rng.next() % 4 {
                        let k = pick(&mut rng, HEADER, blob);
                        f[k] = rng.next() as u8;
                    }
                    retag(&mut f);
                }
                // index entries swapped or pointed at other records, re-tagged
                5 => {
                    let (a, b) = (pick(&mut rng, 0, n), pick(&mut rng, 0, n));
                    let (ea, eb) = (HEADER + 12 * a, HEADER + 12 * b);
                    let (x, y) = (f[ea..ea + 12].to_vec(), f[eb..eb + 12].to_vec());
                    if rng.next().is_multiple_of(2) {
                        f[ea..ea + 12].copy_from_slice(&y);
                        f[eb..eb + 12].copy_from_slice(&x);
                    } else {
                        // the rva kept, the extent another record's
                        f[ea + 4..ea + 12].copy_from_slice(&y[4..]);
                    }
                    retag(&mut f);
                }
                // truncated or extended, the extents and the tag fixed to match
                _ => {
                    let len = pick(&mut rng, 0, good.len() + 256);
                    f.resize(len, rng.next() as u8);
                    if f.len() >= HEADER {
                        let bl = (f.len() - blob.min(f.len())) as u64;
                        f[88..96].copy_from_slice(&bl.to_le_bytes());
                        retag(&mut f);
                    }
                }
            }
            // (mapped in every other round, read into memory in the rest)
            let map = round % 2 == 1;
            assert!(write_private(&p, &f));
            let Ok(file) = File::open7(&p, &KEY, &ID, &SECRET, map) else {
                continue;
            };
            opened += 1;
            let ok = check_all(&file, &gm);
            verified += ok;
            refused += file.len().saturating_sub(ok);
        }
        // (the walk saw many opened files, with refused and verified records)
        assert!(
            opened > 2000 && verified > 1000 && refused > 1000,
            "{opened} {verified} {refused}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_mapped_file_changed_in_place_or_truncated_refuses_without_crashing() {
        use std::os::unix::fs::FileExt;
        arm();
        let d = scratch("inplace");
        let p = d.join(ID.file_name());
        // (several pages: a truncation leaves the rest of its last page readable as zeros)
        let g = genuine(400);
        write_recs(&p, None, &g);
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert!(f.mapped());
        let held = f.record(3).unwrap();
        // another process writes into the mapped file in place: the record it changed fails
        // its tag from then on; the copy taken before is unchanged; the others still verify
        let raw = std::fs::read(&p).unwrap();
        let n = le32(&raw, 56) as usize;
        let at = |k: usize| HEADER + 12 * n + le32(&raw, HEADER + 12 * k + 4) as usize;
        let w = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        w.write_all_at(&[0xff; 4], (at(3) + TAG + 8) as u64)
            .unwrap();
        assert_eq!(f.record(3).err(), Some(RecErr::Mac));
        assert_eq!(held.bytes(), &g[3].1[..]);
        assert_eq!(f.record(2).unwrap().bytes(), &g[2].1[..]);
        // truncated under the mapping: what lies past the end faults and is refused, never a
        // crash; what is before still verifies
        w.set_len(at(5) as u64).unwrap();
        for k in 5..g.len() {
            let e = f.record(k).err();
            assert!(matches!(e, Some(RecErr::Fault | RecErr::Mac)), "{k}: {e:?}");
        }
        assert_eq!(f.record(g.len() - 1).err(), Some(RecErr::Fault));
        assert_eq!(f.record(4).unwrap().bytes(), &g[4].1[..]);
        // ... and so does a merge copying from it: nothing written, the file left as it is
        let q = d.join("other.tc");
        let more = [(0x7fff_0000, record(0x7fff_0000, &[1; 8]))];
        let mut new: Vec<(u32, &[u8])> = more.iter().map(|(r, b)| (*r, &b[..])).collect();
        assert!(write7(&q, &KEY, &ID, &SECRET, Some(&f), &mut new).is_none());
        assert!(!q.exists());
        // the index truncated away under the mapping: lookups miss
        w.set_len(HEADER as u64 + 4).unwrap();
        assert_eq!(f.find(g[0].0), None);
        assert_eq!(f.record(0).err(), Some(RecErr::Bounds));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_oversized_and_overlapping_index_entries_are_refused_cheaply() {
        let d = scratch("dos");
        let p = d.join(ID.file_name());
        let g = genuine(4);
        write_recs(&p, None, &g);
        let good = std::fs::read(&p).unwrap();
        let n = le32(&good, 56) as usize;
        let blob_len = good.len() - HEADER - 12 * n;
        // every entry claims the whole blob (overlapping), the header re-tagged
        let mut f = good.clone();
        for k in 0..n {
            let e = HEADER + 12 * k;
            f[e + 4..e + 8].copy_from_slice(&0u32.to_le_bytes());
            f[e + 8..e + 12].copy_from_slice(&(blob_len as u32).to_le_bytes());
        }
        retag(&mut f);
        assert!(write_private(&p, &f));
        let old = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert!(old.entries7().is_none(), "overlapping extents");
        // a merge replaces such a file whole instead of failing forever
        let more = [(0x7fff_0000, record(0x7fff_0000, &[1; 8]))];
        let w = write_recs(&p, Some(&old), &more);
        assert_eq!((w.blocks, w.new), (1, 1));
        // an extent larger than any record is not copied
        let big = TAG + MAX_RECORD + 1;
        let mut f = vec![0u8; HEADER + 12 + big];
        f[..HEADER].copy_from_slice(&header_fields(V7, &KEY, &ID, 1, big));
        f[HEADER + 8..HEADER + 12].copy_from_slice(&(big as u32).to_le_bytes());
        retag(&mut f);
        assert!(write_private(&p, &f));
        let file = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!(file.record(0).err(), Some(RecErr::Bounds));
        assert!(file.entries7().is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_a_genuine_record_spliced_from_another_image_or_rva_does_not_verify() {
        let d = scratch("splice");
        let p = d.join(ID.file_name());
        let g = genuine(2);
        write_recs(&p, None, &g);
        let mine = std::fs::read(&p).unwrap();
        // the same records written for another image (another base)
        let other = ImageId {
            base: ID.base + 0x10000,
            ..ID
        };
        let q = d.join(other.file_name());
        let mut new: Vec<(u32, &[u8])> = g.iter().map(|(r, b)| (*r, &b[..])).collect();
        write7(&q, &KEY, &other, &SECRET, None, &mut new).unwrap();
        let theirs = std::fs::read(&q).unwrap();
        // their blob (tags and records) under my header and index: every record refused
        let n = le32(&mine, 56) as usize;
        let mut f = mine[..HEADER + 12 * n].to_vec();
        f.extend_from_slice(&theirs[HEADER + 12 * n..]);
        assert!(write_private(&p, &f));
        let file = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!(file.record(0).err(), Some(RecErr::Mac));
        assert_eq!(file.record(1).err(), Some(RecErr::Mac));
        // my two records' entries swapped (each rva pointing at the other's record): refused
        let mut f = mine.clone();
        let (a, b) = (HEADER, HEADER + 12);
        let (x, y) = (f[a + 4..a + 12].to_vec(), f[b + 4..b + 12].to_vec());
        f[a + 4..a + 12].copy_from_slice(&y);
        f[b + 4..b + 12].copy_from_slice(&x);
        assert!(write_private(&p, &f));
        let file = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!(file.record(0).err(), Some(RecErr::Mac));
        assert_eq!(file.record(1).err(), Some(RecErr::Mac));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_readers_see_only_genuine_records_while_writers_replace_the_file() {
        arm();
        let d = scratch("concurrent");
        let p = d.join(ID.file_name());
        let g = genuine(64);
        write_recs(&p, None, &g[..1]);
        let gm: std::collections::HashMap<u32, Vec<u8>> = g.iter().cloned().collect();
        // (readers run until both writers are done)
        let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        std::thread::scope(|s| {
            // two writers (two processes of the environment), each merging its blocks into
            // the file under its lock, as checkpoints and exits do
            for w in 0..2usize {
                let (p, g, done) = (&p, &g, done.clone());
                s.spawn(move || {
                    for k in (w..g.len()).step_by(2) {
                        let _l = lock(p).unwrap();
                        let old = File::open7(p, &KEY, &ID, &SECRET, true).ok();
                        let have = old.as_ref().is_some_and(|f| f.find(g[k].0).is_some());
                        if !have {
                            write_recs(p, old.as_ref(), &g[k..k + 1]);
                        }
                    }
                    done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                });
            }
            // readers: every file they open is one some writer completed, every record that
            // verifies is genuine
            for _ in 0..2 {
                let (p, gm, done) = (&p, &gm, done.clone());
                s.spawn(move || {
                    let mut seen = 0;
                    while done.load(std::sync::atomic::Ordering::Relaxed) < 2 || seen == 0 {
                        if let Ok(f) = File::open7(p, &KEY, &ID, &SECRET, true) {
                            assert_eq!(check_all(&f, gm), f.len());
                            seen += 1;
                        }
                    }
                });
            }
        });
        // every block of both writers is in the file
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!(f.len(), g.len());
        assert_eq!(check_all(&f, &gm), g.len());
        // (no temporaries left behind)
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".tmp")))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Append `recs` to the file at `path` as one segment (opened now, mapped or not).
    fn append_recs(path: &std::path::Path, recs: &[(u32, Vec<u8>)], map: bool) -> Option<Written> {
        let old = File::open7(path, &KEY, &ID, &SECRET, map).ok()?;
        let mut new: Vec<(u32, &[u8])> = recs.iter().map(|(r, b)| (*r, &b[..])).collect();
        append7(path, &KEY, &ID, &SECRET, &old, &mut new).ok()
    }

    #[test]
    fn v7_appended_segments_are_read_and_compacted() {
        arm();
        let d = scratch("append");
        let p = d.join(ID.file_name());
        let g = genuine(12);
        let size0 = write_recs(&p, None, &g[..4]).bytes;
        // two segments: each adds only its own bytes; nothing before them changes
        let before = std::fs::read(&p).unwrap();
        let w = append_recs(&p, &g[4..8], true).unwrap();
        assert_eq!(w.new, 4);
        let seg1: usize = SEG_HEADER + g[4..8].iter().map(|r| 12 + TAG + r.1.len()).sum::<usize>();
        assert_eq!(w.bytes, seg1);
        let after = std::fs::read(&p).unwrap();
        assert_eq!(after.len(), size0 + seg1);
        assert_eq!(&after[..size0], &before[..]);
        append_recs(&p, &g[8..], false).unwrap();
        for map in [false, true] {
            let f = File::open7(&p, &KEY, &ID, &SECRET, map).unwrap();
            assert_eq!(
                (f.len(), f.segments(), f.torn(), f.garbage()),
                (12, 2, 0, 0)
            );
            for (rva, body) in &g {
                let r = f.record(f.find(*rva).unwrap()).unwrap();
                assert_eq!((r.rva, r.bytes()), (*rva, &body[..]));
            }
            assert!(!f.wants_compaction());
            let e = f.entries7().unwrap();
            assert_eq!(
                e.iter().map(|x| x.0).collect::<Vec<_>>(),
                g.iter().map(|x| x.0).collect::<Vec<_>>()
            );
        }
        // a later segment's record for an rva replaces the earlier one (a refused record
        // recorded again): the old one is garbage
        let again = [
            (g[1].0, record(g[1].0, &[0xaa; 8])),
            (g[9].0, record(g[9].0, &[0xbb; 8])),
        ];
        append_recs(&p, &again, true).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        // (the header's entry for g[1] stays, superseded)
        assert_eq!((f.len(), f.segments()), (13, 3));
        assert_eq!(
            f.record(f.find(g[1].0).unwrap()).unwrap().bytes(),
            &again[0].1[..]
        );
        assert_eq!(
            f.record(f.find(g[9].0).unwrap()).unwrap().bytes(),
            &again[1].1[..]
        );
        assert_eq!(f.garbage(), (2 * TAG + g[1].1.len() + g[9].1.len()) as u64);
        // a compaction (write7 from it) folds every segment into one file, the newest records
        let more = [(0x7fff_0000, record(0x7fff_0000, &[1; 8]))];
        let w = write_recs(&p, Some(&f), &more);
        assert_eq!((w.blocks, w.new), (13, 1));
        drop(f);
        let f = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!((f.len(), f.segments(), f.garbage()), (13, 0, 0));
        assert_eq!(
            f.record(f.find(g[1].0).unwrap()).unwrap().bytes(),
            &again[0].1[..]
        );
        assert_eq!(
            f.record(f.find(g[0].0).unwrap()).unwrap().bytes(),
            &g[0].1[..]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_a_torn_segment_is_ignored_and_overwritten() {
        arm();
        let d = scratch("torn");
        let p = d.join(ID.file_name());
        let g = genuine(10);
        write_recs(&p, None, &g[..4]);
        append_recs(&p, &g[4..6], false).unwrap();
        let good_len = std::fs::metadata(&p).unwrap().len();
        append_recs(&p, &g[6..8], false).unwrap();
        let full = std::fs::metadata(&p).unwrap().len();
        // every cut inside the last segment: it is ignored, the earlier ones stay
        for cut in good_len..full {
            let w = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
            w.set_len(cut).unwrap();
            let f = File::open7(&p, &KEY, &ID, &SECRET, cut % 2 == 0).unwrap();
            assert_eq!(
                (f.len(), f.segments(), f.torn() as u64),
                (6, 1, cut - good_len),
                "{cut}"
            );
        }
        // garbage past the end (a body written, its header not): ignored too
        let w = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        use std::io::Write as _;
        (&w).write_all(&[0x5a; 300]).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!((f.len(), f.segments()), (6, 1));
        // the next append cuts the torn tail and writes its segment there
        drop(f);
        append_recs(&p, &g[8..], true).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!((f.len(), f.segments(), f.torn()), (8, 2, 0));
        assert!(f.find(g[6].0).is_none());
        assert!(f.record(f.find(g[9].0).unwrap()).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_a_segment_of_an_older_file_does_not_splice_onto_a_newer_one() {
        arm();
        let d = scratch("segsplice");
        let p = d.join(ID.file_name());
        let g = genuine(8);
        let size0 = write_recs(&p, None, &g[..4]).bytes;
        append_recs(&p, &g[4..6], false).unwrap();
        append_recs(&p, &g[6..], false).unwrap();
        let v1 = std::fs::read(&p).unwrap();
        // a newer file of the same length (a record of the same length but other content):
        // the old segments put after it, at their own offsets, do not verify
        let mut g2 = g[..4].to_vec();
        let other = record(g[3].0, &[0x90; 8]);
        assert_eq!(other.len(), g[3].1.len());
        g2[3].1 = other;
        assert_eq!(write_recs(&p, None, &g2).bytes, size0);
        let mut v2 = std::fs::read(&p).unwrap();
        assert_ne!(v2[..size0], v1[..size0]);
        v2.extend_from_slice(&v1[size0..]);
        std::fs::write(&p, &v2).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!((f.len(), f.segments()), (4, 0));
        assert_eq!(f.torn(), v1.len() - size0);
        // nor does the second segment after the first one cut out (offsets aside, its chain)
        std::fs::write(&p, &v1).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!((f.len(), f.segments()), (8, 2));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_segments_of_the_unchained_format_are_a_torn_tail_and_rebuilt() {
        arm();
        let d = scratch("unchained");
        let p = d.join(ID.file_name());
        let g = genuine(6);
        let size0 = write_recs(&p, None, &g[..4]).bytes;
        append_recs(&p, &g[4..], false).unwrap();
        // re-tag the segment as hygiene-3 did (domain VMMXTC7S, no chain)
        let mut b = std::fs::read(&p).unwrap();
        let n = le32(&b[size0..], 16) as usize;
        let mut z: [u8; SEG_HEADER] = b[size0..size0 + SEG_HEADER].try_into().unwrap();
        z[32..32 + TAG].fill(0);
        let idx = b[size0 + SEG_HEADER..size0 + SEG_HEADER + 12 * n].to_vec();
        let m = mac_parts(&SECRET, &[b"VMMXTC7S", &KEY, &id_bytes(&ID), &z, &idx]);
        b[size0 + 32..size0 + 32 + TAG].copy_from_slice(&m[..TAG]);
        std::fs::write(&p, &b).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!((f.len(), f.segments(), f.torn()), (4, 0, b.len() - size0));
        assert!(f.find(g[4].0).is_none());
        // recorded again: the next append cuts it and writes a chained segment
        drop(f);
        append_recs(&p, &g[4..], false).unwrap();
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!((f.len(), f.segments(), f.torn()), (6, 1, 0));
        assert!(f.record(f.find(g[5].0).unwrap()).is_ok());
        drop(f);
        // a header without a nonce (written before the chain) is refused whole, and the
        // next write replaces the file
        let mut b = std::fs::read(&p).unwrap();
        b[NONCE..HEADER].fill(0);
        retag(&mut b);
        std::fs::write(&p, &b).unwrap();
        assert_eq!(
            File::open7(&p, &KEY, &ID, &SECRET, true).err(),
            Some(OpenErr::Malformed)
        );
        write_recs(&p, None, &g[..2]);
        let f = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert_eq!((f.len(), f.segments()), (2, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_a_mapping_keeps_what_it_verified_across_appends_and_a_replaced_file_is_not_appended_to() {
        arm();
        let d = scratch("appmap");
        let p = d.join(ID.file_name());
        let g = genuine(8);
        write_recs(&p, None, &g[..4]);
        let held = File::open7(&p, &KEY, &ID, &SECRET, true).unwrap();
        assert!(held.mapped());
        append_recs(&p, &g[4..6], true).unwrap();
        // the earlier mapping: its records still verify, the new ones are not in it
        for (rva, body) in &g[..4] {
            assert_eq!(
                held.record(held.find(*rva).unwrap()).unwrap().bytes(),
                &body[..]
            );
        }
        assert!(held.find(g[4].0).is_none());
        // the file renamed over by another writer: an append for the old one is refused
        write_recs(&p, None, &g[..2]);
        let mut new: Vec<(u32, &[u8])> = g[6..].iter().map(|(r, b)| (*r, &b[..])).collect();
        assert_eq!(
            append7(&p, &KEY, &ID, &SECRET, &held, &mut new).err(),
            Some(AppendErr::Stale)
        );
        let f = File::open7(&p, &KEY, &ID, &SECRET, false).unwrap();
        assert_eq!((f.len(), f.segments()), (2, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v7_tampered_segments_never_yield_a_forged_record() {
        arm();
        let d = scratch("segfuzz");
        let p = d.join(ID.file_name());
        let g = genuine(9);
        let gm: std::collections::HashMap<u32, Vec<u8>> = g.iter().cloned().collect();
        write_recs(&p, None, &g[..3]);
        let base = std::fs::metadata(&p).unwrap().len() as usize;
        append_recs(&p, &g[3..6], false).unwrap();
        append_recs(&p, &g[6..], false).unwrap();
        let good = std::fs::read(&p).unwrap();
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut verified, mut refused) = (0usize, 0usize);
        for round in 0..3000 {
            let mut f = good.clone();
            let pick = |rng: &mut Rng, lo: usize, hi: usize| lo + (rng.next() as usize) % (hi - lo);
            match round % 3 {
                0 => {
                    let k = pick(&mut rng, base, f.len());
                    f[k] ^= 1 << (rng.next() % 8);
                }
                1 => {
                    for _ in 0..1 + rng.next() % 4 {
                        let k = pick(&mut rng, base, f.len());
                        f[k] = rng.next() as u8;
                    }
                }
                _ => {
                    let len = pick(&mut rng, base, good.len() + 128);
                    f.resize(len, rng.next() as u8);
                }
            }
            assert!(write_private(&p, &f));
            let file = File::open7(&p, &KEY, &ID, &SECRET, round % 2 == 1).unwrap();
            let ok = check_all(&file, &gm);
            assert!(ok >= 3, "the header's records stay");
            verified += ok;
            refused += file.len().saturating_sub(ok);
        }
        assert!(verified > 9000 && refused > 0, "{verified} {refused}");
        let _ = std::fs::remove_dir_all(&d);
    }
}

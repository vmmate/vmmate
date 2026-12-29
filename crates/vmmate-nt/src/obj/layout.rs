// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The handle mirror's shared-memory layout (docs/designs/k2-handles.md §2.1): one sparse file
//! per environment, `<server dir>/vmmate-handles`, written by the wineserver (the process that
//! owns handle allocation) and mapped by every client process of that environment.
//!
//! ```text
//! header       4 KiB    magic, version, size, server start time, features, writer pid,
//!                       pending flag, dirty-region bitmap
//! directory    32 KiB   Windows pid -> region (open addressing, tombstones)
//! queues       256 KiB  per region: owner pid, then 63 close slots,
//!                       written by the region's client, applied by the server
//!                       (slots: (index + 1) << 32 | hgen)
//! hidden       64 KiB   at 320 KiB, per region one 128-byte line with 4 slots
//!                       (index + 1) << 32 | hgen, CLOSING bit: TOK1's kept token handles, which
//!                       the server refuses to every request
//! life areas   544 KiB  from 480 KiB (crate::obj::life): priority-class words, thread-info
//!                       words, in-flight slots, first-resume epochs, running-thread words, the
//!                       life records
//! regions      192 MiB  per region: 16,384 entries of 24 bytes
//! ```
//!
//! Every area's offset and length come from one table, [`AREAS`], which is checked to be sorted
//! and pairwise disjoint (version 2 put two areas on top of the life records). The
//! words only the server writes (token words, the debug word) are not in this file: they are a
//! separate object clients get read-only ([`super::words`]).
//!
//! Entry: `seq` u32 (a seqlock: even when stable, odd while the writer changes the entry), `gen`
//! u32 (the handle's generation: it grows by one each time the index is allocated and stays
//! when the entry changes in place or is closed), `access` u32, a pad, and `B = object:48 |
//! type:8 | flags:8`. Readers never trust the mapping: every offset is bounds-checked and a read
//! is valid only if `seq` is even and unchanged around the reads of the other fields.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMHNDL1");
/// 2: TOK1's hidden slots and a server-words page. 3: the hidden slots moved
/// off the life records, the server words left the mirror for [`super::words`] (H1, M2).
pub const VERSION: u32 = 3;

/// The server sends a file's descriptor with the reply of an open that asked for it.
pub const FEAT_PUSH_FD: u32 = 1;
/// The server applies the close queues.
pub const FEAT_CLOSE_QUEUE: u32 = 2;
/// K7b: the server keeps the token words (crate::obj::words `W_TOKEN_*`), so token replies may be
/// cached.
pub const FEAT_TOKEN_EPOCH: u32 = 4;
/// K7c: the server keeps `W_DEBUG_SEEN` (crate::obj::words, crate::obj::procself).
pub const FEAT_DEBUG_SEEN: u32 = 8;
/// K8a: the server keeps the life records and running-thread words (crate::obj::life).
pub const FEAT_LIFE: u32 = 16;
/// K8b: the server folds `init_thread` into `new_thread` and opens a held thread's start gate
/// (docs/designs/k8b-lifetime.md A).
pub const FEAT_START: u32 = 32;
/// TOK1 (crate::obj::tokopen): the server also bumps the token epoch when a token's security
/// descriptor changes (server/token.c `token_set_sd`, whose glue announces it), and its own
/// configuration has the token fast path on, so its `get_handle` honours the hidden slots.
pub const FEAT_TOKEN_SD: u32 = 64;

/// One area of the mirror.
#[derive(Clone, Copy, Debug)]
pub struct Area {
    pub name: &'static str,
    pub off: usize,
    pub len: usize,
}

/// Indexes into [`AREAS`].
pub mod area {
    pub const HEADER: usize = 0;
    pub const DIR: usize = 1;
    pub const QUEUES: usize = 2;
    pub const HIDDEN: usize = 3;
    pub const PRIOCLASS: usize = 4;
    pub const THRINFO: usize = 5;
    pub const POST: usize = 6;
    pub const EPOCH: usize = 7;
    pub const RUN: usize = 8;
    pub const LIFE: usize = 9;
    pub const REGIONS: usize = 10;
    pub const COUNT: usize = 11;
}

/// Every area of the mirror, in file order: the one place an offset or a length is chosen.
/// The constants below and crate::obj::life's take theirs from here, and each user
/// asserts that what it stores fits its area's length; [`areas_ok`] checks the table itself.
pub const AREAS: [Area; area::COUNT] = [
    Area {
        name: "header",
        off: 0,
        len: 0x1000,
    },
    Area {
        name: "directory",
        off: 0x1000,
        len: 0x8000,
    },
    Area {
        name: "close queues",
        off: 0x9000,
        len: 0x4_0000,
    },
    // 0x4_9000..0x5_0000 is free
    Area {
        name: "hidden slots",
        off: 0x5_0000,
        len: 0x1_0000,
    },
    // 0x6_0000..0x7_8000 is free
    Area {
        name: "priority-class words",
        off: 0x7_8000,
        len: 0x1000,
    },
    Area {
        name: "thread-info words",
        off: 0x7_9000,
        len: 0x1000,
    },
    Area {
        name: "in-flight slots",
        off: 0x7_a000,
        len: 0x4000,
    },
    Area {
        name: "first-resume epochs",
        off: 0x7_e000,
        len: 0x1000,
    },
    Area {
        name: "running-thread words",
        off: 0x7_f000,
        len: 0x1000,
    },
    Area {
        name: "life records",
        off: 0x8_0000,
        len: 0x8_0000,
    },
    Area {
        name: "regions",
        off: 0x10_0000,
        len: REGIONS * REGION_SIZE,
    },
];

/// The table is sorted, no area is empty or misaligned, no two overlap, and the last one ends
/// the mirror.
pub const fn areas_ok(areas: &[Area], total: usize) -> bool {
    let mut i = 0;
    let mut end = 0;
    while i < areas.len() {
        let a = &areas[i];
        if a.len == 0 || !a.off.is_multiple_of(8) || !a.len.is_multiple_of(8) || a.off < end {
            return false;
        }
        end = match a.off.checked_add(a.len) {
            Some(e) => e,
            None => return false,
        };
        i += 1;
    }
    end == total
}

pub const HEADER_SIZE: usize = AREAS[area::HEADER].len;
pub const DIR_OFF: usize = AREAS[area::DIR].off;
pub const DIR_SLOTS: usize = 2048;
pub const DIR_SLOT_SIZE: usize = 16;
pub const QUEUES_OFF: usize = AREAS[area::QUEUES].off;
/// Processes of one environment with a mirrored table at the same time.
pub const REGIONS: usize = 512;
pub const QUEUE_SIZE: usize = 512;
/// Close slots per region (the first word of a queue block is its owner).
pub const QUEUE_SLOTS: usize = QUEUE_SIZE / 8 - 1;
pub const REGIONS_OFF: usize = AREAS[area::REGIONS].off;
/// Handle indices mirrored per process (handle values up to 4 * REGION_ENTRIES).
pub const REGION_ENTRIES: usize = 16384;
pub const ENTRY_SIZE: usize = 24;
pub const E_SEQ: usize = 0;
pub const E_GEN: usize = 4;
pub const E_ACCESS: usize = 8;
pub const E_B: usize = 16;
pub const REGION_SIZE: usize = REGION_ENTRIES * ENTRY_SIZE;
pub const TOTAL_SIZE: usize = REGIONS_OFF + REGIONS * REGION_SIZE;
/// TOK1 (crate::obj::tokopen): per region, the kept token handles the server refuses (written by
/// the region's client, read by the server's `get_handle`). One 128-byte line per region (an
/// Apple Silicon cache line), so no two processes' slots share one.
pub const HIDDEN_OFF: usize = AREAS[area::HIDDEN].off;
pub const HIDDEN_STRIDE: usize = 128;
pub const HIDDEN_SLOTS: usize = 4;
/// A hidden slot's bit: the client is closing this handle through the server, which accepts that
/// close (and only a close) from the owning process.
pub const HIDDEN_CLOSING: u64 = 1 << 63;
const _: () = assert!(areas_ok(&AREAS, TOTAL_SIZE));
const _: () = assert!(HEADER_SIZE == DIR_OFF);
const _: () = assert!(DIR_SLOTS * DIR_SLOT_SIZE == AREAS[area::DIR].len);
const _: () = assert!(REGIONS * QUEUE_SIZE == AREAS[area::QUEUES].len);
const _: () = assert!(REGIONS * HIDDEN_STRIDE == AREAS[area::HIDDEN].len);
const _: () = assert!(HIDDEN_SLOTS * 8 <= HIDDEN_STRIDE);
// each region's slots start on a line of their own
const _: () = assert!(HIDDEN_OFF.is_multiple_of(HIDDEN_STRIDE));
const _: () = assert!(TOTAL_SIZE < u32::MAX as usize);
const _: () = assert!(REGION_SIZE.is_multiple_of(8));

// header fields
pub const H_MAGIC: usize = 0;
pub const H_VERSION: usize = 8;
pub const H_FEATURES: usize = 12;
pub const H_TOTAL: usize = 16;
pub const H_SERVER_START: usize = 24;
pub const H_WRITER_PID: usize = 32;
/// 1 while any queue may hold closes (set by clients, cleared by the server before it drains).
pub const H_PENDING: usize = 64;
/// One bit per region whose queue may hold closes.
pub const H_DIRTY: usize = 128;
pub const DIRTY_WORDS: usize = REGIONS / 64;
/// Writer counters (u64 each; informational, readers ignore them).
pub const H_STATS: usize = 1024;
pub const STAT_DRAINS: usize = 0;
pub const STAT_CLOSED: usize = 1;
pub const STAT_STALE: usize = 2;
pub const STAT_BELLS: usize = 3;
pub const STAT_REFRESH: usize = 4;
pub const STATS: usize = 8;
const _: () = assert!(H_DIRTY + DIRTY_WORDS * 8 <= H_STATS);
const _: () = assert!(H_STATS + STATS * 8 <= HEADER_SIZE);

// directory slot: pid u32 (0 empty, PID_TOMB deleted), region u32
pub const D_PID: usize = 0;
pub const D_REGION: usize = 4;
pub const PID_EMPTY: u32 = 0;
pub const PID_TOMB: u32 = u32::MAX;
pub const DIR_BITS: u32 = DIR_SLOTS.trailing_zeros();
const _: () = assert!(DIR_SLOTS.is_power_of_two());

// entry flags (low byte of word B)
pub const F_LIVE: u8 = 1;
/// A close of this handle may be queued (docs/designs/k2-handles.md §2.3).
pub const F_DEFER: u8 = 2;
/// The object has a Unix descriptor the client may cache (plain file or directory).
pub const F_FD: u8 = 4;
/// K5.4b (docs/designs/k5-sections.md §10): the index is reserved for this process (not live):
/// the server allocates no handle there, and the generation published with the reservation is
/// the one the handle will have once the process's queued creation is applied.
pub const F_RESERVED: u8 = 8;

/// Object types (the mirror's type byte; docs/designs/k2-handles.md §2.4).
pub mod ty {
    pub const OTHER: u8 = 0;
    pub const FILE: u8 = 1;
    pub const DIRECTORY: u8 = 2;
    pub const FILE_OTHER: u8 = 3;
    pub const SECTION: u8 = 4;
    pub const EVENT: u8 = 5;
    pub const MUTANT: u8 = 6;
    pub const SEMAPHORE: u8 = 7;
    pub const TIMER: u8 = 8;
    pub const KEYED_EVENT: u8 = 9;
    pub const COMPLETION: u8 = 10;
    pub const PROCESS: u8 = 11;
    pub const THREAD: u8 = 12;
    pub const TOKEN: u8 = 13;
    pub const KEY: u8 = 14;
    pub const DIRECTORY_OBJECT: u8 = 15;
    pub const SYMBOLIC_LINK: u8 = 16;
    pub const JOB: u8 = 17;
    pub const WINSTATION: u8 = 18;
    pub const DESKTOP: u8 = 19;
    pub const DEBUG_OBJECT: u8 = 20;
    /// K4b: a named pipe end (server or client; `CreatePipe`'s two ends too). Before K4b these
    /// were `FILE_OTHER`.
    pub const PIPE: u8 = 21;
    /// K7a: a file of a device that goes straight to a Unix device (`\\Device\\Null`: a server
    /// `device_file` whose device has a Unix path and no manager). Before K7a these were
    /// `FILE_OTHER`; closes are seen by the server the same way.
    pub const UNIX_DEVICE: u8 = 22;
}

/// Reserved access bits of an entry (Wine's handle table keeps the handle attributes there).
pub const ACCESS_INHERIT: u32 = 1 << 26;
pub const ACCESS_PROTECT: u32 = 1 << 27;
pub const ACCESS_RESERVED: u32 = ACCESS_INHERIT | ACCESS_PROTECT;

pub const OBJ_BITS: u32 = 48;
pub const OBJ_MASK: u64 = (1 << OBJ_BITS) - 1;

/// Word B of an entry.
#[inline]
pub const fn word_b(obj: u64, ty: u8, flags: u8) -> u64 {
    (obj & OBJ_MASK) << 16 | (ty as u64) << 8 | flags as u64
}

/// A decoded, consistent entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryVal {
    pub seq: u32,
    pub hgen: u32,
    pub access: u32,
    pub obj: u64,
    pub ty: u8,
    pub flags: u8,
}

impl EntryVal {
    #[inline]
    pub fn from_fields(seq: u32, hgen: u32, access: u32, b: u64) -> EntryVal {
        EntryVal {
            seq,
            hgen,
            access,
            obj: b >> 16,
            ty: (b >> 8) as u8,
            flags: b as u8,
        }
    }

    #[inline]
    pub fn live(&self) -> bool {
        self.flags & F_LIVE != 0
    }
}

/// Fibonacci hashing into a power-of-two table.
#[inline]
pub fn hash_u32(v: u32, bits: u32) -> usize {
    ((v as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - bits)) as usize
}

/// A mapped mirror (or a test buffer). Every accessor is bounds-checked against `len`.
#[derive(Clone, Copy)]
pub struct View {
    pub base: *mut u8,
    pub len: usize,
}

// SAFETY: the mapping is shared memory accessed only through atomics.
unsafe impl Sync for View {}
// SAFETY: as for Sync above: the mapping is shared memory accessed only through atomics and
// bounds-checked accessors, so moving a View to another thread is sound.
unsafe impl Send for View {}

impl View {
    #[inline]
    pub fn ok(&self, off: usize, len: usize) -> bool {
        off.checked_add(len).is_some_and(|e| e <= self.len) && off.is_multiple_of(len.min(8))
    }

    #[inline]
    pub fn a32(&self, off: usize) -> Option<&AtomicU32> {
        // SAFETY: in bounds and aligned (checked); the mapping lives as long as the view.
        self.ok(off, 4)
            .then(|| unsafe { &*(self.base.add(off) as *const AtomicU32) })
    }

    #[inline]
    pub fn a64(&self, off: usize) -> Option<&AtomicU64> {
        // SAFETY: as a32.
        self.ok(off, 8)
            .then(|| unsafe { &*(self.base.add(off) as *const AtomicU64) })
    }

    pub fn dir_slot(i: usize) -> usize {
        DIR_OFF + i * DIR_SLOT_SIZE
    }

    pub fn queue(region: usize) -> usize {
        QUEUES_OFF + region * QUEUE_SIZE
    }

    pub fn hidden(region: usize, slot: usize) -> usize {
        HIDDEN_OFF + region * HIDDEN_STRIDE + slot * 8
    }

    pub fn entry(region: usize, index: usize) -> usize {
        REGIONS_OFF + region * REGION_SIZE + index * ENTRY_SIZE
    }

    /// The consistent value of an entry, or None (out of range, being written, or changed
    /// during the read).
    #[inline]
    pub fn read_entry(&self, region: usize, index: usize) -> Option<EntryVal> {
        if region >= REGIONS || index >= REGION_ENTRIES {
            return None;
        }
        let off = Self::entry(region, index);
        let seq = self.a32(off + E_SEQ)?;
        let hgen = self.a32(off + E_GEN)?;
        let access = self.a32(off + E_ACCESS)?;
        let wb = self.a64(off + E_B)?;
        let s1 = seq.load(Ordering::Acquire);
        if s1 & 1 != 0 {
            return None;
        }
        let g = hgen.load(Ordering::Relaxed);
        let a = access.load(Ordering::Relaxed);
        let b = wb.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = seq.load(Ordering::Relaxed);
        (s1 == s2).then(|| EntryVal::from_fields(s1, g, a, b))
    }

    /// Writer: replaces an entry's access and word B; `new_handle` starts a new generation (the
    /// index was allocated). Returns the generation.
    pub fn write_entry(
        &self,
        region: usize,
        index: usize,
        access: u32,
        b: u64,
        new_handle: bool,
    ) -> Option<u32> {
        if region >= REGIONS || index >= REGION_ENTRIES {
            return None;
        }
        let off = Self::entry(region, index);
        let seq = self.a32(off + E_SEQ)?;
        let hgen = self.a32(off + E_GEN)?;
        let acc = self.a32(off + E_ACCESS)?;
        let wb = self.a64(off + E_B)?;
        let odd = seq.load(Ordering::Relaxed) | 1;
        seq.store(odd, Ordering::Relaxed);
        fence(Ordering::Release);
        let mut g = hgen.load(Ordering::Relaxed);
        if new_handle {
            g = g.wrapping_add(1).max(1);
            hgen.store(g, Ordering::Relaxed);
        }
        acc.store(access, Ordering::Relaxed);
        wb.store(b, Ordering::Relaxed);
        seq.store(odd.wrapping_add(1), Ordering::Release);
        Some(g)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every area of the mirror comes from one table, and no two areas overlap.
    /// Every pair is walked here (the const assert on [`areas_ok`] stops the build as well), each
    /// accessor's first and last word lies inside its own area, and the checker refuses the
    /// version 2 layout, whose hidden slots (512 KiB) and server words (768 KiB) lay on the life
    /// records.
    #[test]
    fn mirror_areas_are_pairwise_disjoint() {
        use crate::obj::life;
        for (i, a) in AREAS.iter().enumerate() {
            assert!(a.len != 0 && a.off + a.len <= TOTAL_SIZE, "{}", a.name);
            for b in &AREAS[i + 1..] {
                assert!(
                    a.off + a.len <= b.off || b.off + b.len <= a.off,
                    "{} [{:#x}, {:#x}) overlaps {} [{:#x}, {:#x})",
                    a.name,
                    a.off,
                    a.off + a.len,
                    b.name,
                    b.off,
                    b.off + b.len
                );
            }
        }
        assert!(areas_ok(&AREAS, TOTAL_SIZE));
        let inside = |idx: usize, first: usize, last_end: usize| {
            let a = &AREAS[idx];
            assert!(
                a.off <= first && first < last_end && last_end <= a.off + a.len,
                "{}: [{first:#x}, {last_end:#x}) outside [{:#x}, {:#x})",
                a.name,
                a.off,
                a.off + a.len
            );
        };
        let last = REGIONS - 1;
        inside(area::HEADER, H_MAGIC, H_STATS + STATS * 8);
        inside(
            area::DIR,
            View::dir_slot(0),
            View::dir_slot(DIR_SLOTS - 1) + DIR_SLOT_SIZE,
        );
        inside(area::QUEUES, View::queue(0), View::queue(last) + QUEUE_SIZE);
        inside(
            area::HIDDEN,
            View::hidden(0, 0),
            View::hidden(last, HIDDEN_SLOTS - 1) + 8,
        );
        inside(
            area::PRIOCLASS,
            life::PRIOCLASS_OFF,
            life::PRIOCLASS_OFF + REGIONS * 8,
        );
        inside(
            area::THRINFO,
            life::THRINFO_OFF,
            life::THRINFO_OFF + REGIONS * 8,
        );
        inside(
            area::POST,
            life::POST_OFF,
            life::POST_OFF + REGIONS * life::POST_SLOTS * 8,
        );
        inside(area::EPOCH, life::EPOCH_OFF, life::EPOCH_OFF + REGIONS * 8);
        inside(area::RUN, life::RUN_OFF, life::RUN_OFF + REGIONS * 8);
        inside(
            area::LIFE,
            life::LIFE_OFF,
            life::LIFE_OFF + life::LIFE_SLOTS * life::REC_SIZE,
        );
        inside(
            area::REGIONS,
            View::entry(0, 0),
            View::entry(last, REGION_ENTRIES - 1) + ENTRY_SIZE,
        );
        // the offsets K8a to K8c shipped with did not move
        assert_eq!(
            (
                life::THRINFO_OFF,
                life::POST_OFF,
                life::EPOCH_OFF,
                life::RUN_OFF,
                life::LIFE_OFF,
                REGIONS_OFF
            ),
            (0x7_9000, 0x7_a000, 0x7_e000, 0x7_f000, 0x8_0000, 0x10_0000)
        );
        assert_eq!((DIR_OFF, QUEUES_OFF), (0x1000, 0x9000));
        // version 2: hidden slots at 512 KiB, server words at 768 KiB
        let mut v2 = AREAS.to_vec();
        v2[area::HIDDEN].off = 512 << 10;
        assert!(!areas_ok(&v2, TOTAL_SIZE), "out of order");
        v2.sort_by_key(|a| a.off);
        assert!(!areas_ok(&v2, TOTAL_SIZE), "on top of the life records");
        let mut words = AREAS.to_vec();
        words.insert(
            area::REGIONS,
            Area {
                name: "v2 server words",
                off: 768 << 10,
                len: 64 << 10,
            },
        );
        assert!(!areas_ok(&words, TOTAL_SIZE));
        let mut short = AREAS.to_vec();
        short.pop();
        assert!(
            !areas_ok(&short, TOTAL_SIZE),
            "the table must end the mirror"
        );
    }

    #[test]
    fn layout_fits() {
        assert_eq!(QUEUE_SLOTS, 63);
        const { assert!(TOTAL_SIZE <= 194 << 20) };
        assert_eq!(View::entry(1, 0) - View::entry(0, 0), REGION_SIZE);
    }

    #[test]
    fn entries_round_trip_and_generations() {
        let mut buf = vec![0u64; TOTAL_SIZE / 8];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len: TOTAL_SIZE,
        };
        assert_eq!(
            v.read_entry(3, 7).unwrap(),
            EntryVal::from_fields(0, 0, 0, 0)
        );
        let b = word_b(0x7f12_3456_7890, ty::FILE, F_LIVE | F_DEFER | F_FD);
        assert_eq!(
            v.write_entry(3, 7, 0x12019f | ACCESS_INHERIT, b, true)
                .unwrap(),
            1
        );
        let e = v.read_entry(3, 7).unwrap();
        assert_eq!((e.seq, e.hgen), (2, 1));
        assert_eq!(e.access, 0x12019f | ACCESS_INHERIT);
        assert_eq!(e.obj, 0x7f12_3456_7890);
        assert_eq!(e.ty, ty::FILE);
        assert!(e.live());
        // an in-place change keeps the generation, a close too
        assert_eq!(v.write_entry(3, 7, 0x10000, b, false).unwrap(), 1);
        assert_eq!(v.write_entry(3, 7, 0, 0, false).unwrap(), 1);
        let e = v.read_entry(3, 7).unwrap();
        assert!(!e.live());
        assert_eq!((e.seq, e.hgen), (6, 1));
        // the next allocation is a new generation
        assert_eq!(
            v.write_entry(3, 7, 1, word_b(1, 0, F_LIVE), true).unwrap(),
            2
        );
        // an odd seq (a writer in progress) is never read
        v.a32(View::entry(3, 7))
            .unwrap()
            .store(9, Ordering::Relaxed);
        assert!(v.read_entry(3, 7).is_none());
        // the next write from an odd seq still ends even
        v.write_entry(3, 7, 1, word_b(1, 0, F_LIVE), false).unwrap();
        assert_eq!(v.read_entry(3, 7).unwrap().seq, 10);
        assert!(v.read_entry(REGIONS, 0).is_none());
        assert!(v.read_entry(0, REGION_ENTRIES).is_none());
    }

    #[test]
    fn short_views_are_misses() {
        let mut buf = vec![0u64; 512];
        let v = View {
            base: buf.as_mut_ptr().cast(),
            len: 4096,
        };
        assert!(v.read_entry(0, 0).is_none());
        assert!(v.a64(4096).is_none());
        assert!(v.a32(4093).is_none());
    }
}

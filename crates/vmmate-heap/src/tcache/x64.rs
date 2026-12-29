// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! The thread-cache fast paths as two aarch64 leaves for the x64 JIT (docs/designs/x64-heap-binding.md).
//!
//! The x64 tier calls them with BL from generated code at a HeapAlloc/HeapFree call site, before
//! (instead of) the entry thunk into ntdll's RtlAllocateHeap/RtlFreeHeap. They are [`super::fast_alloc`]
//! plus heap::alloc's small-block tail and [`super::fast_way`] plus locate() and push for a small
//! block, written out instruction by instruction, with every offset and constant taken from the
//! Rust structs ([`crate::heap::abi`], [`Row`]). Anything they do not serve exactly is a miss, and
//! the caller makes the ordinary call, which runs the Rust path from the start.
//!
//! Register contract (both leaves):
//! - in: x0 = heap handle, x1 = flags (w1), x2 = size (alloc) or block (free), x17 = the thread's
//!   TCache slot value (null and DEAD are misses);
//! - out: x10 = 1 on a hit with x9 = the block (alloc) or 1 (free); x10 = 0 on a miss. A miss
//!   changes nothing a later call could tell from the Rust path's state: at most the way's LRU stamp
//!   (touch, as tcache::hit does before its own misses) and, for a free that lost its metadata swap
//!   to a racing free of the same block, the cleared metadata (see below);
//! - clobbered: x9-x12, x16, x17 and NZCV, and on a hit also x3-x5 (R9-R11, volatile in the x64 ABI;
//!   a miss puts them back from the TCache, so the ordinary call starts from the guest's exact
//!   registers). x0-x2, x6-x8, x13-x15, x18-x30, sp and every vector register are left alone (they
//!   hold the x64 guest's state). tests/x64leaf.rs checks this on every call.
//!
//! Memory ordering matches the Rust code: EPOCH and the radix entries with LDAR (Acquire), the
//! run entry and the slab magic with LDAR, the free check of the slot's metadata with LDARH, the
//! allocation's metadata store with STLRH (Release) and the free's metadata swap with SWPALH
//! (AcqRel). Everything else is the calling thread's own way.
//!
//! One difference from the Rust free: a free that loses the metadata swap to another thread's free
//! of the same block is a miss, and the ordinary call looks the block up again (Rust returns
//! STATUS_INVALID_PARAMETER at once). Only an app that frees one block on two threads at once gets
//! there, and if the winner reallocated the block in between, the ordinary call frees it: the same
//! outcome the Rust path has when that app's second free arrives a moment later.

use core::sync::atomic::AtomicU32;

use super::{BASE, cap};
use crate::class::{self, NCLASS, SLAB_HDR, UNIT};
use crate::heap::{EPOCH, abi};

/// Bumped whenever the leaves' contract or what they read changes.
pub const ABI_VERSION: u32 = 1;

/// One size class as the leaves read it.
#[repr(C)]
struct Row {
    size: u32,
    base: u16,
    cap: u16,
    /// slab_bytes - 1
    mask: u32,
    first: u16,
    meta: u16,
    nslots: u16,
    _pad0: u16,
    _pad1: u32,
    recip: u64,
}

#[repr(C, align(128))]
struct Ctx {
    rows: [Row; NCLASS],
    epoch: *const AtomicU32,
    root: *const u8,
    seg_magic: usize,
    slab_magic: usize,
}

// SAFETY: read-only after compile time; the pointers name statics.
unsafe impl Sync for Ctx {}

const fn rows() -> [Row; NCLASS] {
    let mut t = [const {
        Row {
            size: 0,
            base: 0,
            cap: 0,
            mask: 0,
            first: 0,
            meta: 0,
            nslots: 0,
            _pad0: 0,
            _pad1: 0,
            recip: 0,
        }
    }; NCLASS];
    let mut c = 0;
    while c < NCLASS {
        let (n, off) = class::geometry(c);
        let bytes = class::slab_units(c) * UNIT;
        assert!(bytes <= 1 << 31 && off < 1 << 16 && n < 1 << 16 && BASE[c] < 1 << 16);
        t[c] = Row {
            size: class::class_size(c) as u32,
            base: BASE[c] as u16,
            cap: cap(c) as u16,
            mask: (bytes - 1) as u32,
            first: off as u16,
            meta: (SLAB_HDR + n.div_ceil(64) * 8) as u16,
            nslots: n as u16,
            _pad0: 0,
            _pad1: 0,
            recip: class::recip_of(c),
        };
        c += 1;
    }
    t
}

static CTX: Ctx = Ctx {
    rows: rows(),
    epoch: &EPOCH.0 as *const AtomicU32,
    root: &crate::radix::ROOT as *const _ as *const u8,
    seg_magic: abi::SEG_MAGIC,
    slab_magic: abi::SLAB_MAGIC,
};

/// The constants a TCache carries for the leaves.
pub(crate) fn ctx() -> *const u8 {
    &CTX as *const Ctx as *const u8
}

/// The calling thread's TCache slot value as a caller of the leaves passes it in x17 (0 without a
/// slot), for tests.
#[doc(hidden)]
pub fn slot_value() -> usize {
    // SAFETY: the slot is this thread's.
    super::slot().map_or(0, |s| unsafe { *s } as usize)
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
mod leaf {
    use core::mem::offset_of;

    use super::super::{BIG, BUDGET, DEAD, TCache, WAYS, Way};
    use super::*;
    use crate::class::SMALL_MAX;

    /// Largest zeroing an alloc hit does (HEAP_ZERO_MEMORY); bigger ones miss.
    const ZERO_MAX: usize = 256;

    unsafe extern "C" {
        static vmh_x64_alloc: u8;
        static vmh_x64_free: u8;
    }

    /// The addresses of the alloc and free leaves.
    pub fn leaves() -> (usize, usize) {
        (
            &raw const vmh_x64_alloc as usize,
            &raw const vmh_x64_free as usize,
        )
    }

    #[cfg(target_vendor = "apple")]
    macro_rules! name {
        ($n:literal) => {
            concat!("_", $n)
        };
    }
    #[cfg(not(target_vendor = "apple"))]
    macro_rules! name {
        ($n:literal) => {
            $n
        };
    }

    const _: () = {
        assert!(offset_of!(TCache, ways) % 128 == 0 && offset_of!(TCache, ways) < 4096);
        assert!(size_of::<Way>() < 65536 && size_of::<Row>() == 32);
        assert!(offset_of!(Way, slots) < 4096 && offset_of!(Way, count) < 4096);
        assert!(offset_of!(Ctx, rows) == 0 && offset_of!(Ctx, slab_magic) < 32760);
        assert!(abi::H_FLAGS < 16380 && abi::H_USER_LOCKS < 16380 && abi::H_FLUSH_GEN < 16380);
        assert!(abi::S_RUNMAP < 32760 && abi::SL_CLASS < 16380);
        assert!(crate::HEAP_ZERO_MEMORY == 1 << 3);
        assert!(crate::HEAP_USER_FLAGS_MASK | crate::HEAP_ADD_USER_INFO == 0xf00);
        assert!(offset_of!(TCache, spill) % 8 == 0 && offset_of!(TCache, spill) < 488);
        assert!(DEAD == 1 && WAYS < 4096 && BUDGET < 65536 << 16);
    };

    core::arch::global_asm!(
        ".arch_extension lse",
        // x9 = the way of TCache x17 for heap x0 with the current EPOCH, the most recently used
        // way first (tcache::hit, touch included), else a branch to 9f. Uses x10-x12.
        ".macro VMH_WAY",
        "ldr x9, [x16, #{c_epoch}]",
        "ldar w12, [x9]",
        "ldr w11, [x17, #{t_mru}]",
        "mov x10, #{way_size}",
        "madd x9, x11, x10, x17",
        "add x9, x9, #{t_ways}",
        "ldr x10, [x9, #{w_heap}]",
        "cmp x10, x0",
        "b.ne 1f",
        "ldr w10, [x9, #{w_epoch}]",
        "cmp w10, w12",
        "b.eq 3f",
        "1:",
        "mov x11, #0",
        "2:",
        "mov x10, #{way_size}",
        "madd x9, x11, x10, x17",
        "add x9, x9, #{t_ways}",
        "ldr x10, [x9, #{w_heap}]",
        "cmp x10, x0",
        "b.ne 4f",
        "ldr w10, [x9, #{w_epoch}]",
        "cmp w10, w12",
        "b.ne 4f",
        "ldr w10, [x17, #{t_clock}]",
        "add w10, w10, #1",
        "str w10, [x17, #{t_clock}]",
        "str w10, [x9, #{w_used}]",
        "str w11, [x17, #{t_mru}]",
        "b 3f",
        "4:",
        "add x11, x11, #1",
        "cmp x11, #{ways}",
        "b.lo 2b",
        "b 9f",
        "3:",
        // the heap of way x9 (== x0) serves fast paths at the way's flush generation
        // (Heap::fast_ok), else 9f
        "ldr w10, [x0, #{h_user_locks}]",
        "cbnz w10, 9f",
        "ldr w10, [x0, #{h_flush_gen}]",
        "ldr w11, [x9, #{w_fgen}]",
        "cmp w10, w11",
        "b.ne 9f",
        ".endm",
        //
        ".text",
        ".p2align 4",
        concat!(".globl ", name!("vmh_x64_alloc")),
        concat!(name!("vmh_x64_alloc"), ":"),
        "cmp x17, #{dead}",
        "b.ls 8f",
        "stp x3, x4, [x17, #{t_spill}]",
        "str x5, [x17, #{t_spill2}]",
        "tst w1, #{user_flags}",
        "b.ne 9f",
        "mov x10, #{small_max}",
        "cmp x2, x10",
        "b.hi 9f",
        "ldr x16, [x17, #{t_ctx}]",
        "VMH_WAY",
        // x3 = class_of(size)
        "subs x3, x2, #1",
        "csel x3, xzr, x3, lo",
        "cmp x3, #255",
        "b.hi 1f",
        "lsr x3, x3, #4",
        "b 2f",
        "1:",
        "clz x4, x3",
        "mov x5, #63",
        "sub x4, x5, x4",
        "sub x5, x4, #3",
        "lsr x5, x3, x5",
        "and x5, x5, #7",
        "sub x4, x4, #8",
        "add x3, x5, x4, lsl #3",
        "add x3, x3, #16",
        "2:",
        // x5 = count[c], x4 = &count[0]
        "add x4, x9, #{w_count}",
        "ldrb w5, [x4, x3]",
        "cbz w5, 9f",
        // x12 = the bytes to zero: round_up(size, 8) when (flags | heap.flags) has
        // HEAP_ZERO_MEMORY, a miss above ZERO_MAX
        "mov x12, #0",
        "ldr w10, [x0, #{h_flags}]",
        "orr w10, w10, w1",
        "tbz w10, #3, 3f",
        "add x12, x2, #7",
        "and x12, x12, #0xfffffffffffffff8",
        "cmp x12, #{zero_max}",
        "b.hi 9f",
        "3:",
        // commit: pop the bin's top slot, BIG bytes down
        "add x16, x16, x3, lsl #5",
        "sub w5, w5, #1",
        "strb w5, [x4, x3]",
        "ldr w10, [x16, #{r_size}]",
        "cmp x3, #{big}",
        "b.lo 4f",
        "ldr x11, [x17, #{t_big}]",
        "sub x11, x11, x10",
        "str x11, [x17, #{t_big}]",
        "4:",
        "ldrh w11, [x16, #{r_base}]",
        "add w11, w11, w5",
        "add x4, x9, #{w_slots}",
        "ldr x4, [x4, x11, lsl #3]",
        // the slot's metadata: small_meta(c, size, 0), released (heap::alloc)
        "ldr w11, [x16, #{r_mask}]",
        "bic x11, x4, x11",
        "ldrh w3, [x16, #{r_first}]",
        "sub x5, x4, x11",
        "sub x5, x5, x3",
        "ldr x3, [x16, #{r_recip}]",
        "mul x5, x5, x3",
        "lsr x5, x5, #32",
        "ldrh w3, [x16, #{r_meta}]",
        "add x11, x11, x3",
        "add x11, x11, x5, lsl #1",
        "sub w10, w10, w2",
        "orr w10, w10, #{m_alloc}",
        "stlrh w10, [x11]",
        "cbz x12, 6f",
        "mov x10, x4",
        "5:",
        "str xzr, [x10], #8",
        "subs x12, x12, #8",
        "b.ne 5b",
        "6:",
        "mov x9, x4",
        "mov x10, #1",
        "ret",
        "9:",
        "ldp x3, x4, [x17, #{t_spill}]",
        "ldr x5, [x17, #{t_spill2}]",
        "8:",
        "mov x10, #0",
        "ret",
        //
        ".p2align 4",
        concat!(".globl ", name!("vmh_x64_free")),
        concat!(name!("vmh_x64_free"), ":"),
        "cmp x17, #{dead}",
        "b.ls 8f",
        "stp x3, x4, [x17, #{t_spill}]",
        "str x5, [x17, #{t_spill2}]",
        "ldr x16, [x17, #{t_ctx}]",
        "VMH_WAY",
        // locate(heap, p): a 16-byte aligned pointer of the radix map's range
        "cbz x2, 9f",
        "tst x2, #15",
        "b.ne 9f",
        "lsr x3, x2, #48",
        "cbnz x3, 9f",
        "ldr x3, [x16, #{c_root}]",
        "ldar x3, [x3]",
        "cbz x3, 9f",
        "ubfx x4, x2, #32, #16",
        "add x3, x3, x4, lsl #3",
        "ldar x3, [x3]",
        "cbz x3, 9f",
        "ubfx x4, x2, #16, #16",
        "add x3, x3, x4, lsl #3",
        "ldar x3, [x3]",
        "cbz x3, 9f",
        // x3 = the owner: one of this heap's segments (a large block is a miss)
        "ldr x4, [x3]",
        "eor x4, x4, x3",
        "ldr x5, [x16, #{c_seg_magic}]",
        "cmp x4, x5",
        "b.ne 9f",
        "ldr x4, [x3, #{s_heap}]",
        "cmp x4, x0",
        "b.ne 9f",
        "ldr x4, [x3, #{s_data}]",
        "subs x5, x2, x4",
        "b.lo 9f",
        "lsr x5, x5, #12",
        "ldr x10, [x3, #{s_units}]",
        "cmp x5, x10",
        "b.hs 9f",
        // x5 = the run's start unit (Segment::run_start), x11 = its entry: a slab run
        "ldr x10, [x3, #{s_runmap}]",
        "add x11, x10, x5, lsl #2",
        "ldar w11, [x11]",
        "lsr w12, w11, #30",
        "cmp w12, #{r_cont}",
        "b.ne 1f",
        "and w12, w11, #{r_len}",
        "subs x5, x5, x12",
        "b.lo 9f",
        "1:",
        "add x11, x10, x5, lsl #2",
        "ldar w11, [x11]",
        "lsr w12, w11, #30",
        "cmp w12, #{r_slab}",
        "b.ne 9f",
        // x4 = the run, x3 = its class, x16 = the class's row; the slab is aligned, valid and of
        // that class
        "add x4, x4, x5, lsl #12",
        "ubfx x3, x11, #16, #8",
        "cmp x3, #{nclass}",
        "b.hs 9f",
        "ldr x12, [x16, #{c_slab_magic}]",
        "add x16, x16, x3, lsl #5",
        "ldr w10, [x16, #{r_mask}]",
        "tst x4, x10",
        "b.ne 9f",
        "ldar x10, [x4]",
        "eor x10, x10, x4",
        "cmp x10, x12",
        "b.ne 9f",
        "ldr w10, [x4, #{sl_class}]",
        "cmp x10, x3",
        "b.ne 9f",
        // x11 = the slot: the offset from the first block divides exactly
        "ldrh w10, [x16, #{r_first}]",
        "add x10, x4, x10",
        "subs x5, x2, x10",
        "b.lo 9f",
        "ldr x10, [x16, #{r_recip}]",
        "mul x11, x5, x10",
        "lsr x11, x11, #32",
        "ldrh w10, [x16, #{r_nslots}]",
        "cmp x11, x10",
        "b.hs 9f",
        "ldr w10, [x16, #{r_size}]",
        "mul x12, x11, x10",
        "cmp x12, x5",
        "b.ne 9f",
        // x12 = &meta[slot]: allocated
        "ldrh w10, [x16, #{r_meta}]",
        "add x12, x4, x10",
        "add x12, x12, x11, lsl #1",
        "ldarh w10, [x12]",
        "tbz w10, #15, 9f",
        // push's flush rule (tcache::push) is a miss: the bin is full, or BIG bytes would pass
        // BUDGET
        "add x4, x9, #{w_count}",
        "ldrb w5, [x4, x3]",
        "ldrh w10, [x16, #{r_cap}]",
        "cmp w5, w10",
        "b.eq 9f",
        "cbz w5, 2f",
        "mov x11, #0",
        "cmp x3, #{big}",
        "b.lo 1f",
        "ldr w11, [x16, #{r_size}]",
        "1:",
        "ldr x10, [x17, #{t_big}]",
        "add x10, x10, x11",
        "mov x11, #{budget}",
        "cmp x10, x11",
        "b.hi 9f",
        "2:",
        // commit: clear the metadata (a racing free of the same block has one winner; the loser
        // misses and the ordinary call reports it), push, BIG bytes up
        "swpalh wzr, w10, [x12]",
        "tbz w10, #15, 9f",
        "ldrh w10, [x16, #{r_base}]",
        "add w10, w10, w5",
        "add x11, x9, #{w_slots}",
        "str x2, [x11, x10, lsl #3]",
        "add w5, w5, #1",
        "strb w5, [x4, x3]",
        "cmp x3, #{big}",
        "b.lo 3f",
        "ldr x10, [x17, #{t_big}]",
        "ldr w11, [x16, #{r_size}]",
        "add x10, x10, x11",
        "str x10, [x17, #{t_big}]",
        "3:",
        "mov x9, #1",
        "mov x10, #1",
        "ret",
        "9:",
        "ldp x3, x4, [x17, #{t_spill}]",
        "ldr x5, [x17, #{t_spill2}]",
        "8:",
        "mov x10, #0",
        "ret",
        ".purgem VMH_WAY",
        dead = const DEAD,
        user_flags = const crate::HEAP_USER_FLAGS_MASK,
        small_max = const SMALL_MAX,
        zero_max = const ZERO_MAX,
        big = const BIG,
        budget = const BUDGET,
        ways = const WAYS,
        nclass = const NCLASS,
        m_alloc = const abi_m_alloc(),
        r_cont = const abi::R_CONT,
        r_slab = const abi::R_SLAB,
        r_len = const abi::R_LEN,
        way_size = const size_of::<Way>(),
        t_ways = const offset_of!(TCache, ways),
        t_mru = const offset_of!(TCache, mru),
        t_clock = const offset_of!(TCache, clock),
        t_big = const offset_of!(TCache, big),
        t_ctx = const offset_of!(TCache, ctx),
        t_spill = const offset_of!(TCache, spill),
        t_spill2 = const offset_of!(TCache, spill) + 16,
        w_heap = const offset_of!(Way, heap),
        w_epoch = const offset_of!(Way, epoch),
        w_fgen = const offset_of!(Way, fgen),
        w_used = const offset_of!(Way, used),
        w_count = const offset_of!(Way, count),
        w_slots = const offset_of!(Way, slots),
        h_flags = const abi::H_FLAGS,
        h_user_locks = const abi::H_USER_LOCKS,
        h_flush_gen = const abi::H_FLUSH_GEN,
        s_heap = const abi::S_HEAP,
        s_data = const abi::S_DATA,
        s_units = const abi::S_UNITS,
        s_runmap = const abi::S_RUNMAP,
        sl_class = const abi::SL_CLASS,
        c_epoch = const offset_of!(Ctx, epoch),
        c_root = const offset_of!(Ctx, root),
        c_seg_magic = const offset_of!(Ctx, seg_magic),
        c_slab_magic = const offset_of!(Ctx, slab_magic),
        r_size = const offset_of!(Row, size),
        r_base = const offset_of!(Row, base),
        r_cap = const offset_of!(Row, cap),
        r_mask = const offset_of!(Row, mask),
        r_first = const offset_of!(Row, first),
        r_meta = const offset_of!(Row, meta),
        r_nslots = const offset_of!(Row, nslots),
        r_recip = const offset_of!(Row, recip),
    );

    const fn abi_m_alloc() -> u32 {
        crate::heap::M_ALLOC as u32
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
pub use leaf::leaves;

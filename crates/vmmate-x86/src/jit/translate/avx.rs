//! VEX-encoded instructions in generated code (AVX, AVX2, FMA3).
//!
//! The low 128 bits of YMMn are XMMn's pinned register (vn); the upper halves live in
//! `CpuState::ymmh`. Within a block, generated code keeps copies of them in the pool registers
//! v24..v31 ([`YCache`]): a write stores to the state at once (write-through) and leaves the
//! value in a pool register, and a read takes the pool register when one holds it. The state
//! in memory is therefore exact at every instruction boundary and at every faulting access:
//! host faults, guest faults, suspensions and context captures need nothing from the pool.
//! The cache is forgotten (at translation time: nothing runs) wherever code may clobber
//! v24..v31 or change the state's upper halves: an interpreter helper call, any call out of
//! generated code, and every non-VEX instruction outside a short list of integer forms
//! ([`keeps_ycache`], [`calls_out`]). The pool registers double as the VEX forms' scratch
//! registers.
//!
//! A VEX form of a legacy lane operation is the legacy translation (`Tr::sse`) applied to each
//! lane: lane 0 with vvvv's register copied into the destination first, lane 1 on pool
//! registers. Packed ADD/SUB/MUL/DIV and FMA3 have their own paths with one NaN check for both
//! lanes. Every memory operand is loaded before any guest register changes, so a fault leaves
//! the instruction restartable. VEX.128 writes zero the destination's upper half (two stores of
//! XZR). Everything not handled here (and every lane form the legacy translator would hand to
//! its own helper fallback) runs in the interpreter helper.

use super::*;
use crate::decode::FmaK;

const N: Operand = Operand::None;

/// Legacy pool (`Config::vra == false`): v24..v31.
const POOL_LEGACY: V = 24;
const NPOOL_LEGACY: usize = 8;
/// Wide pool (`Config::vra == true`): v18..v31.
const POOL_VRA: V = 18;
const NPOOL_VRA: usize = 14;
const MAX_NPOOL: usize = NPOOL_VRA;

/// Translation-time state of the pool registers (see the module comment).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct YCache {
    /// First pool register (`24` legacy; `18` under `Config::vra` once slice 3 activates it).
    base: V,
    /// Number of active pool slots (`8` legacy; `14` under `Config::vra` once slice 3 activates it).
    len: usize,
    /// Bit n of `held[k]`: v(base + k) holds YMMn's upper half (equal halves share a register).
    held: [u16; MAX_NPOOL],
    /// Last use (LRU replacement).
    age: [u32; MAX_NPOOL],
    clock: u32,
    /// Pool registers the current instruction uses (never reallocated within it).
    pinned: u16,
    /// Pool registers out of the pool: [`ACC`] (and [`ACC2`]) while a deferred run is translated.
    reserved: u16,
    /// `Config::ycache_loop`: the YMM registers whose copies a self-loop's head assumes,
    /// evicted only when no other copy can be (0 otherwise).
    keep: u16,
    /// `Config::avxq`'s AVXQ_DEFER: YMM registers whose upper half only its pool register holds
    /// (the state's is stale), stored by [`Tr::yflush`] before the next instruction that can
    /// fault, call out or leave ([`keeps_dirty`]), or when its register is reused.
    dirty: u16,
    /// `Config::ywb`: pool registers holding upper halves that were unstored at the current
    /// instruction's start, which its state record names. Never reallocated within the
    /// instruction ([`Tr::yalloc`] gives up the block's YWB translation when it must).
    protect: u16,
    /// `Config::ywb`: pool registers known to hold zero (VEX.128 writes' upper halves).
    zero: u16,
    /// `Config::mmxv` (OPT-X64 MMXV, translate/mmx.rs): bit n of `mm[k]`: v(base + k)'s low 64
    /// bits hold MMn (its upper half unspecified; registers equal at a MOVQ share one). Written
    /// through: `X87::exact_m` is always exact, so a copy is never unstored.
    mm: [u8; MAX_NPOOL],
    /// `Config::mmxwb` (OPT-X64 MMXWB): MMX registers whose value only their copy holds
    /// (`X87::exact_m`'s is stale), stored by [`Tr::mflush`] before the next instruction that is
    /// not one of [`Tr::mm_keeps`]'s, by every [`Tr::yflush`], or when the register is reused.
    mm_dirty: u8,
    /// `Config::mmxr`: MMX registers whose sign/exponent mark (0xffff, after a write) is owed,
    /// stored with the unstored values by [`Tr::mflush`] (merged where adjacent).
    se_owed: u8,
    /// `Config::vra`: `v18..v23` are blocked from allocation for the current instruction because
    /// it may clobber them directly (`clobbers_low_pool`). Cleared in [`YCache::end`].
    low_blocked: bool,
    /// Debug guard (`Config::vra`): pool slots handed out for writing/scratch during the current
    /// instruction (cleared in [`YCache::begin`] and [`YCache::end`]).
    #[cfg(debug_assertions)]
    handed_out: u16,
    /// Test hook: force [`YCache::victim`] exhaustion for the current instruction (pins every pool
    /// slot in [`YCache::begin`]; cleared in [`YCache::end`]).
    #[cfg(feature = "test-hooks")]
    force_exhaust: bool,
}

/// `Config::vra` dynamic pool registers held by [`MbKeep`] as an evictable hint.
#[derive(Clone, Copy, Debug)]
struct MbRegs {
    mask: V,
    lo: (V, V),
    hi: Option<(V, V)>,
}

/// `Config::maddubs_keep` (OPT-X64 MADDKEEP): what a PMADDUBSW left in its scratch registers
/// (the multiplier's sign-extended even and odd bytes, [`MB_LO`] and [`MB_HI`], and the 0x00ff
/// mask in v18 — or dynamic pool registers under `Config::vra`) for the next instruction, when
/// that one is the PMADDUBSW at `next`, takes XMM/YMM `b` as its multiplier and nothing was
/// emitted since `end` ([`Tr::mb_take`]).
#[derive(Clone, Copy, Debug)]
pub(super) struct MbKeep {
    b: u8,
    lo: bool,
    hi: bool,
    end: usize,
    next: u64,
    /// `Config::vra`: dynamic pool registers (evictable hint; cleared by `yalloc` on reuse).
    regs: Option<MbRegs>,
}

impl MbKeep {
    fn uses(&self, v: V) -> bool {
        let Some(r) = self.regs else {
            return false;
        };
        v == r.mask || v == r.lo.0 || v == r.lo.1 || r.hi.is_some_and(|(h0, h1)| v == h0 || v == h1)
    }

    fn uses_low(&self) -> bool {
        let Some(r) = self.regs else {
            return false;
        };
        r.mask < 24 || r.lo.0 < 24 || r.lo.1 < 24 || r.hi.is_some_and(|(h0, h1)| h0 < 24 || h1 < 24)
    }

    fn slot_mask(&self, yc: &YCache) -> u16 {
        let Some(r) = self.regs else {
            return 0;
        };
        let mut m = 0u16;
        for v in [r.mask, r.lo.0, r.lo.1] {
            if let Some(k) = yc.pool_index(v) {
                m |= 1 << k;
            }
        }
        if let Some((h0, h1)) = r.hi {
            for v in [h0, h1] {
                if let Some(k) = yc.pool_index(v) {
                    m |= 1 << k;
                }
            }
        }
        m
    }
}

/// `Config::maddubs_keep`: where the multiplier's even and odd bytes (sign-extended to 16 bits)
/// are kept, for its low and its high 128 bits. Scratch registers no other part of a
/// PMADDUBSW uses (its lanes take v19 and v21, the mask v18; pool registers v24..v31 hold the
/// upper halves and the 256-bit result's).
pub(super) const MB_LO: (V, V) = (20, 22);
const MB_HI: (V, V) = (23, VB);

/// TIER3 WP-C (YWB): blocks translated again without `Config::ywb` because its construction
/// rule did not hold (a protected pool register needed, or a call out with unstored halves);
/// should stay 0.
pub static YWB_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// TIER3 WP-C (YWB): instructions that can fault translated with upper halves unstored
/// (their state record names them).
pub static YWB_KEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// OPT-X64 S1 VRA: low-pool (`v18..v23`) evictions before instructions that clobber them.
pub static VRA_LOW_EVICTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// OPT-X64 S1 VRA: `lanes3` in-place `a1` upper-half reuses (saving a `ytmp()` allocation).
pub static VRA_INPLACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// OPT-X64 S1 VRA: mid-block dirty spills in `yalloc`/`ywb_begin`.
pub static VRA_SPILLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// OPT-X64 MADDKEEP: `vpmaddubsw` instructions that reused a kept multiplier (`mb_take` /
/// `mb_take_vra` hits).
pub static MADDKEEP_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The NaN accumulator of a deferred run of float operations (x86-emulator.md 10.38): the last
/// pool register (v31), out of the pool while the run is translated (translate.rs `Tr::run_begin`).
pub(super) const ACC: V = 31;
/// The second NaN accumulator (`Config::nan_acc2`): the pool register below [`ACC`] (v30).
pub(super) const ACC2: V = ACC - 1;
const _: () =
    assert!(POOL_LEGACY + NPOOL_LEGACY as V - 1 == ACC && POOL_VRA + NPOOL_VRA as V - 1 == ACC);

impl YCache {
    /// An empty cache for a block (`v18..v31` when `vra`, `v24..v31` otherwise).
    pub(super) fn new(vra: bool) -> YCache {
        let (base, len) = if vra {
            (POOL_VRA, NPOOL_VRA)
        } else {
            (POOL_LEGACY, NPOOL_LEGACY)
        };
        YCache {
            base,
            len,
            held: [0; MAX_NPOOL],
            age: [0; MAX_NPOOL],
            clock: 0,
            pinned: 0,
            reserved: 0,
            keep: 0,
            dirty: 0,
            protect: 0,
            zero: 0,
            mm: [0; MAX_NPOOL],
            mm_dirty: 0,
            se_owed: 0,
            low_blocked: false,
            #[cfg(debug_assertions)]
            handed_out: 0,
            #[cfg(feature = "test-hooks")]
            force_exhaust: false,
        }
    }

    /// An empty cache with the same pool geometry (`base`, `len`) as `self`.
    pub(super) fn empty(&self) -> YCache {
        YCache {
            base: self.base,
            len: self.len,
            held: [0; MAX_NPOOL],
            age: [0; MAX_NPOOL],
            clock: 0,
            pinned: 0,
            reserved: 0,
            keep: 0,
            dirty: 0,
            protect: 0,
            zero: 0,
            mm: [0; MAX_NPOOL],
            mm_dirty: 0,
            se_owed: 0,
            low_blocked: false,
            #[cfg(debug_assertions)]
            handed_out: 0,
            #[cfg(feature = "test-hooks")]
            force_exhaust: false,
        }
    }

    /// Bitmask of active pool slots whose physical register lies in `v18..v23`.
    fn low_mask(&self) -> u16 {
        (0..self.len)
            .filter(|&k| self.pool(k) < 24)
            .fold(0u16, |m, k| m | 1 << k)
    }

    #[cfg(debug_assertions)]
    pub(super) fn is_low_blocked(&self) -> bool {
        self.low_blocked
    }

    fn pin_reg(&mut self, v: V) {
        if let Some(k) = self.pool_index(v) {
            self.pinned |= 1 << k;
        }
    }

    fn unpin(&mut self, v: V) {
        if let Some(k) = self.pool_index(v) {
            self.pinned &= !(1 << k);
        }
    }

    #[cfg(debug_assertions)]
    pub(super) fn mark_handed_out(&mut self, v: V) {
        if let Some(k) = self.pool_index(v) {
            self.handed_out |= 1 << k;
        }
    }

    /// Debug guard: physical vector register mask of slots currently holding a live copy or zero.
    #[cfg(debug_assertions)]
    pub(super) fn live_phys_mask(&self) -> u32 {
        (0..self.len)
            .filter(|&k| self.held[k] != 0 || self.mm[k] != 0 || self.zero & 1 << k != 0)
            .fold(0u32, |m, k| m | 1 << self.pool(k))
    }

    /// Debug guard: physical vector register mask of slots handed out during this instruction.
    #[cfg(debug_assertions)]
    pub(super) fn handed_out_phys_mask(&self) -> u32 {
        (0..self.len)
            .filter(|&k| self.handed_out & 1 << k != 0)
            .fold(0u32, |m, k| m | 1 << self.pool(k))
    }

    pub(super) fn pool(&self, k: usize) -> V {
        debug_assert!(k < self.len);
        self.base + k as V
    }

    pub(super) fn pool_index(&self, v: V) -> Option<usize> {
        (self.base..self.base + self.len as V)
            .contains(&v)
            .then(|| (v - self.base) as usize)
    }

    /// Forget every copy (the registers may be clobbered or the state changed under them).
    pub(super) fn forget(&mut self) {
        // (AVXQ_DEFER's invariants are checked in release builds too: a translator abort,
        // never guest state silently lost)
        assert_eq!(
            self.dirty | self.mm_dirty as u16 | self.se_owed as u16,
            0,
            "YCache: copies forgotten before their stores"
        );
        self.held = [0; MAX_NPOOL];
        self.zero = 0;
        self.mm = [0; MAX_NPOOL];
    }

    /// `Config::mmxv`: forget the MMX copies (the pool registers may be clobbered).
    pub(super) fn drop_mm(&mut self) {
        assert_eq!(
            self.mm_dirty | self.se_owed,
            0,
            "YCache: MMX copies forgotten before their stores"
        );
        self.mm = [0; MAX_NPOOL];
    }

    /// `Config::mmxr`'s state record of the unstored MMX values: the mask and each one's pool
    /// register (18..31).
    pub(super) fn mm_record(&self) -> (u8, [u8; 8]) {
        let mut reg = [0u8; 8];
        for (v, n) in self.mm_unstored() {
            reg[n as usize] = v as u8;
        }
        (self.mm_dirty, reg)
    }

    /// `Config::mmxr`: the pool registers holding unstored MMX values, as a mask by index.
    pub(super) fn mm_dirty_regs(&self) -> u16 {
        (0..self.len)
            .filter(|&k| self.mm[k] & self.mm_dirty != 0)
            .fold(0, |m, k| m | 1 << k)
    }

    /// `Config::mmxwb`: some MMX register's value is only in its copy.
    pub(super) fn has_mm_dirty(&self) -> bool {
        self.mm_dirty != 0 || self.se_owed != 0
    }

    /// `Config::mmxr`: MMn's sign/exponent mark is left to the next flush.
    pub(super) fn owe_se(&mut self, n: u8) {
        self.se_owed |= 1 << (n & 7);
    }

    /// `Config::mmxr`: the registers whose sign/exponent mark is owed (a state record's).
    pub(super) fn se_record(&self) -> u8 {
        self.se_owed
    }

    /// `Config::mmxwb`: MMn's new value (just given to [`YCache::mm_set`]) is unstored.
    pub(super) fn mm_mark_dirty(&mut self, n: u8) {
        self.mm_dirty |= 1 << (n & 7);
    }

    /// `Config::mmxv`: the pool register holding MMn (used by this instruction from here on).
    pub(super) fn mm_holder(&mut self, n: u8) -> Option<V> {
        let k = self.mm[..self.len]
            .iter()
            .position(|m| m & 1 << (n & 7) != 0)?;
        self.touch(k);
        Some(self.pool(k))
    }

    /// `Config::mmxv`: pool register `v` (this instruction's) holds MMn's new value, which no
    /// other register does any more; `share`: in addition to the MMX registers it holds.
    pub(super) fn mm_set(&mut self, v: V, n: u8, share: bool) {
        let k = self.pool_index(v).expect("pool");
        let bit = 1u8 << (n & 7);
        for m in self.mm[..self.len].iter_mut() {
            *m &= !bit;
        }
        // (stored by the caller, or marked unstored again: Tr::mmv_put)
        self.mm_dirty &= !bit;
        if !share {
            debug_assert!(
                self.held[k] == 0 && self.mm[k] == 0,
                "MMXV: a copy overwritten"
            );
            self.mm[k] = 0;
        }
        self.mm[k] |= bit;
        self.touch(k);
    }

    /// `Config::mmxv`: no pool register holds MMn any more (its state was written otherwise).
    pub(super) fn mm_drop(&mut self, n: u8) {
        for m in self.mm[..self.len].iter_mut() {
            *m &= !(1 << (n & 7));
        }
        self.mm_dirty &= !(1 << (n & 7));
    }

    /// `Config::mmxwb`: (pool register, MMX register) of every unstored MMX value.
    fn mm_unstored(&self) -> impl Iterator<Item = (V, u8)> + '_ {
        (0..8u8).filter(|n| self.mm_dirty & 1 << n != 0).map(|n| {
            let k = self.mm[..self.len]
                .iter()
                .position(|m| m & 1 << n != 0)
                .expect("an unstored MMX value has a holder");
            (self.pool(k), n)
        })
    }

    /// `Config::mmxv`: pool register `v` holds MMn and nothing else (a result may replace it).
    pub(super) fn mm_sole(&self, v: V, n: u8) -> bool {
        self.pool_index(v)
            .is_some_and(|k| self.held[k] == 0 && self.mm[k] == 1 << (n & 7))
    }

    /// `Config::ywb`'s state record of the unstored upper halves: bit n of the mask, and the
    /// pool register (18..31) holding YMMn's upper half for each bit set (0 otherwise).
    pub(super) fn record(&self) -> (u16, [u8; 16]) {
        let mut reg = [0u8; 16];
        for (n, r) in reg.iter_mut().enumerate() {
            if self.dirty & 1 << n != 0 {
                *r = self
                    .holder(n as u8)
                    .expect("a dirty upper half has a holder") as u8;
            }
        }
        (self.dirty, reg)
    }

    /// The pool registers holding a copy.
    fn held_regs(&self) -> u16 {
        (0..self.len)
            .filter(|&k| self.held[k] != 0)
            .fold(0, |m, k| m | 1 << k)
    }

    /// The pool registers holding an unstored upper half.
    fn dirty_regs(&self) -> u16 {
        (0..self.len)
            .filter(|&k| self.held[k] & self.dirty != 0)
            .fold(0, |m, k| m | 1 << k)
    }

    /// Some upper half is only in its pool register (AVXQ_DEFER).
    pub(super) fn has_dirty(&self) -> bool {
        self.dirty != 0
    }

    /// The unstored halves were stored by the caller's code.
    fn drop_dirty(&mut self) {
        self.dirty = 0;
    }

    /// The end of an instruction: `Config::ywb`'s protected registers and `Config::vra`'s
    /// low-pool block free again.
    pub(super) fn end(&mut self) {
        self.protect = 0;
        self.low_blocked = false;
        #[cfg(debug_assertions)]
        {
            self.handed_out = 0;
        }
        #[cfg(feature = "test-hooks")]
        {
            self.force_exhaust = false;
        }
    }

    /// A new instruction: its predecessors' scratch registers may be reused.
    pub(super) fn begin(&mut self) {
        self.pinned = 0;
        #[cfg(feature = "test-hooks")]
        if self.force_exhaust {
            self.pinned = (1u16 << self.len) - 1;
        }
        #[cfg(debug_assertions)]
        {
            self.handed_out = 0;
        }
    }

    /// Test hook: mark the current instruction as exhausting the pool (pins every active slot).
    #[cfg(feature = "test-hooks")]
    pub(super) fn force_exhaust_for_test(&mut self) {
        self.force_exhaust = true;
        self.pinned = (1u16 << self.len) - 1;
    }

    /// Test hook: `(held[0], mm[0])` of slot 0 (`pool(0)` = `v18` under VRA).
    #[cfg(feature = "test-hooks")]
    pub(super) fn slot0_contents(&self) -> (u16, u8) {
        (self.held[0], self.mm[0])
    }

    /// Clear all bookkeeping on slot `k` (`held`, `mm`, `dirty`, `mm_dirty`, `se_owed`, `zero`,
    /// `pinned`, `protect`) without emitting any spill code, so slot `k` satisfies every caller's
    /// fresh-slot invariant for the remainder of the current instruction after [`Self::victim`]
    /// returns `None`.
    ///
    /// Sound **only** because the enclosing translation pass is always discarded: [`Tr::yalloc`]
    /// records `pool_exhausted`, and `translate_with` breaks out of the instruction loop, calls
    /// `give_back()`, and retries without placing this pass (enforced by a `debug_assert!` at
    /// placement).
    fn forget_slot_for_doomed_pass(&mut self, k: usize) {
        debug_assert!(k < self.len);
        let bit = 1u16 << k;
        self.dirty &= !self.held[k];
        self.held[k] = 0;
        self.mm_dirty &= !self.mm[k];
        self.se_owed &= !self.mm[k];
        self.mm[k] = 0;
        self.zero &= !bit;
        self.pinned &= !bit;
        self.protect &= !bit;
        #[cfg(debug_assertions)]
        {
            self.handed_out |= bit;
        }
    }

    /// Take [`ACC`] (and [`ACC2`] when `two`) out of the pool (their copies dropped: the state
    /// holds them).
    pub(super) fn reserve_acc(&mut self, two: bool) {
        assert_eq!(self.dirty, 0, "YCache: a run begins with unstored copies");
        for r in [ACC, ACC2].into_iter().take(1 + two as usize) {
            let k = self.pool_index(r).expect("acc in pool");
            self.held[k] = 0;
            self.mm[k] = 0;
            self.zero &= !(1 << k);
            self.reserved |= 1 << k;
        }
    }

    /// Give [`ACC`] (and [`ACC2`] when `two`, as [`Self::reserve_acc`] took it) back to the pool.
    pub(super) fn release_acc(&mut self, two: bool) {
        for r in [ACC, ACC2].into_iter().take(1 + two as usize) {
            let k = self.pool_index(r).expect("acc in pool");
            self.reserved &= !(1 << k);
        }
    }

    /// The pool register holding YMMn's upper half (no LRU update).
    pub(super) fn holder(&self, n: u8) -> Option<V> {
        self.find(n).map(|k| self.pool(k))
    }

    /// (register, the YMM registers whose upper half it holds) of every pool register holding
    /// one.
    pub(super) fn holders(&self) -> impl Iterator<Item = (V, u16)> + '_ {
        self.held[..self.len]
            .iter()
            .enumerate()
            .filter(|(_, h)| **h != 0)
            .map(|(k, h)| (self.pool(k), *h))
    }

    fn find(&self, n: u8) -> Option<usize> {
        let bit = 1u16 << (n & 15);
        self.held[..self.len].iter().position(|h| h & bit != 0)
    }

    fn touch(&mut self, k: usize) {
        self.clock = self.clock.wrapping_add(1);
        self.age[k] = self.clock;
        self.pinned |= 1 << k;
    }

    /// Pool slot indices in allocation preference order: `v24..v31` before `v18..v23` when the
    /// wide pool is active (so <=8-YMM blocks keep `v18..v23` empty), and `0..end` when legacy.
    fn slot_order(&self, end: usize) -> impl Iterator<Item = usize> {
        let hi = (POOL_LEGACY.saturating_sub(self.base) as usize).min(end);
        (hi..end).chain(0..hi)
    }

    /// A pool register for this instruction: an empty one, else the least recently used one
    /// not pinned (its copies are dropped; [`Tr::yalloc`] stores the unstored ones first),
    /// preferring one whose copies are all stored.
    ///
    /// The final fallback (`filter(free)`) intentionally ignores `self.protect` and may pick a
    /// protected dirty slot. That remains fault-exact: [`Tr::yalloc`] unconditionally stores all
    /// dirty YMM halves and dirty MMX values from that slot before reuse and sets `ywb_failed` or
    /// `mmxr_failed`, so `translate_with` discards the block and retries without YWB/MMXR.
    ///
    /// Returns `None` only if every pool slot is pinned, reserved, or low-blocked (unreachable
    /// under the cap/pin bounds); [`Tr::yalloc`] turns `None` into a graceful retry through the
    /// helper path rather than panicking under `panic=abort`.
    #[cfg(test)]
    fn victim(&self) -> Option<usize> {
        self.victim_avoiding(0)
    }

    /// Like `victim`, preferring empty slots outside `hint_mask` (e.g. `Config::vra` `MbKeep`
    /// evictable multiplier halves under `Config::maddubs_keep_wide`) and clean non-keep copies
    /// (at most 1 reload word) before reusing a hint slot (saving 6+ words on the upcoming
    /// `VPMADDUBSW`). Hint slots remain evictable before any dirty slot, so they never cause
    /// dirty spills, YWB retries, or pool exhaustion.
    fn victim_avoiding(&self, hint_mask: u16) -> Option<usize> {
        let blocked = if self.low_blocked { self.low_mask() } else { 0 };
        let pinned = self.pinned | self.reserved | blocked;
        let free = move |k: &usize| pinned & 1 << *k == 0;
        let open = move |k: &usize| (pinned | self.protect) & 1 << *k == 0;
        let clean = |k: &usize| self.held[*k] & self.dirty == 0 && self.mm[*k] & self.mm_dirty == 0;
        self.slot_order(self.len)
            .filter(open)
            .find(|&k| self.held[k] == 0 && self.mm[k] == 0 && hint_mask & 1 << k == 0)
            .or_else(|| {
                self.slot_order(self.len)
                    .filter(open)
                    .filter(|&k| hint_mask & 1 << k == 0 && self.held[k] & self.keep == 0)
                    .filter(clean)
                    .min_by_key(|&k| self.age[k])
            })
            .or_else(|| {
                self.slot_order(self.len)
                    .filter(open)
                    .find(|&k| self.held[k] == 0 && self.mm[k] == 0)
            })
            .or_else(|| {
                self.slot_order(self.len)
                    .filter(open)
                    .filter(|&k| self.held[k] & self.keep == 0)
                    .min_by_key(|&k| self.age[k])
            })
            .or_else(|| {
                self.slot_order(self.len)
                    .filter(open)
                    .min_by_key(|&k| self.age[k])
            })
            .or_else(|| {
                self.slot_order(self.len)
                    .filter(free)
                    .min_by_key(|&k| self.age[k])
            })
    }

    /// No pool register holds YMMn's upper half any more.
    fn drop_hi(&mut self, n: u8) {
        let bit = 1u16 << (n & 15);
        for h in self.held[..self.len].iter_mut() {
            *h &= !bit;
        }
        self.dirty &= !bit;
    }

    /// No pool register holds a copy.
    pub(super) fn is_empty(&self) -> bool {
        self.held[..self.len].iter().all(|&h| h == 0) && self.mm[..self.len].iter().all(|&m| m == 0)
    }

    /// A self-loop's head (`Config::ycache_loop`) from the copies at its back edge (this
    /// cache): the upper halves of `read` (those an iteration loads before it writes them),
    /// one per register (halves equal at the back edge need not be equal at the entry), each
    /// in the register the back edge holds it in, else in a register holding none of them;
    /// never in the top `out` pool registers ([`ACC`], and [`ACC2`] under `Config::nan_acc2`: a
    /// deferred run takes them); nothing pinned or reserved, every register the least recently
    /// used, the copies kept from eviction while others can go.
    pub(super) fn loop_head(&self, read: u16, out: usize, low_ok: bool) -> YCache {
        let mut h = self.empty();
        // When the loop body contains a `clobbers_low_pool` form under `Config::vra`, keep
        // loop-head copies out of `v18..v23` so each iteration does not evict and reload them.
        let start = if low_ok {
            0
        } else {
            24usize.saturating_sub(self.base as usize)
        };
        for k in start..self.len - out {
            let s = self.held[k] & read;
            h.held[k] = s & s.wrapping_neg();
        }
        let mut rest = read & !h.held[..self.len].iter().fold(0, |a, b| a | b);
        for k in self.slot_order(self.len - out) {
            if k < start {
                continue;
            }
            if rest == 0 {
                break;
            }
            if h.held[k] == 0 {
                h.held[k] = rest & rest.wrapping_neg();
                rest &= rest - 1;
            }
        }
        h.keep = read & !rest;
        h
    }

    /// `Config::mmx_loop`: a warm MMX loop head from the copies at its back edge (this cache):
    /// each MMX register's copy in the register the back edge holds it in (registers sharing
    /// equal values here hold only the lowest at the head, where they need not be equal). Clean,
    /// nothing pinned. (A block with a warm head has no deferred run, so no accumulator.)
    pub(super) fn mm_loop_head(&self) -> YCache {
        let mut h = self.empty();
        for k in 0..self.len {
            let m = self.mm[k];
            h.mm[k] = m & m.wrapping_neg();
        }
        h
    }

    /// The registers holding a copy, with the lowest YMM number each holds.
    fn resident(&self) -> impl Iterator<Item = (V, u8)> + '_ {
        self.held[..self.len]
            .iter()
            .enumerate()
            .filter(|(_, h)| **h != 0)
            .map(|(k, h)| (self.pool(k), h.trailing_zeros() as u8))
    }
}

/// Non-VEX instructions whose translation keeps the pool registers and the state's upper
/// halves as they are, unless its code calls out of generated code ([`calls_out`]).
pub(super) fn keeps_ycache(i: &Inst) -> bool {
    !i.lock
        && matches!(
            i.op,
            Op::Mov
                | Op::Movzx
                | Op::Movsx
                | Op::Movsxd
                | Op::Lea
                | Op::Add
                | Op::Or
                | Op::Adc
                | Op::Sbb
                | Op::And
                | Op::Sub
                | Op::Xor
                | Op::Cmp
                | Op::Test
                | Op::Inc
                | Op::Dec
                | Op::Neg
                | Op::Not
                | Op::Imul
                | Op::Shl
                | Op::Shr
                | Op::Sar
                | Op::Nop
                | Op::Fwait
        )
}

/// `Config::ycache_loop`: more integer forms that keep the pool registers and the upper
/// halves (none touches a vector register; a helper or call they need is seen by
/// [`calls_out`]).
pub(super) fn keeps_ycache_more(i: &Inst) -> bool {
    !i.lock
        && matches!(
            i.op,
            Op::Cmov
                | Op::Setcc
                | Op::Push
                | Op::Pop
                | Op::Bt
                | Op::Bswap
                | Op::Cbw
                | Op::Cwd
                | Op::Rol
                | Op::Ror
                | Op::Bsf
                | Op::Bsr
                | Op::Tzcnt
                | Op::Lzcnt
        )
}

/// Does the code from word `w0` on leave generated code with a way back into it (BL, BLR, a
/// return address put in x30), or hold a BL still to be relocated?
pub(super) fn calls_out(code: &[u32], relocs: &[(u32, bool, usize)], w0: usize) -> bool {
    let p0 = (w0 * 4) as u32;
    relocs.iter().any(|&(p, bl, _)| bl && p >= p0)
        || code[w0..].iter().any(|&w| {
            w & 0xfc00_0000 == 0x9400_0000 // BL
                || w & 0xffff_fc1f == 0xd63f_0000 // BLR
                || w & 0x1f00_001f == 0x1000_001e // ADR/ADRP x30
        })
}

pub(super) fn hi_off(n: u8) -> u32 {
    off::YMMH + 16 * (n as u32 & 15)
}

fn plus(m: &Mem, k: i64, size: u8) -> Mem {
    Mem {
        disp: m.disp.wrapping_add(k),
        size,
        ..*m
    }
}

/// Lane operations whose legacy translation computes exactly the VEX lane semantics in
/// generated code (no helper fallback of its own, which would see pool registers).
/// `native_forms`: Config::native_forms (the SSSE3 forms it translates).
fn lane_ok(i: &Inst, native_forms: bool, forms: bool) -> bool {
    let imm = if let Operand::Imm(v) = i.ops[2] {
        v as u8
    } else {
        0
    };
    match i.op {
        Op::Fp(..) => true,
        Op::Pi(p) => matches!(
            p,
            Pi::Add(_)
                | Pi::Sub(_)
                | Pi::AddSat(..)
                | Pi::SubSat(..)
                | Pi::CmpEq(_)
                | Pi::CmpGt(_)
                | Pi::MulLo16
                | Pi::MulUdq
                | Pi::MinU8
                | Pi::MaxU8
                | Pi::MinS16
                | Pi::MaxS16
                | Pi::Avg(_)
                | Pi::UnpackLo(_)
                | Pi::UnpackHi(_)
                | Pi::And
                | Pi::AndN
                | Pi::Or
                | Pi::Xor
                | Pi::PackSs(_)
                | Pi::PackUs16
                | Pi::ShlV(_)
                | Pi::ShrV(_)
                | Pi::SarV(_)
                | Pi::MulHi16(_)
                | Pi::Maddwd
                | Pi::Sadbw
        ),
        Op::P4(p) => !matches!(p, P4::ShlE(_) | P4::ShrE(_) | P4::SarE(_)),
        Op::Insertps | Op::Pinsr(_) | Op::Pinsrw | Op::Pmovx { .. } => i.vex == 1,
        Op::Unpcklps | Op::Unpckhps | Op::Unpcklpd | Op::Unpckhpd => true,
        Op::PshiftImm(..) | Op::Pshuflw | Op::Pshufhw | Op::Pshufd | Op::Shufps | Op::Shufpd => {
            true
        }
        Op::Vx(
            Vx::Pshufb
            | Vx::Palignr
            | Vx::Movsldup
            | Vx::Movshdup
            | Vx::Psignb
            | Vx::Psignw
            | Vx::Psignd
            | Vx::Pmaddubsw,
        ) => true,
        // VAES* (VEX.128 and the VEX.256 extension's lanes): AESE/AESD, when the host has them
        Op::Vx(Vx::Aesenc | Vx::Aesenclast | Vx::Aesdec | Vx::Aesdeclast) => crate::jit::has_aes(),
        // VPCLMULQDQ (VEX.128 and the VEX.256 extension's lanes): PMULL, when the host has it
        Op::Vx(Vx::Pclmulqdq) => crate::jit::has_pmull(),
        Op::Vx(Vx::Aesimc | Vx::Aeskeygenassist) => i.vex == 1 && crate::jit::has_aes(),
        Op::Vx(Vx::Movddup) => i.vex == 1,
        // VPHMINPOSUW (Config::avxq's AVXQ_FORMS; x264: 0.47 M in a 25 s window)
        Op::Phminposuw => i.vex == 1 && forms,
        Op::Vx(
            Vx::Phaddw
            | Vx::Phaddd
            | Vx::Phaddsw
            | Vx::Phsubw
            | Vx::Phsubd
            | Vx::Phsubsw
            | Vx::Pabsb
            | Vx::Pabsw
            | Vx::Pabsd
            | Vx::Pmulhrsw,
        ) => native_forms,
        Op::Cmpf(FpTy::Ss | FpTy::Sd) => imm < 8,
        Op::Cmpf(_) => imm < 8 && !matches!(imm & 7, 3 | 7),
        Op::Cvtdq2ps | Op::Cvtss2sd | Op::Cvtsd2ss | Op::Movhlps | Op::Movlhps => true,
        // VCVTTPS2DQ (the truncating form has no helper tail; VCVTPS2DQ re-runs a directed
        // MXCSR.RC in the helper: 1.1 G of VCVTTPS2DQ xmm in a renderer's profile window, 10.37)
        Op::Cvtps2dq(true) => true,
        // (imm8 bit 2, MXCSR's RC: a directed one takes the helper with the legacy
        // instruction's operands: the VEX forms only without it)
        Op::Round(_) => imm & 4 == 0,
        Op::Movss | Op::Movsd => matches!((i.ops[0], i.ops[1]), (Operand::Xmm(_), Operand::Xmm(_))),
        Op::MovLo | Op::MovHi => matches!((i.ops[0], i.ops[1]), (Operand::Xmm(_), Operand::Mem(_))),
        Op::Cvtsi2f(_) => matches!(i.ops[0], Operand::Xmm(_)),
        _ => false,
    }
}

/// Lane operations that can raise an SSE float exception (`lane_ok`'s float forms).
fn raises(op: Op) -> bool {
    matches!(
        op,
        Op::Fp(..)
            | Op::Cmpf(_)
            | Op::Cvtdq2ps
            | Op::Cvtss2sd
            | Op::Cvtsd2ss
            | Op::Cvtps2dq(_)
            | Op::Round(_)
            | Op::Cvtsi2f(_)
    )
}

/// How [`Tr::lanes3`] computes one 128-bit lane of a form (`Config::avxq`): `d = f(a, b)` with
/// `a` vvvv's lane (a shift's source) and `b` the second source's.
#[derive(Clone, Copy)]
enum L3 {
    /// A three-operand NEON op on lanes of `sz` (0 B, 1 H, 2 S, 3 D).
    Vvv(fn(&mut Asm, u32, V, V, V), u32),
    /// A three-operand logic op.
    Logic(fn(&mut Asm, V, V, V)),
    /// PANDN: `b & !a`.
    AndN,
    /// PABSB/W/D on lanes of `sz`: `|b|`.
    Abs(u32),
    /// A shift of `a` by an immediate: `Op::PshiftImm`'s kind and lane bytes, the count.
    Shift(u8, u8, u32),
    /// PMULHRSW: SMULL/SMULL2, RSHRN/RSHRN2 #15.
    Mulhrs,
    /// PMULHW (true) / PMULHUW: the 32-bit products' high halves (UZP2).
    MulHi(bool),
    /// PMADDWD: the signed products' pairwise sums (ADDP).
    Maddwd,
    /// PSADBW: UABD and three widening pairwise adds.
    Sad,
    /// PMADDUBSW by even and odd bytes (the even-byte mask in v18).
    Maddubs,
    /// BLENDPS/PD, PBLENDW, PBLENDD by the immediate: a byte mask (MOVI) and BSL/BIT/BIF; the
    /// element bytes and the immediate.
    Blend(u8, u32),
    /// PALIGNR by the immediate.
    Alignr(u32),
    /// PACKSSWB/DW (`unsigned == false`) and PACKUSWB/DW (`unsigned == true`), narrowing into
    /// elements of `sz` (0 B, 1 H).
    Pack(u32, bool),
    /// PSHUFB: byte shuffle with bit-7 zeroing (0x8f mask hoisted in v19 by [`Tr::lanes3`], or
    /// loaded into `VT` under `Config::vra`).
    Pshufb,
    /// PSIGNB/W/D on lanes of `sz` (0 B, 1 H, 2 S).
    Psign(u32),
    /// PHADDW/D (`kind == 0`), PHADDSW (`1`), PHSUBW/D (`2`), PHSUBSW (`3`) on lanes of `sz`.
    Phadd(u32, u8),
}

/// The [`L3`] of VEX form `i` under `Config::avxq` `avxq` (AVXQ_LANES: the plain lane
/// operations; AVXQ_FORMS: PMADDUBSW and the blends by immediate), None when [`Tr::lanes3`]
/// does not translate it. Its operands are those of every decoded form of the op (asserted).
fn l3(i: &Inst, avxq: u8) -> Option<L3> {
    let lanes = avxq & AVXQ_LANES != 0;
    let forms = avxq & AVXQ_FORMS != 0;
    if i.vex == 0 {
        return None;
    }
    let sz = |w: u8| w.trailing_zeros();
    let imm = match i.ops[2] {
        Operand::Imm(v) => Some(v as u32 & 0xff),
        _ => None,
    };
    Some(match i.op {
        Op::Pi(p) if lanes => match p {
            Pi::Add(w) => L3::Vvv(Asm::vadd, sz(w)),
            Pi::Sub(w) => L3::Vvv(Asm::vsub, sz(w)),
            Pi::AddSat(w, true) => L3::Vvv(Asm::sqadd, sz(w)),
            Pi::AddSat(w, false) => L3::Vvv(Asm::uqadd, sz(w)),
            Pi::SubSat(w, true) => L3::Vvv(Asm::sqsub, sz(w)),
            Pi::SubSat(w, false) => L3::Vvv(Asm::uqsub, sz(w)),
            Pi::CmpEq(w) => L3::Vvv(Asm::cmeq, sz(w)),
            Pi::CmpGt(w) => L3::Vvv(Asm::cmgt, sz(w)),
            Pi::MulLo16 => L3::Vvv(Asm::vmul, 1),
            Pi::MinU8 => L3::Vvv(Asm::umin, 0),
            Pi::MaxU8 => L3::Vvv(Asm::umax, 0),
            Pi::MinS16 => L3::Vvv(Asm::smin, 1),
            Pi::MaxS16 => L3::Vvv(Asm::smax, 1),
            Pi::Avg(w) => L3::Vvv(Asm::urhadd, sz(w)),
            Pi::UnpackLo(w) => L3::Vvv(Asm::zip1, sz(w)),
            Pi::UnpackHi(w) => L3::Vvv(Asm::zip2, sz(w)),
            Pi::And => L3::Logic(Asm::vand),
            Pi::Or => L3::Logic(Asm::vorr),
            Pi::Xor => L3::Logic(Asm::veor),
            Pi::AndN => L3::AndN,
            Pi::MulHi16(signed) => L3::MulHi(signed),
            Pi::Maddwd => L3::Maddwd,
            Pi::Sadbw => L3::Sad,
            _ => return None,
        },
        Op::P4(p) if lanes => match p {
            P4::MinS(w) => L3::Vvv(Asm::smin, sz(w)),
            P4::MaxS(w) => L3::Vvv(Asm::smax, sz(w)),
            P4::MinU(w) => L3::Vvv(Asm::umin, sz(w)),
            P4::MaxU(w) => L3::Vvv(Asm::umax, sz(w)),
            P4::MulLo32 => L3::Vvv(Asm::vmul, 2),
            P4::CmpEq64 => L3::Vvv(Asm::cmeq, 3),
            P4::CmpGt64 => L3::Vvv(Asm::cmgt, 3),
            _ => return None,
        },
        Op::Vx(Vx::Pabsb) if lanes => L3::Abs(0),
        Op::Vx(Vx::Pabsw) if lanes => L3::Abs(1),
        Op::Vx(Vx::Pabsd) if lanes => L3::Abs(2),
        Op::Vx(Vx::Pmulhrsw) if lanes => L3::Mulhrs,
        Op::Vx(Vx::Palignr) if lanes => L3::Alignr(imm?),
        Op::PshiftImm(kind, w) if lanes => {
            let Operand::Imm(n) = i.ops[1] else {
                return None;
            };
            L3::Shift(kind, w, n as u32 & 0xff)
        }
        Op::Vx(Vx::Pmaddubsw) if forms => L3::Maddubs,
        Op::Blend(e) if forms => L3::Blend(e, imm?),
        _ => return None,
    })
}

/// [`l3`] plus OPT-X64 Item 3(c) (`Config::avx2_fast`: Pack, Pshufb, Psign, Phadd/Phsub) and
/// `Config::vra` (`PackSs`/`PackUs16`, `Pshufb`, and `Phadd`/`Phsub` when `native_forms`).
fn l3_with(i: &Inst, avxq: u8, vra: bool, native_forms: bool, avx2_fast: bool) -> Option<L3> {
    if let Some(k) = l3(i, avxq) {
        return Some(k);
    }
    if (!avx2_fast && !vra) || avxq & AVXQ_LANES == 0 || i.vex == 0 {
        return None;
    }
    Some(match i.op {
        Op::Pi(Pi::PackSs(w)) => L3::Pack(if w == 4 { 1 } else { 0 }, false),
        Op::Pi(Pi::PackUs16) => L3::Pack(0, true),
        Op::P4(P4::PackUs32) if avx2_fast => L3::Pack(1, true),
        Op::Vx(Vx::Pshufb) => L3::Pshufb,
        Op::Vx(Vx::Psignb) if avx2_fast => L3::Psign(0),
        Op::Vx(Vx::Psignw) if avx2_fast => L3::Psign(1),
        Op::Vx(Vx::Psignd) if avx2_fast => L3::Psign(2),
        Op::Vx(Vx::Phaddw) if avx2_fast || native_forms => L3::Phadd(1, 0),
        Op::Vx(Vx::Phaddd) if avx2_fast || native_forms => L3::Phadd(2, 0),
        Op::Vx(Vx::Phaddsw) if avx2_fast || native_forms => L3::Phadd(1, 1),
        Op::Vx(Vx::Phsubw) if avx2_fast || native_forms => L3::Phadd(1, 2),
        Op::Vx(Vx::Phsubd) if avx2_fast || native_forms => L3::Phadd(2, 2),
        Op::Vx(Vx::Phsubsw) if avx2_fast || native_forms => L3::Phadd(1, 3),
        _ => return None,
    })
}

/// `Config::maddubs_keep_wide` (OPT-X64 Item 3a): sound allowlist of instructions whose native
/// translation (when it does not call out) preserves the kept `VPMADDUBSW` scratch registers
/// (`v17`, `v18`, `v20`, `v22`, `v23`, or dynamic `MbRegs` under `Config::vra` unless evicted by
/// `yalloc`) and does not overwrite guest multiplier `YMM[b]`.
pub(super) fn mb_preserves(
    i: &Inst,
    b: u8,
    avxq: u8,
    vra: bool,
    native_forms: bool,
    avx2_fast: bool,
) -> bool {
    if i.lock {
        return false;
    }
    if i.vex == 0 {
        return keeps_ycache(i);
    }
    if matches!(i.ops[0], Operand::Xmm(dn) if dn == b) {
        return false;
    }
    let zero_idiom = matches!(
        i.op,
        Op::Pi(Pi::Xor | Pi::AndN | Pi::Sub(_) | Pi::SubSat(..) | Pi::CmpGt(_))
    ) && i.ops[1] == Operand::Xmm(i.vreg);
    zero_idiom
        || matches!(
            i.op,
            Op::MovX { .. }
                | Op::Vx(Vx::Lddqu)
                | Op::Vbcast(_)
                | Op::Vins128
                | Op::Vext128
                | Op::Vperm2
                | Op::Vperm(8)
                | Op::Blendv(_)
        )
        || l3_with(i, avxq, vra, native_forms, avx2_fast)
            .is_some_and(|k| !matches!(k, L3::Maddubs | L3::Blend(..)))
}

/// `Config::avxq`'s AVXQ_DEFER: may upper halves stay unstored across `i` (its code can
/// neither fault, nor call out of generated code, nor leave it, nor read the state's upper
/// halves)? Register-only VEX forms [`Tr::lanes3`] translates, register moves and zero idioms;
/// LEA, NOP and register/immediate MOVs.
pub(super) fn keeps_dirty(i: &Inst, cfg: &Config) -> bool {
    keeps_dirty_with(i, cfg.avxq, cfg.vra, cfg.native_forms, cfg.avx2_fast)
}

fn keeps_dirty_with(i: &Inst, avxq: u8, vra: bool, native_forms: bool, avx2_fast: bool) -> bool {
    if avxq & AVXQ_DEFER == 0 || i.lock {
        return false;
    }
    if i.vex == 0 {
        return match i.op {
            Op::Lea | Op::Nop => true,
            Op::Mov | Op::Movzx | Op::Movsx | Op::Movsxd => i
                .ops
                .iter()
                .all(|o| matches!(o, Operand::Gpr { .. } | Operand::Imm(_) | Operand::None)),
            _ => false,
        };
    }
    if i.ops.iter().any(|o| matches!(o, Operand::Mem(_))) {
        return false;
    }
    let zero_idiom = matches!(
        i.op,
        Op::Pi(Pi::Xor | Pi::AndN | Pi::Sub(_) | Pi::SubSat(..) | Pi::CmpGt(_))
    ) && i.ops[1] == Operand::Xmm(i.vreg);
    zero_idiom
        || l3_with(i, avxq, vra, native_forms, avx2_fast).is_some()
        || matches!(
            (i.op, i.ops[0], i.ops[1]),
            (Op::MovX { .. }, Operand::Xmm(_), Operand::Xmm(_))
        )
}

/// `Config::ywb`: may upper halves stay unstored across `i`? Every VEX form but
/// (V)LDMXCSR/STMXCSR (which call the FPCR stub): its translation keeps the pool, and a fault in
/// it finds the unstored halves through its state record (a helper fallback stores them
/// first, [`Tr::helper_inst`]); and the integer forms that keep the pool ([`keeps_ycache`],
/// with `ycache_loop` [`keeps_ycache_more`]). [`Tr::one`] gives up the block's YWB
/// translation if one of them calls out with halves unstored.
pub(super) fn ywb_keeps(i: &Inst, ycache_loop: bool) -> bool {
    if i.lock {
        return false;
    }
    if i.vex != 0 {
        return !matches!(i.op, Op::Ldmxcsr | Op::Stmxcsr);
    }
    // (ADC/SBB/INC/DEC may call the flags helper on one path of their CF computation, whose
    // store of the halves the others would miss)
    !matches!(i.op, Op::Adc | Op::Sbb | Op::Inc | Op::Dec)
        && (keeps_ycache(i) || ycache_loop && keeps_ycache_more(i))
}

/// `Config::ywb`: can `i`'s code raise (fault, trap or call out)? Everything but the forms
/// [`keeps_dirty`] names under AVXQ_DEFER (and `Op::Vzero` under `Config::vra`).
pub(super) fn ywb_raises(i: &Inst, cfg: &Config) -> bool {
    if cfg.vra && matches!(i.op, Op::Vzero(_)) {
        return false;
    }
    !keeps_dirty_with(
        i,
        cfg.avxq | AVXQ_DEFER,
        cfg.vra,
        cfg.native_forms,
        cfg.avx2_fast,
    )
}

/// `Config::vra`: whether translating VEX instruction `i` may clobber `v18..v23` directly
/// (legacy `sse()`, `lanes()`, `ptest_flags`, `pcmpistri`, `cvt_ps2dq`, `dp`, or `de_check`).
/// Independent of `Tr::defer`, so pass 1 and pass 2 of deferred NaN runs agree.
pub(super) fn clobbers_low_pool(i: &Inst, cfg: &Config) -> bool {
    if i.vex == 0 {
        return false;
    }
    let [d, s, third] = i.ops;
    let w256 = i.vex == 2;
    let imm = if let Operand::Imm(v) = third {
        v as u32
    } else {
        0
    };
    if matches!(
        (i.op, d, s),
        (
            Op::Pi(Pi::Xor | Pi::AndN | Pi::Sub(_) | Pi::SubSat(..) | Pi::CmpGt(_)),
            Operand::Xmm(_),
            Operand::Xmm(sn),
        ) if sn == i.vreg
    ) {
        return false;
    }
    if l3_with(i, cfg.avxq, cfg.vra, cfg.native_forms, cfg.avx2_fast).is_some() {
        return false;
    }
    if !w256
        && matches!(
            (i.op, d, s),
            (
                Op::Movss | Op::Movsd | Op::MovqX | Op::MovdQ | Op::MovLo | Op::MovHi,
                Operand::Mem(_) | Operand::Gpr { .. },
                _,
            ) | (
                Op::Pextrw | Op::Cvtf2si(..) | Op::Extractps | Op::Pextr(_),
                ..
            ) | (Op::Movmsk(_) | Op::Pmovmskb, _, _)
        )
    {
        return true;
    }
    if matches!(i.op, Op::Comi(..)) {
        return true;
    }
    if matches!((i.op, d), (Op::Cvtdq2pd, Operand::Xmm(_))) {
        return !w256;
    }
    if matches!(
        (i.op, d, s),
        (Op::MovqX, Operand::Xmm(_), _)
            | (
                Op::Movss | Op::Movsd | Op::MovdQ,
                Operand::Xmm(_),
                Operand::Mem(_) | Operand::Gpr { .. },
            )
    ) {
        return true;
    }
    if matches!(
        (i.op, d, third),
        (Op::Vpermil(4), Operand::Xmm(_), Operand::Imm(_))
    ) {
        return true;
    }
    if matches!((i.op, d), (Op::Ptest(_), Operand::Xmm(_))) {
        return true;
    }
    if !w256 && matches!((i.op, d), (Op::Pcmpstr(2), Operand::Xmm(_))) {
        return true;
    }
    if cfg.native_forms && matches!((i.op, d), (Op::Cvtps2dq(false), Operand::Xmm(_))) {
        return true;
    }
    if cfg.native_forms && !cfg.exact_de && matches!((i.op, d), (Op::Dp(_), Operand::Xmm(_))) {
        return true;
    }
    if cfg.exact_de
        && (matches!(
            (i.op, d),
            (
                Op::Cvtps2pd
                    | Op::Vx(Vx::AddsubPs | Vx::AddsubPd | Vx::HaddPs | Vx::HaddPd)
                    | Op::Cvtpd2ps
                    | Op::Fp(
                        FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div,
                        FpTy::Ps | FpTy::Pd
                    )
                    | Op::Fma(..),
                Operand::Xmm(_),
            )
        ) || (matches!(
            (i.op, d, s),
            (
                Op::Cvtps2ph,
                Operand::Xmm(_) | Operand::Mem(_),
                Operand::Xmm(_),
            )
        ) && (imm & 4 != 0 || imm & 3 == 0)))
    {
        return true;
    }
    let inline_safe = matches!(
        (i.op, d, s),
        (
            Op::MovX { .. } | Op::Vx(Vx::Lddqu),
            Operand::Xmm(_),
            Operand::Mem(_),
        ) | (Op::MovX { .. }, Operand::Mem(_), Operand::Xmm(_))
            | (Op::MovX { .. }, Operand::Xmm(_), Operand::Xmm(_))
            | (Op::Vzero(_), ..)
            | (
                Op::Movmsk(_) | Op::Pmovmskb,
                Operand::Gpr { .. },
                Operand::Xmm(_),
            )
            | (Op::Vbcast(_), Operand::Xmm(_), _)
            | (Op::Vins128, Operand::Xmm(_), _)
            | (Op::Vext128, _, Operand::Xmm(_))
            | (Op::Vperm2, Operand::Xmm(_), _)
            | (Op::Vpermil(8), Operand::Xmm(_), _)
            | (Op::Blendv(_) | Op::Blend(_), Operand::Xmm(_), _)
            | (Op::Cvtpd2dq(_), Operand::Xmm(_), _)
            | (Op::Cvtps2pd, Operand::Xmm(_), _)
            | (
                Op::Vx(Vx::AddsubPs | Vx::AddsubPd | Vx::HaddPs | Vx::HaddPd),
                Operand::Xmm(_),
                _,
            )
            | (
                Op::Bzhi | Op::Andn | Op::Mulx | Op::Rorx | Op::Shx(_),
                Operand::Gpr { .. },
                _,
            )
            | (Op::Cvtpd2ps | Op::Cvtph2ps, Operand::Xmm(_), _)
            | (
                Op::P4(P4::ShlE(_) | P4::ShrE(_) | P4::SarE(_)),
                Operand::Xmm(_),
                _,
            )
            | (Op::Fma(..), Operand::Xmm(_), _)
            | (
                Op::Fp(
                    FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div,
                    FpTy::Ps | FpTy::Pd
                ),
                Operand::Xmm(_),
                _,
            )
    ) || (w256
        && matches!(
            (i.op, d),
            (
                Op::Vperm(8) | Op::Vperm(4) | Op::Pmovx { .. },
                Operand::Xmm(_),
            )
        ))
        || (matches!(
            (i.op, d, s),
            (
                Op::Cvtps2ph,
                Operand::Xmm(_) | Operand::Mem(_),
                Operand::Xmm(_),
            )
        ) && (imm & 4 != 0 || imm & 3 == 0));
    if inline_safe {
        return false;
    }
    lane_ok(i, cfg.native_forms, cfg.avxq & AVXQ_FORMS != 0) && matches!(d, Operand::Xmm(_))
}

/// `Config::ywb`: at most this many pool registers hold unstored halves across a VEX form
/// that can raise (the others are stored first), so that the form finds enough unprotected
/// registers for its own sources, scratch and result.
const YWB_PROTECT_MAX: u32 = 4;
const YWB_PROTECT_MAX_VRA: u32 = 9;

/// Unary lane operations: the destination's old value (vvvv) is not an operand.
fn unary(op: Op) -> bool {
    matches!(
        op,
        Op::Fp(FpOp::Sqrt | FpOp::Rcp | FpOp::Rsqrt, FpTy::Ps | FpTy::Pd)
            | Op::Pshufd
            | Op::Pshuflw
            | Op::Pshufhw
            | Op::Vx(Vx::Movsldup | Vx::Movshdup | Vx::Movddup | Vx::Aesimc | Vx::Aeskeygenassist)
            | Op::Vx(Vx::Pabsb | Vx::Pabsw | Vx::Pabsd)
            | Op::Cvtdq2ps
            | Op::Cvtps2dq(_)
            | Op::Pmovx { .. }
            | Op::Round(FpTy::Ps | FpTy::Pd)
            | Op::Phminposuw
    )
}

/// The legacy form of `i` with other operands.
fn legacy(i: &Inst, ops: [Operand; 3]) -> Inst {
    let mut l = *i;
    l.vex = 0;
    l.vreg = 0;
    l.ops = ops;
    if l.size == 32 {
        l.size = 16;
    }
    l
}

impl Tr<'_> {
    /// A self-loop's preamble (`Config::ycache_loop`): load the upper halves `head` holds
    /// from the state into their pool registers; the cache is then `head`.
    pub(super) fn ycache_preamble(&mut self, head: YCache) {
        debug_assert!(head.held[..head.len].iter().all(|h| h.count_ones() <= 1));
        if self.cfg.vra {
            let mut mask = 0u16;
            let mut reg = [0u8; 16];
            for (v, n) in head.resident() {
                mask |= 1 << n;
                reg[n as usize] = v as u8;
            }
            self.yload_ymmh_pairs(mask, &reg);
        } else {
            for (v, n) in head.resident() {
                self.a.vldr(16, v, ST, hi_off(n));
            }
        }
        self.yc = head;
    }

    /// `Config::mmx_loop`: a warm MMX loop head's back edge (every copy clean): each MMX copy
    /// the head assumes ([`YCache::mm_loop_head`]) put in its register, moved from the register
    /// holding it here (a cycle of moves goes through VT) or else loaded from `exact_m`.
    pub(super) fn mm_reconcile(&mut self, head: &YCache) {
        debug_assert!(!self.yc.has_dirty() && !self.yc.has_mm_dirty());
        let cur = self.yc;
        debug_assert_eq!((cur.base, cur.len), (head.base, head.len));
        let mut moves: Vec<(V, V)> = Vec::new();
        let mut loads: Vec<(V, u8)> = Vec::new();
        for (k, &m) in head.mm[..head.len].iter().enumerate() {
            if m == 0 || cur.mm[k] & m == m {
                continue;
            }
            match cur.mm[..cur.len].iter().position(|&c| c & m == m) {
                Some(j) => moves.push((head.pool(k), cur.pool(j))),
                None => loads.push((head.pool(k), m.trailing_zeros() as u8)),
            }
        }
        while !moves.is_empty() {
            let free = (0..moves.len()).find(|&i| moves.iter().all(|&(_, s)| s != moves[i].0));
            match free {
                Some(i) => {
                    let (d, s) = moves.remove(i);
                    self.a.vmov(d, s);
                }
                None => {
                    let d = moves[0].0;
                    self.a.vmov(VT, d);
                    for m in moves.iter_mut().filter(|m| m.1 == d) {
                        m.1 = VT;
                    }
                }
            }
        }
        for (v, n) in loads {
            self.a.vldr(8, v, ST, super::mmx::mm_off(n));
        }
        self.yc = *head;
    }

    /// A self-loop's back edge (`Config::ycache_loop`): every copy the loop head assumes (one
    /// per register, [`YCache::loop_head`]) put in its register, moved from the register
    /// holding it here (a cycle of moves goes through VT) or else loaded from the state.
    pub(super) fn ycache_reconcile(&mut self, head: &YCache) {
        let cur = self.yc;
        debug_assert_eq!((cur.base, cur.len), (head.base, head.len));
        let mut moves: Vec<(V, V)> = Vec::new();
        let mut loads: Vec<(V, u8)> = Vec::new();
        for (k, &s) in head.held[..head.len].iter().enumerate() {
            if s == 0 || cur.held[k] & s == s {
                continue;
            }
            match cur.held[..cur.len].iter().position(|&c| c & s == s) {
                Some(j) => moves.push((head.pool(k), cur.pool(j))),
                None => loads.push((head.pool(k), s.trailing_zeros() as u8)),
            }
        }
        while !moves.is_empty() {
            let free = (0..moves.len()).find(|&i| moves.iter().all(|&(_, s)| s != moves[i].0));
            match free {
                Some(i) => {
                    let (d, s) = moves.remove(i);
                    self.a.vmov(d, s);
                }
                None => {
                    let d = moves[0].0;
                    self.a.vmov(VT, d);
                    for m in moves.iter_mut().filter(|m| m.1 == d) {
                        m.1 = VT;
                    }
                }
            }
        }
        if self.cfg.vra {
            let mut mask = 0u16;
            let mut reg = [0u8; 16];
            for (v, n) in loads {
                mask |= 1 << n;
                reg[n as usize] = v as u8;
            }
            self.yload_ymmh_pairs(mask, &reg);
        } else {
            for (v, n) in loads {
                self.a.vldr(16, v, ST, hi_off(n));
            }
        }
        self.yc = *head;
    }

    /// [`YCache::victim`], taken for this instruction: the upper halves only it holds are
    /// stored first (AVXQ_DEFER).
    fn yalloc(&mut self) -> usize {
        let hint_mask = if self.cfg.vra {
            self.mbk.map_or(0, |m| m.slot_mask(&self.yc))
        } else {
            0
        };
        let Some(k) = self.yc.victim_avoiding(hint_mask) else {
            // Unreachable under the cap/pin bounds; avoid panicking under panic=abort by
            // recording this instruction for the helper path and clearing slot 0's bookkeeping
            // (no code emitted) so callers see a freshly freed slot until `translate_with`
            // discards this pass and retries cleanly.
            let cur = self.bounds.last().map_or(self.start, |b| b.1);
            self.pool_exhausted.get_or_insert(cur);
            let v = self.yc.pool(0);
            if self.mbk.is_some_and(|m| m.uses(v)) {
                self.mbk = None;
            }
            self.yc.forget_slot_for_doomed_pass(0);
            return 0;
        };
        if self.yc.protect & 1 << k != 0 {
            // (Config::ywb: the state record names this register; the block goes again without;
            // Config::mmxr: the same for an unstored MMX value's)
            if self.cfg.mmxr && self.yc.mm[k] & self.yc.mm_dirty != 0 {
                self.mmxr_failed = true;
            } else {
                self.ywb_failed = true;
            }
            self.yc.protect &= !(1 << k);
        }
        self.yc.zero &= !(1 << k);
        let v = self.yc.pool(k);
        if self.cfg.vra && self.mbk.is_some_and(|m| m.uses(v)) {
            self.mbk = None;
        }
        let spill = self.yc.held[k] & self.yc.dirty;
        if self.cfg.vra {
            if spill != 0 {
                self.ystore(spill, &[v as u8; 16]);
                if counted() {
                    VRA_SPILLS.fetch_add(
                        spill.count_ones() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
        } else {
            for n in (0..16u8).filter(|n| spill & 1 << n != 0) {
                self.a.vstr(16, v, ST, hi_off(n));
            }
        }
        self.yc.dirty &= !spill;
        // (Config::mmxwb: and the MMX values only it holds)
        let mspill = self.yc.mm[k] & self.yc.mm_dirty;
        for n in (0..8u8).filter(|n| mspill & 1 << n != 0) {
            self.a.vstr(8, v, ST, super::mmx::mm_off(n));
        }
        if self.cfg.vra && mspill != 0 && counted() {
            VRA_SPILLS.fetch_add(
                mspill.count_ones() as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        self.yc.mm_dirty &= !mspill;
        self.yc.held[k] = 0;
        self.yc.mm[k] = 0;
        self.yc.touch(k);
        #[cfg(debug_assertions)]
        {
            self.yc.handed_out |= 1 << k;
        }
        k
    }

    /// `Config::vra`: evict any YMM/MMX/zero copies held in `v18..v23` ∩ active pool before an
    /// instruction that clobbers `v18..v23` directly, and block `v18..v23` from allocation for
    /// this instruction (`YCache::low_blocked`, cleared in `YCache::end`). Independent of
    /// `cfg.ywb` and `has_dirty`.
    pub(super) fn vra_low_evict(&mut self, i: &Inst) {
        if !self.cfg.vra || !clobbers_low_pool(i, &self.cfg) {
            return;
        }
        let mut low_dirty = 0u16;
        let mut reg = [0u8; 16];
        let mut low_mm_dirty = 0u8;
        let mut mreg = [0u8; 8];
        let mut had_any = false;
        for k in 0..self.yc.len {
            let v = self.yc.pool(k);
            if v >= 24 {
                continue;
            }
            if self.yc.held[k] != 0 || self.yc.mm[k] != 0 || self.yc.zero & 1 << k != 0 {
                had_any = true;
            }
            let d = self.yc.held[k] & self.yc.dirty;
            if d != 0 {
                for (n, r) in reg.iter_mut().enumerate() {
                    if d & 1 << n != 0 {
                        *r = v as u8;
                    }
                }
                low_dirty |= d;
            }
            let md = self.yc.mm[k] & self.yc.mm_dirty;
            if md != 0 {
                for (n, r) in mreg.iter_mut().enumerate() {
                    if md & 1 << n != 0 {
                        *r = v as u8;
                    }
                }
                low_mm_dirty |= md;
            }
        }
        if low_dirty != 0 {
            self.ystore(low_dirty, &reg);
            self.yc.dirty &= !low_dirty;
            self.ymark();
        }
        if low_mm_dirty != 0 {
            for (n, &r) in mreg.iter().enumerate() {
                if low_mm_dirty & 1 << n != 0 {
                    self.a.vstr(8, r as V, ST, super::mmx::mm_off(n as u8));
                    if counted() {
                        super::mmx::MMXWB_STORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
            self.yc.mm_dirty &= !low_mm_dirty;
            let owed = self.yc.se_owed & low_mm_dirty;
            if owed != 0 {
                self.a.mov_imm(true, X17, u64::MAX);
                for n in 0..8u8 {
                    if owed & 1 << n != 0 {
                        self.a.str_uoff(2, X17, ST, super::mmx::se_off(n));
                    }
                }
                self.yc.se_owed &= !owed;
            }
        }
        for k in 0..self.yc.len {
            if self.yc.pool(k) < 24 {
                self.yc.held[k] = 0;
                self.yc.mm[k] = 0;
                self.yc.zero &= !(1 << k);
            }
        }
        if self.mbk.is_some_and(|m| m.uses_low()) {
            self.mbk = None;
        }
        if had_any && counted() {
            VRA_LOW_EVICTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.yc.low_blocked = true;
    }

    /// `Config::vra`: load YMM upper halves in `mask` into the pool registers `reg` names,
    /// pairing adjacent `(n, n + 1)` with `LDP Q` when `reg[n] != reg[n + 1]`.
    fn yload_ymmh_pairs(&mut self, mask: u16, reg: &[u8; 16]) {
        const _: () = assert!(off::YMMH.is_multiple_of(16) && off::YMMH + 16 * 14 <= 1008);
        let mut n = 0u8;
        while n < 16 {
            if mask & 1 << n == 0 {
                n += 1;
                continue;
            }
            let v0 = reg[n as usize] as V;
            if n < 15 && mask & 1 << (n + 1) != 0 {
                let v1 = reg[n as usize + 1] as V;
                if v0 != v1 {
                    self.a.ldp_q(v0, v1, ST, hi_off(n) as i32);
                    n += 2;
                    continue;
                }
            }
            self.a.vldr(16, v0, ST, hi_off(n));
            n += 1;
        }
    }

    /// Count greedy non-overlapping adjacent MMX pairs in `mask` (requiring distinct target
    /// registers when `distinct`, for ARMv8 `LDP D`).
    fn mmx_pair_count(mask: u8, reg: &[u8; 8], distinct: bool) -> usize {
        let mut pairs = 0;
        let mut n = 0u8;
        while n < 7 {
            if mask & 1 << n != 0
                && mask & 1 << (n + 1) != 0
                && (!distinct || reg[n as usize] != reg[n as usize + 1])
            {
                pairs += 1;
                n += 2;
            } else {
                n += 1;
            }
        }
        pairs
    }

    /// `Config::mmxr`: put the copies `yc` names in their pool registers from the state
    /// (after a helper, which stored every value and clobbered the pool).
    pub(super) fn pool_reload(&mut self, yc: &YCache) {
        if self.cfg.vra {
            let mut ymask = 0u16;
            let mut yreg = [0u8; 16];
            let mut mmask = 0u8;
            let mut mreg = [0u8; 8];
            let mut zmask = 0u16;
            for k in 0..yc.len {
                if yc.held[k] != 0 {
                    let n = yc.held[k].trailing_zeros() as u8;
                    ymask |= 1 << n;
                    yreg[n as usize] = yc.pool(k) as u8;
                } else if yc.mm[k] != 0 {
                    let n = yc.mm[k].trailing_zeros() as u8;
                    mmask |= 1 << n;
                    mreg[n as usize] = yc.pool(k) as u8;
                } else if yc.zero & 1 << k != 0 {
                    zmask |= 1 << k;
                }
            }
            self.yload_ymmh_pairs(ymask, &yreg);
            if Self::mmx_pair_count(mmask, &mreg, true) >= 2 {
                // Emit LDP D pairs contiguously right after ADD X17, ST, #mm_off(0) so
                // statemap::check recognises [X17, #off] as non-faulting CpuState memory.
                self.a.add_imm(true, X17, ST, super::mmx::mm_off(0));
                let mut paired = 0u8;
                let mut n = 0u8;
                while n < 7 {
                    if mmask & 1 << n != 0
                        && mmask & 1 << (n + 1) != 0
                        && mreg[n as usize] != mreg[n as usize + 1]
                    {
                        self.a.ldp_d(
                            mreg[n as usize] as V,
                            mreg[n as usize + 1] as V,
                            X17,
                            (n as i32) * 8,
                        );
                        paired |= 3 << n;
                        n += 2;
                    } else {
                        n += 1;
                    }
                }
                let rem = mmask & !paired;
                for n in (0..8u8).filter(|n| rem & 1 << n != 0) {
                    self.a
                        .vldr(8, mreg[n as usize] as V, ST, super::mmx::mm_off(n));
                }
            } else {
                for n in (0..8u8).filter(|n| mmask & 1 << n != 0) {
                    self.a
                        .vldr(8, mreg[n as usize] as V, ST, super::mmx::mm_off(n));
                }
            }
            for k in 0..yc.len {
                if zmask & 1 << k != 0 {
                    self.a.vzero(yc.pool(k));
                }
            }
            return;
        }
        for k in 0..yc.len {
            if yc.held[k] != 0 {
                let n = yc.held[k].trailing_zeros() as u8;
                self.a.vldr(16, yc.pool(k), ST, hi_off(n));
            } else if yc.mm[k] != 0 {
                let n = yc.mm[k].trailing_zeros() as u8;
                self.a.vldr(8, yc.pool(k), ST, super::mmx::mm_off(n));
            } else if yc.zero & 1 << k != 0 {
                self.a.vzero(yc.pool(k));
            }
        }
    }

    /// `Config::mmxwb`: store every MMX value only its copy holds; `exact_m` is exact again.
    pub(super) fn mflush(&mut self) {
        let todo: Vec<(V, u8)> = self.yc.mm_unstored().collect();
        if self.cfg.vra {
            let mut mmask = 0u8;
            let mut mreg = [0u8; 8];
            for &(v, n) in &todo {
                mmask |= 1 << n;
                mreg[n as usize] = v as u8;
            }
            if Self::mmx_pair_count(mmask, &mreg, false) >= 2 {
                // Emit STP D pairs contiguously right after ADD X17, ST, #mm_off(0) so
                // statemap::check recognises [X17, #off] as non-faulting CpuState memory.
                self.a.add_imm(true, X17, ST, super::mmx::mm_off(0));
                let mut paired = 0u8;
                let mut n = 0u8;
                while n < 7 {
                    if mmask & 1 << n != 0 && mmask & 1 << (n + 1) != 0 {
                        self.a.stp_d(
                            mreg[n as usize] as V,
                            mreg[n as usize + 1] as V,
                            X17,
                            (n as i32) * 8,
                        );
                        if counted() {
                            super::mmx::MMXWB_STORES
                                .fetch_add(2, std::sync::atomic::Ordering::Relaxed);
                        }
                        paired |= 3 << n;
                        n += 2;
                    } else {
                        n += 1;
                    }
                }
                let rem = mmask & !paired;
                for n in (0..8u8).filter(|n| rem & 1 << n != 0) {
                    self.a
                        .vstr(8, mreg[n as usize] as V, ST, super::mmx::mm_off(n));
                    if counted() {
                        super::mmx::MMXWB_STORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                for (v, n) in todo {
                    self.a.vstr(8, v, ST, super::mmx::mm_off(n));
                    if counted() {
                        super::mmx::MMXWB_STORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        } else {
            for (v, n) in todo {
                self.a.vstr(8, v, ST, super::mmx::mm_off(n));
                if counted() {
                    super::mmx::MMXWB_STORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        self.yc.mm_dirty = 0;
        // (Config::mmxr: the owed sign/exponent marks, 0xffff each: four adjacent ones in one
        // 64-bit store, two in a 32-bit one)
        let owed = std::mem::take(&mut self.yc.se_owed);
        if owed != 0 {
            self.a.mov_imm(true, X17, u64::MAX);
            let mut n = 0u8;
            while n < 8 {
                let (w, size) = if n.is_multiple_of(4) && owed >> n & 0xf == 0xf {
                    (4, 8)
                } else if n.is_multiple_of(2) && owed >> n & 3 == 3 {
                    (2, 4)
                } else {
                    (1, 2)
                };
                if owed >> n & 1 != 0 {
                    self.a.str_uoff(size, X17, ST, super::mmx::se_off(n));
                    n += w;
                } else {
                    n += 1;
                }
            }
        }
    }

    /// AVXQ_DEFER: store every upper half only a pool register holds (adjacent ones in pairs);
    /// the state is then exact again (`Config::mmxwb`: and every unstored MMX value).
    pub(super) fn yflush(&mut self) {
        self.mflush();
        let (d, reg) = self.yc.record();
        self.ystore(d, &reg);
        self.yc.dirty = 0;
        self.ymark();
    }

    /// Store the upper halves of mask `d` from the pool registers `reg` names (a state
    /// record, [`YCache::record`]), adjacent ones in pairs.
    pub(super) fn ystore(&mut self, d: u16, reg: &[u8; 16]) {
        // (STP Q's scaled signed 7-bit offset reaches 1008: YMMH14, the last pair's first)
        const _: () = assert!(off::YMMH.is_multiple_of(16) && off::YMMH + 16 * 14 <= 1008);
        let mut n = 0u8;
        while n < 16 {
            if d & 1 << n == 0 {
                n += 1;
                continue;
            }
            let v = reg[n as usize] as V;
            if n < 15 && d & 1 << (n + 1) != 0 {
                self.a
                    .stp_q(v, reg[n as usize + 1] as V, ST, hi_off(n) as i32);
                n += 2;
            } else {
                self.a.vstr(16, v, ST, hi_off(n));
                n += 1;
            }
        }
    }

    /// `Config::ywb`: the state record in force for the fault exits recorded from here on
    /// ([`Tr::ywb_fault_stores`]), when it changed.
    pub(super) fn ymark(&mut self) {
        if !self.cfg.ywb {
            return;
        }
        let r = self.yc.record();
        if self.ymarks.last().is_none_or(|m| (m.1, m.2) != r) {
            self.ymarks.push((self.faults.len(), r.0, r.1));
        }
    }

    /// `Config::ywb`, before instruction `i`'s bounds entry: the unstored upper halves go to
    /// the state unless `i` keeps them ([`ywb_keeps`]); a VEX form that can raise keeps at
    /// most [`YWB_PROTECT_MAX`] registers of them (the least recently used stored).
    ///
    /// Under `Config::vra`, cap 9 (`YWB_PROTECT_MAX_VRA`; 3 when `low_blocked` restricts the
    /// pool to `v24..v31`) leaves 5 open pool slots (3 when `low_blocked` plus up to 2 reserved
    /// NaN accumulators), matching the worst-case raising VEX pin budget. Even if any future form
    /// exceeded that budget and pushed [`YCache::victim`] into its last fallback (which ignores
    /// `protect`), [`Tr::yalloc`] still stores the evicted slot's dirty YMM/MMX copies before
    /// reuse and sets `ywb_failed`/`mmxr_failed`, so `translate_with` discards the block and
    /// retries without YWB/MMXR.
    pub(super) fn ywb_begin(&mut self, i: &Inst) {
        if !self.yc.has_dirty() {
            return;
        }
        if !ywb_keeps(i, self.cfg.ycache_loop) {
            self.yflush();
            return;
        }
        if i.vex == 0 || !ywb_raises(i, &self.cfg) {
            return;
        }
        let cap = if self.cfg.vra {
            if self.yc.low_blocked {
                3
            } else {
                YWB_PROTECT_MAX_VRA
            }
        } else {
            YWB_PROTECT_MAX
        };
        if self.cfg.vra {
            let mut spilled = 0u16;
            let mut reg = [0u8; 16];
            while self.yc.dirty_regs().count_ones() > cap {
                let k = (0..self.yc.len)
                    .filter(|&k| self.yc.held[k] & self.yc.dirty != 0)
                    .min_by_key(|&k| self.yc.age[k])
                    .expect("a register holds an unstored half");
                let v = self.yc.pool(k);
                let spill = self.yc.held[k] & self.yc.dirty;
                for (n, r) in reg.iter_mut().enumerate() {
                    if spill & 1 << n != 0 {
                        *r = v as u8;
                    }
                }
                spilled |= spill;
                self.yc.dirty &= !spill;
            }
            if spilled != 0 {
                self.ystore(spilled, &reg);
                if counted() {
                    VRA_SPILLS.fetch_add(
                        spilled.count_ones() as u64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
            }
        } else {
            while self.yc.dirty_regs().count_ones() > cap {
                let k = (0..self.yc.len)
                    .filter(|&k| self.yc.held[k] & self.yc.dirty != 0)
                    .min_by_key(|&k| self.yc.age[k])
                    .expect("a register holds an unstored half");
                let v = self.yc.pool(k);
                let spill = self.yc.held[k] & self.yc.dirty;
                for n in (0..16u8).filter(|n| spill & 1 << n != 0) {
                    self.a.vstr(16, v, ST, hi_off(n));
                }
                self.yc.dirty &= !spill;
            }
        }
        self.ymark();
    }

    /// `Config::ywb`, at `i`'s bounds entry (its state record): protect the registers the
    /// record names while `i` can raise.
    pub(super) fn ywb_at(&mut self, i: &Inst) {
        self.ymark();
        self.ystart = self.yc.has_dirty();
        self.ystart_rec = self.yc.record();
        self.yc.protect = if ywb_raises(i, &self.cfg) {
            self.yc.dirty_regs()
        } else {
            0
        };
        if self.yc.has_dirty() && self.yc.protect != 0 && self.ymain && counted() {
            YWB_KEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `Config::ywb`: an integer form that keeps the pool called out of generated code; with
    /// halves unstored the block goes again without YWB.
    pub(super) fn ywb_called_out(&mut self) {
        // (a call on one path only stores the halves on that path: unless the instruction
        // began with every half stored, the block goes again without YWB)
        if self.ystart || self.yc.has_dirty() {
            self.ywb_failed = true;
            self.yc.dirty = 0;
        }
    }

    /// `Config::mmxr`, before instruction `i`'s bounds entry: at most [`MMXR_PROTECT_MAX`]
    /// pool registers keep unstored values across a form that can raise (the least recently
    /// used others are stored first).
    pub(super) fn mmxr_begin(&mut self, i: &Inst) {
        if !self.mmxr_on() || !self.yc.has_mm_dirty() || !super::mmx::mmxr_raises(i) {
            return;
        }
        let cap = if self.cfg.vra {
            if self.yc.low_blocked {
                4
            } else {
                super::mmx::MMXR_PROTECT_MAX_VRA
            }
        } else {
            super::mmx::MMXR_PROTECT_MAX
        };
        while self.yc.mm_dirty_regs().count_ones() > cap {
            let k = (0..self.yc.len)
                .filter(|&k| self.yc.mm[k] & self.yc.mm_dirty != 0)
                .min_by_key(|&k| self.yc.age[k])
                .expect("a register holds an unstored MMX value");
            let v = self.yc.pool(k);
            let spill = self.yc.mm[k] & self.yc.mm_dirty;
            for n in (0..8u8).filter(|n| spill & 1 << n != 0) {
                self.a.vstr(8, v, ST, super::mmx::mm_off(n));
            }
            self.yc.mm_dirty &= !spill;
        }
    }

    /// `Config::mmxr`, at `i`'s bounds entry: the registers its record names stay untouched
    /// while `i` can raise.
    pub(super) fn mmxr_at(&mut self, i: &Inst) {
        self.mmxr_start = self.yc.has_mm_dirty();
        if !self.mmxr_on() || !self.mmxr_start || !super::mmx::mmxr_raises(i) {
            return;
        }
        self.yc.protect |= self.yc.mm_dirty_regs();
        if self.ymain && counted() {
            super::mmx::MMXR_KEPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// `Config::mmxr`: a form that keeps unstored values called out of generated code or
    /// recorded a fault exit (whose stub stores none): the block goes again without MMXR.
    pub(super) fn mmxr_called_out(&mut self) {
        if self.mmxr_start || self.yc.has_mm_dirty() {
            self.mmxr_failed = true;
            self.yc.mm_dirty = 0;
            self.yc.se_owed = 0;
        }
    }

    /// `Config::ywb`: the stores a fault exit recorded `j`th needs before it leaves (the
    /// state record in force when it was recorded, [`Tr::ymark`]).
    pub(super) fn ywb_fault_stores(&mut self, j: usize) -> bool {
        match self.ymarks.iter().rev().find(|m| m.0 <= j) {
            Some(&(_, d, reg)) if d != 0 => {
                self.ystore(d, &reg);
                true
            }
            _ => false,
        }
    }

    /// A pool register for this instruction's scratch use.
    pub(super) fn ytmp(&mut self) -> V {
        let k = self.yalloc();
        self.yc.pool(k)
    }

    /// A pool register holding YMMn's upper half (loaded unless one holds it already). Read
    /// only: the register stays YMMn's copy.
    fn hi(&mut self, n: u8) -> V {
        if let Some(k) = self.yc.find(n) {
            self.yc.touch(k);
            return self.yc.pool(k);
        }
        let k = self.yalloc();
        let v = self.yc.pool(k);
        self.a.vldr(16, v, ST, hi_off(n));
        self.yc.held[k] = 1 << (n & 15);
        self.yc_read |= 1 << (n & 15) & !self.yc_written;
        v
    }

    /// `v` = YMMn's upper half (a copy `v` may change).
    fn ld_hi(&mut self, v: V, n: u8) {
        let h = self.hi(n);
        self.a.vmov(v, h);
    }

    /// YMMn's upper half = `v` (stored to the state, or under AVXQ_DEFER in an instruction
    /// that keeps unstored copies, [`Tr::ydefer`], left to [`Tr::yflush`]). A pool register
    /// `v` becomes YMMn's copy (the instruction must not change it afterwards); another
    /// register's value is copied into a pool register.
    fn st_hi(&mut self, v: V, n: u8) {
        if !self.ydefer {
            self.a.vstr(16, v, ST, hi_off(n));
        }
        self.hi_zero &= !(1 << (n & 15));
        self.yc_written |= 1 << (n & 15);
        self.yc.drop_hi(n);
        let k = match self.yc.pool_index(v) {
            Some(k) => {
                self.yc.zero &= !(1 << k);
                self.yc.mm[k] = 0;
                k
            }
            None => {
                let k = self.yalloc();
                let p = self.yc.pool(k);
                self.a.vmov(p, v);
                k
            }
        };
        self.yc.held[k] |= 1 << (n & 15);
        if self.ydefer {
            self.yc.dirty |= 1 << (n & 15);
        }
        self.yc.touch(k);
    }

    /// The upper half of YMMn = 0 (two stores of XZR), unless this block's code already stored
    /// it as zero since the entry or the last helper call ([`Tr::hi_zero`]).
    fn zero_hi(&mut self, n: u8) {
        self.yc_written |= 1 << (n & 15);
        self.yc.drop_hi(n);
        if self.hi_zero & 1 << (n & 15) != 0 {
            return;
        }
        if self.cfg.ywb && self.ydefer {
            // (Config::ywb: a copy in a pool register known to hold zero, stored when the
            // halves are)
            let z = (0..self.yc.len)
                .find(|&k| self.yc.zero & 1 << k != 0 && self.yc.reserved & 1 << k == 0);
            let k = match z {
                Some(k) => k,
                None => {
                    let k = self.yalloc();
                    let p = self.yc.pool(k);
                    self.a.vzero(p);
                    self.yc.zero |= 1 << k;
                    k
                }
            };
            self.yc.held[k] |= 1 << (n & 15);
            self.yc.dirty |= 1 << (n & 15);
            self.yc.touch(k);
            return;
        }
        self.a.str_uoff(8, 31, ST, hi_off(n));
        self.a.str_uoff(8, 31, ST, hi_off(n) + 8);
        self.hi_zero |= 1 << (n & 15);
    }

    /// #GP unless `b` is a multiple of 32 (VMOVAPS/APD/DQA/NT* with 256 bits).
    fn align32_reg(&mut self, b: R, addr: u64) {
        self.a.tst_imm(true, b, 31);
        let p = self.a.bcond_fwd(Cond::Ne);
        self.faults.push((
            p,
            addr,
            FaultExit::Fixed(fault_code(Fault::GeneralProtection)),
        ));
    }

    /// #GP unless `m`'s address is a multiple of 32 (VMOVAPS/APD/DQA/NT* with 256 bits).
    fn align32(&mut self, m: &Mem, addr: u64) {
        let (b, off) = self.mem_addr(m);
        let b = self.fold(b, off);
        self.align32_reg(b, addr);
    }

    /// Static proof that a 256-bit aligned operand is 32-byte aligned: a pure RIP-relative
    /// constant at a 32-aligned address inside a read-only unwritten PE image page (preserved
    /// across 64 KiB image base relocations).
    fn riprel_aligned32(&mut self, m: &Mem) -> bool {
        if !self.riprel || m.base != NO_REG || m.index != NO_REG || m.seg != Seg::None || m.addr32 {
            return false;
        }
        let target = m.disp as u64;
        target & 31 == 0 && self.jit.in_image(target) && super::smc::read_only_unwritten(target)
    }

    /// Single address calculation (and optional #GP alignment check) for a 256-bit load/store.
    fn addr256(&mut self, m: &Mem, aligned: bool, addr: u64) -> (R, i32) {
        let (b, off) = if !m.addr32
            && m.seg == Seg::None
            && m.index == NO_REG
            && m.base != NO_REG
            && m.disp % 16 == 0
            && (-1024..=1008).contains(&m.disp)
        {
            (gp(m.base), m.disp as i32)
        } else {
            self.access_addr(m)
        };
        if aligned && !self.riprel_aligned32(m) {
            if off % 32 == 0 {
                self.align32_reg(b, addr);
                (b, off)
            } else {
                let b = self.fold(b, off);
                self.align32_reg(b, addr);
                (b, 0)
            }
        } else {
            (b, off)
        }
    }

    /// 256-bit vector load into `(lo, hi)` using a single `mem_addr` and `ldp q` when possible.
    /// `direct_lo`: `lo` may be written directly by `ldp q` (safe when `aligned`, because a
    /// 32-byte aligned access cannot cross a 4 KiB page boundary, or when `lo` is a scratch/pool
    /// temp; when false, loads into `(VT, hi)` first so a page-edge fault on `[m+16]` leaves
    /// guest `XMM[lo]` untouched).
    fn vld256(&mut self, lo: V, hi: V, m: &Mem, aligned: bool, direct_lo: bool, addr: u64) {
        let t = self.tso_for(m);
        if !self.cfg.avx2_fast
            || m.addr32
            || (t == Tso::Rcpc && !self.cfg.vec_plain && !self.cfg.vec_fence)
        {
            if aligned && !(self.cfg.avx2_fast && self.riprel_aligned32(m)) {
                self.align32(m, addr);
            }
            self.vld(16, hi, &plus(m, 16, 16), false, addr);
            self.vld(16, lo, m, false, addr);
            return;
        }
        let (b, off) = self.addr256(m, aligned, addr);
        let mut via_vt = false;
        if off % 16 == 0 && (-1024..=1008).contains(&off) {
            let dst0 = if direct_lo {
                lo
            } else {
                via_vt = true;
                VT
            };
            self.a.ldp_q(dst0, hi, b, off);
        } else if (-256..=239).contains(&off) {
            self.a.vldur(16, hi, b, off + 16);
            self.a.vldur(16, lo, b, off);
        } else {
            let b = self.fold(b, off);
            let dst0 = if direct_lo {
                lo
            } else {
                via_vt = true;
                VT
            };
            self.a.ldp_q(dst0, hi, b, 0);
        }
        if !matches!(t, Tso::None) && !(t == Tso::Rcpc && self.cfg.vec_plain) {
            self.a.dmb_ishld();
        }
        if via_vt {
            self.a.vmov(lo, VT);
        }
    }

    /// 256-bit vector store from `(lo, hi)` using a single `mem_addr` and `stp q` when possible.
    fn vst256(&mut self, lo: V, hi: V, m: &Mem, aligned: bool, addr: u64) {
        let t = self.tso_for(m);
        if !self.cfg.avx2_fast
            || m.addr32
            || (t == Tso::Rcpc && !self.cfg.vec_plain && !self.cfg.vec_fence)
        {
            if aligned && !(self.cfg.avx2_fast && self.riprel_aligned32(m)) {
                self.align32(m, addr);
            }
            self.vst(16, lo, m, false, addr);
            self.vst(16, hi, &plus(m, 16, 16), false, addr);
            return;
        }
        let (b, off) = self.addr256(m, aligned, addr);
        match t {
            Tso::None => {}
            Tso::Rcpc if self.cfg.vec_plain => {}
            Tso::Rcpc if self.cfg.vec_fence => self.a.dmb_ishst(),
            _ => self.a.dmb_ish(),
        }
        if off % 16 == 0 && (-1024..=1008).contains(&off) {
            self.a.stp_q(lo, hi, b, off);
        } else if (-256..=239).contains(&off) {
            self.a.vstur(16, lo, b, off);
            self.a.vstur(16, hi, b, off + 16);
        } else {
            let b = self.fold(b, off);
            self.a.stp_q(lo, hi, b, 0);
        }
    }

    /// Branch targets `ps` (B.cond) run the interpreter helper for `i` instead of the code
    /// that follows them up to here; the fast path skips it. The helper changed the state and
    /// clobbered the pool: it reloads what the fast path's cache holds, so both paths leave
    /// the same cache. `restore` (register, saved copy): a guest register the fast path may
    /// have changed before its branches, put back first.
    pub(super) fn escape(&mut self, addr: u64, i: &Inst, ps: &[usize], restore: Option<(V, V)>) {
        if self.pool_exhausted.is_some() {
            return;
        }
        // (Config::ywb: the fast path stores its unstored halves, the slow path those of the
        // state record at its branches (from the registers it protects), so that both are
        // canonical past the join)
        let start = if self.cfg.ywb {
            let m = self.ystart_rec;
            self.yflush();
            Some(m)
        } else {
            None
        };
        let stale = self.fop_stale;
        let done = self.a.bcond_fwd(Cond::Al);
        let here = self.a.pos();
        for &p in ps {
            self.a.fix_bcond(p, here);
        }
        if let Some((r, saved)) = restore {
            self.a.vmov(r, saved);
        }
        if let Some((d, reg)) = start {
            self.ystore(d, &reg);
        }
        if self.cfg.ywb {
            self.state_point();
        }
        // (Config::mmxv: the helper clobbers the MMX copies too; only the YMM ones are reloaded)
        assert!(!self.yc.has_mm_dirty(), "escape with unstored MMX values");
        self.yc.drop_mm();
        let keep = self.yc;
        assert!(!self.yc.has_dirty(), "escape with unstored upper halves");
        let hz = self.hi_zero;
        self.helper_inst(addr, i);
        if self.cfg.vra {
            #[cfg(debug_assertions)]
            let s0 = self.a.pos();
            let mut mask = 0u16;
            let mut reg = [0u8; 16];
            for (v, n) in keep.resident() {
                mask |= 1 << n;
                reg[n as usize] = v as u8;
            }
            self.yload_ymmh_pairs(mask, &reg);
            #[cfg(debug_assertions)]
            {
                let allowed = keep.live_phys_mask();
                for (wi, &w) in self.a.code.iter().enumerate().skip(s0 / 4) {
                    let hit = super::super::statemap::effects(w).v & !allowed;
                    assert_eq!(
                        hit, 0,
                        "VRA debug guard: escape reload word {wi} ({w:#010x}) wrote {hit:#010x} \
                         outside keep live mask {allowed:#010x}"
                    );
                }
            }
        } else {
            for (v, n) in keep.resident() {
                self.a.vldr(16, v, ST, hi_off(n));
            }
        }
        self.yc = keep;
        // (the fast path's zero halves: the helper wrote the same ones)
        self.hi_zero = hz;
        let here = self.a.pos();
        self.a.fix_bcond(done, here);
        self.fop_stale = stale;
        // (Config::ywb: the helper clobbered the pool registers that hold no copy)
        self.yc.zero &= self.yc.held_regs();
    }

    /// [`Asm::nan_lanes`] of `v` (and `w`) into s18/d18: a B.cond taken when some lane (4
    /// singles or 2 doubles) is a NaN. With `w`: v's NaN lanes and w's
    /// others first (FCMEQ + BSL; not FMAX, which on a thread in the x86-64 compatibility mode
    /// returns the second operand when either is a NaN and raises IOC for a quiet one:
    /// nanprobe).
    fn any_nan2(&mut self, dbl: bool, v: V, w: Option<V>) -> usize {
        if self.pool_exhausted.is_some() {
            return 0;
        }
        let tmp = if self.cfg.vra {
            assert!(v != VB && w != Some(VB));
            VB
        } else {
            18
        };
        let v = match w {
            Some(w) => {
                self.a.fcmeq_v(dbl, tmp, v, v);
                self.a.bsl(tmp, w, v);
                tmp
            }
            None => v,
        };
        let c = self.a.nan_lanes(self.cfg.afp, dbl, tmp, v);
        self.a.bcond_fwd(c)
    }

    /// Native translation of a VEX instruction; false when it must use the helper (nothing
    /// is emitted then).
    pub(super) fn avx(&mut self, addr: u64, i: &Inst, live: u64) -> bool {
        self.yc.begin();
        let [d, s, third] = i.ops;
        let w256 = i.vex == 2;
        let imm = if let Operand::Imm(v) = third {
            v as u32
        } else {
            0
        };
        match (i.op, d, s) {
            // zero idioms (VXORPS/VPXOR/VANDNPS/VPSUB*/VPCMPGT* of a register with itself):
            // no dependency on the old value (an EOR of the register with itself would wait
            // for it); the upper half's copy is a zeroed pool register
            (
                Op::Pi(Pi::Xor | Pi::AndN | Pi::Sub(_) | Pi::SubSat(..) | Pi::CmpGt(_)),
                Operand::Xmm(dn),
                Operand::Xmm(sn),
            ) if sn == i.vreg => {
                self.a.vzero(dn as V);
                self.zero_hi(dn);
                if w256 && !(self.cfg.ywb && self.ydefer) {
                    let z = self.ytmp();
                    self.a.vzero(z);
                    let zk = self.yc.pool_index(z).expect("pool");
                    self.yc.held[zk] |= 1 << (dn & 15);
                }
            }
            // Config::avxq: three-operand lanes and the shorter PMADDUBSW/blend sequences
            _ if self.lanes3(addr, i) => {}
            // moves
            (Op::MovX { .. } | Op::Vx(Vx::Lddqu), Operand::Xmm(dn), Operand::Mem(m)) => {
                let aligned = matches!(i.op, Op::MovX { aligned: true });
                if w256 {
                    let h = self.ytmp();
                    self.vld256(dn as V, h, &m, aligned, aligned, addr);
                    self.st_hi(h, dn);
                } else {
                    self.vld(16, dn as V, &m, aligned, addr);
                    self.zero_hi(dn);
                }
            }
            (Op::MovX { aligned }, Operand::Mem(m), Operand::Xmm(sn)) => {
                if w256 {
                    let h = self.hi(sn);
                    self.vst256(sn as V, h, &m, aligned, addr);
                } else {
                    self.vst(16, sn as V, &m, aligned, addr);
                }
            }
            (Op::MovX { .. }, Operand::Xmm(dn), Operand::Xmm(sn)) => {
                if dn != sn {
                    self.a.vmov(dn as V, sn as V);
                }
                if w256 {
                    if dn != sn {
                        let h = self.hi(sn);
                        self.st_hi(h, dn);
                    }
                } else {
                    self.zero_hi(dn);
                }
            }
            (Op::Vzero(all), ..) => {
                let nx = if self.cfg.bits32 { 8 } else { 16 };
                // (Config::vra + Config::ywb: VZEROUPPER/VZEROALL never raises and overwrites
                // every ymmh with zero; dropping dirty before ytmp() avoids a dead spill.)
                if self.cfg.vra && self.cfg.ywb {
                    self.yc.drop_dirty();
                    self.ymark();
                }
                let z = self.ytmp();
                if self.pool_exhausted.is_some() {
                    return true;
                }
                self.a.vzero(z);
                for k in (0..nx).step_by(2) {
                    self.a.stp_q(z, z, ST, hi_off(k) as i32);
                }
                self.hi_zero = if nx == 16 { 0xffff } else { 0xff };
                self.yc_written = 0xffff;
                // (Config::ywb: every unstored half was just stored as zero)
                if self.cfg.ywb {
                    self.yc.drop_dirty();
                }
                self.yc.forget();
                let zk = self.yc.pool_index(z).expect("pool");
                self.yc.held[zk] = self.hi_zero;
                if all {
                    for r in 0..nx {
                        self.a.vzero(r as V);
                    }
                }
            }
            // stores and GPR/flag results of 128-bit forms: the legacy translation as is
            (
                Op::Movss | Op::Movsd | Op::MovqX | Op::MovdQ | Op::MovLo | Op::MovHi,
                Operand::Mem(_) | Operand::Gpr { .. },
                _,
            )
            | (Op::Pextrw | Op::Cvtf2si(..) | Op::Extractps | Op::Pextr(_), ..)
            | (Op::Movmsk(_) | Op::Pmovmskb, _, _)
                if !w256 =>
            {
                return self.sse(addr, &legacy(i, i.ops), live);
            }
            (Op::Comi(..), ..) => return self.sse(addr, &legacy(i, i.ops), live),
            // VCVTDQ2PD: VEX.128 the legacy form (two int32 of the low quadword); VEX.256 four
            // int32 (xmm or m128) to four doubles, SXTL + SCVTF per half (exact: no flags).
            // One benchmark: 0.63 M a minute through the helper (10.27)
            (Op::Cvtdq2pd, Operand::Xmm(dn), _) => {
                if !w256 {
                    if !self.sse(addr, &legacy(i, i.ops), live) {
                        return false;
                    }
                    self.zero_hi(dn);
                } else {
                    let b = self.src_lo(&s, 16, addr);
                    let h = self.ytmp();
                    self.a.ext(h, b, b, 8);
                    self.a.xtl(true, 2, h, h);
                    self.a.scvtf_2d(h, h);
                    self.a.xtl(true, 2, VT, b);
                    self.a.scvtf_2d(VT, VT);
                    self.a.vmov(dn as V, VT);
                    self.st_hi(h, dn);
                }
            }
            // loads that zero the rest: the legacy load, then the upper half
            (Op::MovqX, Operand::Xmm(dn), _)
            | (
                Op::Movss | Op::Movsd | Op::MovdQ,
                Operand::Xmm(dn),
                Operand::Mem(_) | Operand::Gpr { .. },
            ) => {
                if !self.sse(addr, &legacy(i, i.ops), live) {
                    return false;
                }
                self.zero_hi(dn);
            }
            // VMOVMSKPS/PD r32, ymm: each lane's sign as a mask (CMLT #0), ANDed with the lane's
            // bit (1, 2, 4, 8 / 1, 2 below; shifted by 4 / 2 for the upper half), the halves ORed
            // and the lanes summed (ADDV: the bits are disjoint; a .2d lane's bit sits in its low
            // word). The most frequent helper form of a CPU renderer, about 19 %
            // of its running time (x86-emulator.md 10.37)
            (Op::Movmsk(dbl), Operand::Gpr { num, .. }, Operand::Xmm(sn)) => {
                let h = self.hi(sn);
                let (w, wh, m, mh) = if self.cfg.vra {
                    (VT, VB, self.ytmp(), self.ytmp())
                } else {
                    (19, 20, 18, 21)
                };
                let (w0, w1) = if dbl {
                    (1u64, 2u64)
                } else {
                    (0x2_0000_0001, 0x8_0000_0004)
                };
                self.a.mov_imm(true, X16, w0);
                self.a.mov_imm(true, X17, w1);
                self.a.fmov_to_fp(true, w, X16);
                self.a.ins_d1_gpr(w, X17);
                let (sz, e) = if dbl { (3, 8) } else { (2, 4) };
                self.a.shl_v(e, wh, w, if dbl { 2 } else { 4 });
                self.a.cmlt0_v(sz, m, sn as V);
                self.a.vand(m, m, w);
                self.a.cmlt0_v(sz, mh, h);
                self.a.vand(mh, mh, wh);
                self.a.vorr(m, m, mh);
                self.a.addv_s(m, m);
                self.a.fmov_from_fp(false, gp(num), m);
            }
            (Op::Pmovmskb, Operand::Gpr { num, .. }, Operand::Xmm(sn)) => {
                // both lanes' sign bits (as the legacy translation), lane 1 in bits 16..31
                let h = self.hi(sn);
                for (k, v) in [(0, sn as V), (1, h)] {
                    self.a.cmlt0_16b(VT, v);
                    self.a.vldr(16, VB, TBL, data::PMOVMSK);
                    self.a.vand(VT, VT, VB);
                    self.a.ext(VB, VT, VT, 8);
                    self.a.zip1(0, VT, VT, VB);
                    self.a.addv_h(VT, VT);
                    self.a.umov_h0(if k == 0 { X16 } else { X17 }, VT);
                }
                self.a.orr_lsl(true, X16, X16, X17, 16);
                self.a.mov(false, gp(num), X16);
            }
            // VPBROADCASTB/W x/ymm, xmm/m8/m16: DUP of element 0, or of the loaded byte or word
            // (a renderer: 9.9 M of VPBROADCASTB xmm through the helper, 10.33)
            (Op::Vbcast(e @ (1 | 2)), Operand::Xmm(dn), _) => {
                let dv = dn as V;
                let sz = (e / 2) as u32;
                match s {
                    Operand::Xmm(sn) => self.a.dup_elem(sz, dv, sn as V, 0),
                    Operand::Mem(m) => {
                        self.ld(e, X16, &m);
                        self.a.dup_w(sz, dv, X16);
                    }
                    _ => return false,
                }
                if w256 {
                    self.st_hi(dv, dn);
                } else {
                    self.zero_hi(dn);
                }
            }
            (Op::Vbcast(e), Operand::Xmm(dn), _) if e != 1 && e != 2 => {
                let dv = dn as V;
                match (e, s) {
                    (16, Operand::Mem(m)) => self.vld(16, dv, &m, false, addr),
                    (_, Operand::Mem(m)) => {
                        let t = self.ytmp();
                        self.vld(e, t, &m, false, addr);
                        self.bcast(e, dv, t);
                    }
                    (_, Operand::Xmm(sn)) => self.bcast(e, dv, sn as V),
                    _ => return false,
                }
                if w256 {
                    self.st_hi(dv, dn);
                } else {
                    self.zero_hi(dn);
                }
            }
            (Op::Vins128, Operand::Xmm(dn), _) => {
                let b = match s {
                    Operand::Xmm(sn) => sn as V,
                    Operand::Mem(m) => {
                        let t = self.ytmp();
                        self.vld(16, t, &m, false, addr);
                        t
                    }
                    _ => return false,
                };
                if imm & 1 == 0 {
                    let h = self.hi(i.vreg);
                    self.a.vmov(dn as V, b);
                    self.st_hi(h, dn);
                } else {
                    self.st_hi(b, dn);
                    if dn != i.vreg {
                        self.a.vmov(dn as V, i.vreg as V);
                    }
                }
            }
            (Op::Vext128, _, Operand::Xmm(sn)) => {
                let v = if imm & 1 == 0 { sn as V } else { self.hi(sn) };
                match d {
                    Operand::Xmm(dn) => {
                        if dn as V != v {
                            self.a.vmov(dn as V, v);
                        }
                        self.zero_hi(dn);
                    }
                    Operand::Mem(m) => self.vst(16, v, &m, false, addr),
                    _ => return false,
                }
            }
            (Op::Vperm2, Operand::Xmm(dn), _) => {
                // sources a0 (vvvv), a1, b0, b1 in registers
                let (b0, b1) = match s {
                    Operand::Xmm(sn) => (sn as V, self.hi(sn)),
                    Operand::Mem(m) => {
                        let (t0, t1) = (self.ytmp(), self.ytmp());
                        self.vld256(t0, t1, &m, false, true, addr);
                        (t0, t1)
                    }
                    _ => return false,
                };
                let a1 = self.hi(i.vreg);
                let src = [i.vreg as V, a1, b0, b1];
                let sel1 = imm >> 4;
                let r1 = self.ytmp();
                if sel1 & 8 != 0 {
                    self.a.vzero(r1);
                } else {
                    self.a.vmov(r1, src[sel1 as usize & 3]);
                }
                if imm & 8 != 0 {
                    self.a.vzero(dn as V);
                } else if src[imm as usize & 3] != dn as V {
                    self.a.vmov(dn as V, src[imm as usize & 3]);
                }
                self.st_hi(r1, dn);
            }
            // VPERMQ/VPERMPD ymm, ymm/m256, imm8: qword k of the result is source qword
            // imm8[2k+1:2k] (one game: 5.7 M per minute through the helper)
            (Op::Vperm(8), Operand::Xmm(dn), _) if w256 => {
                let (b0, b1) = match s {
                    Operand::Xmm(sn) => (sn as V, self.hi(sn)),
                    Operand::Mem(m) => {
                        let (t0, t1) = (self.ytmp(), self.ytmp());
                        self.vld256(t0, t1, &m, false, true, addr);
                        (t0, t1)
                    }
                    _ => return false,
                };
                let r1 = self.ytmp();
                let q = |k: u32| imm >> (2 * k) & 3;
                let src = |x: u32| if x < 2 { (b0, x) } else { (b1, x - 2) };
                for k in 0..4 {
                    let (v, lane) = src(q(k));
                    self.a.ins(8, if k < 2 { VT } else { r1 }, k & 1, v, lane);
                }
                self.a.vmov(dn as V, VT);
                self.st_hi(r1, dn);
            }
            // VPERMD/VPERMPS ymm, ymm (indices), ymm/m256: dword k of the result is source
            // dword idx[k] & 7, by a two-register TBL over the source's halves in VT:VB
            // (consecutive), with byte indices 4 * (idx & 7) + 0..3 (35 ns a loop through
            // the helper, 10.24)
            (Op::Vperm(4), Operand::Xmm(dn), _) if w256 => {
                let (b0, b1, mem_src) = match s {
                    Operand::Xmm(sn) => (sn as V, self.hi(sn), false),
                    Operand::Mem(m) => {
                        let (t0, t1) = (self.ytmp(), self.ytmp());
                        self.vld256(t0, t1, &m, false, true, addr);
                        (t0, t1, true)
                    }
                    _ => return false,
                };
                let i1 = self.hi(i.vreg);
                self.a.vmov(VT, b0);
                self.a.vmov(VB, b1);
                if self.cfg.vra {
                    let (seven, mul) = if mem_src {
                        (b0, b1)
                    } else {
                        if b1 != i1 {
                            self.yc.unpin(b1);
                        }
                        (self.ytmp(), self.ytmp())
                    };
                    let add = self.ytmp();
                    let r1 = self.ytmp();
                    for (v, k) in [(seven, 7u64), (mul, 0x0404_0404), (add, 0x0302_0100)] {
                        self.a.mov_imm(false, X16, k);
                        self.a.dup_gpr(false, v, X16);
                    }
                    // Lane 1 first into r1, then lane 0 directly into dn (vand reads i.vreg first).
                    for (r, ix) in [(r1, i1), (dn as V, i.vreg as V)] {
                        self.a.vand(r, ix, seven);
                        self.a.vmul(2, r, r, mul);
                        self.a.vadd(2, r, r, add);
                        self.a.tbl2(r, VT, r);
                    }
                    self.st_hi(r1, dn);
                } else {
                    const SEVEN: V = 18;
                    const MUL: V = 19;
                    const ADD: V = 20;
                    const R0: V = 21;
                    for (v, k) in [(SEVEN, 7u64), (MUL, 0x0404_0404), (ADD, 0x0302_0100)] {
                        self.a.mov_imm(false, X16, k);
                        self.a.dup_gpr(false, v, X16);
                    }
                    let r1 = self.ytmp();
                    for (r, ix) in [(R0, i.vreg as V), (r1, i1)] {
                        self.a.vand(r, ix, SEVEN);
                        self.a.vmul(2, r, r, MUL);
                        self.a.vadd(2, r, r, ADD);
                        self.a.tbl2(r, VT, r);
                    }
                    self.a.vmov(dn as V, R0);
                    self.st_hi(r1, dn);
                }
            }
            (Op::Vpermil(4), Operand::Xmm(_), _) if matches!(third, Operand::Imm(_)) => {
                // VPERMILPS by an immediate is PSHUFD on each lane
                let mut l = *i;
                l.op = Op::Pshufd;
                return self.lanes(addr, &l, live);
            }
            // VPERMILPD x/ymm, x/ymm/m, imm8: qword j of lane L is the lane's qword
            // imm8[2L + j]; by vector: the one bit 1 of the control's qword j selects (a renderer:
            // 5.2 K through the helper, 10.35)
            (Op::Vpermil(8), Operand::Xmm(dn), _) => {
                let by_imm = matches!(third, Operand::Imm(_));
                // (memory first: the control by vector, the data by immediate)
                let b0 = self.src_lo(&s, 16, addr);
                let b1 = w256.then(|| self.src_hi(&s, addr));
                let vra_t19 = (!by_imm && self.cfg.vra).then(|| self.ytmp());
                let lane = |t: &mut Self, vd: V, data: V, ctl: V, sel: u32| {
                    if by_imm {
                        t.a.ins(8, vd, 0, data, sel & 1);
                        t.a.ins(8, vd, 1, data, sel >> 1 & 1);
                    } else if let Some(t19) = vra_t19 {
                        if t.pool_exhausted.is_some() {
                            return;
                        }
                        assert!(vd != data && vd != ctl && vd != t19 && vd != VB);
                        t.a.shl_v(8, VB, ctl, 62);
                        t.a.sshr_v(8, VB, VB, 63);
                        t.a.ins(8, t19, 0, data, 0);
                        t.a.ins(8, t19, 1, data, 0);
                        t.a.ins(8, vd, 0, data, 1);
                        t.a.ins(8, vd, 1, data, 1);
                        t.a.bif(vd, t19, VB);
                    } else {
                        t.a.shl_v(8, 18, ctl, 62);
                        t.a.sshr_v(8, 18, 18, 63);
                        t.a.ins(8, 19, 0, data, 0);
                        t.a.ins(8, 19, 1, data, 0);
                        t.a.ins(8, 20, 0, data, 1);
                        t.a.ins(8, 20, 1, data, 1);
                        t.a.vand(20, 20, 18);
                        t.a.vbic(19, 19, 18);
                        t.a.vorr(vd, 19, 20);
                    }
                };
                let (d0, c0) = if by_imm { (b0, b0) } else { (i.vreg as V, b0) };
                let r1 = match b1 {
                    Some(b1) => {
                        let (d1, c1) = if by_imm {
                            (b1, b1)
                        } else {
                            (self.hi(i.vreg), b1)
                        };
                        let r = self.ytmp();
                        lane(self, r, d1, c1, imm >> 2);
                        Some(r)
                    }
                    None => None,
                };
                lane(self, VT, d0, c0, imm);
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
            }
            (Op::Blendv(e), Operand::Xmm(dn), _) => {
                let Operand::Xmm(k) = third else {
                    return false;
                };
                let b0 = self.src_lo(&s, 16, addr);
                let mut r1 = None;
                if w256 {
                    let b1 = self.src_hi(&s, addr);
                    let a1 = self.hi(i.vreg);
                    let k1 = self.hi(k);
                    let c1 = self.ytmp();
                    self.a.sshr_v(e, c1, k1, e as u32 * 8 - 1);
                    self.a.bsl(c1, b1, a1);
                    r1 = Some(c1);
                }
                self.a.sshr_v(e, VT, k as V, e as u32 * 8 - 1);
                self.a.bsl(VT, b0, i.vreg as V);
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(c1) => self.st_hi(c1, dn),
                    None => self.zero_hi(dn),
                }
            }
            (Op::Blend(e), Operand::Xmm(dn), _) => {
                let b0 = self.src_lo(&s, 16, addr);
                let per = 16 / e as u32;
                let lane_imm = |l: u32| match e {
                    2 => imm,
                    _ => imm >> (per * l),
                };
                let mut r1 = None;
                if w256 {
                    let b1 = self.src_hi(&s, addr);
                    let a1 = self.ytmp();
                    self.ld_hi(a1, i.vreg);
                    for k in 0..per {
                        if lane_imm(1) >> k & 1 != 0 {
                            self.a.ins(e, a1, k, b1, k);
                        }
                    }
                    r1 = Some(a1);
                }
                self.a.vmov(VT, i.vreg as V);
                for k in 0..per {
                    if lane_imm(0) >> k & 1 != 0 {
                        self.a.ins(e, VT, k, b0, k);
                    }
                }
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(a1) => self.st_hi(a1, dn),
                    None => self.zero_hi(dn),
                }
            }
            // VCVT(T)PD2DQ xmm, xmm/m128 or ymm/m256: each double to an int32 with x86's
            // results and flags (the legacy forms' `f2i`); the non-truncating form under a
            // directed MXCSR.RC takes the interpreter (a renderer: 26 M VCVTTPD2DQ)
            (Op::Cvtpd2dq(trunc), Operand::Xmm(dn), _) => {
                let b0 = self.src_lo(&s, 16, addr);
                let b1 = w256.then(|| self.src_hi(&s, addr));
                let ps: Vec<usize> = if trunc {
                    Vec::new()
                } else {
                    vec![self.rc_not_nearest()]
                };
                let hi_lane = if self.cfg.vra { VB } else { 18 };
                let pair = |t: &mut Self, rd: R, rt: R, v: V| {
                    t.a.ins(8, hi_lane, 0, v, 1);
                    t.f2i(trunc, true, false, rd, v);
                    t.f2i(trunc, true, false, rt, hi_lane);
                    t.a.orr_lsl(true, rd, rd, rt, 32);
                };
                pair(self, T1, T2, b0);
                if let Some(b1) = b1 {
                    pair(self, X16, AD, b1);
                }
                self.a.fmov_to_fp(true, dn as V, T1);
                if b1.is_some() {
                    self.a.ins_d1_gpr(dn as V, X16);
                }
                self.zero_hi(dn);
                if !ps.is_empty() {
                    self.escape(addr, i, &ps, None);
                }
            }
            // VCVTPS2PD xmm, xmm/m64 or ymm, xmm/m128 (FCVTL / FCVTL2: exact, SNaNs quieted
            // with IE as x86; DE for a denormal lane; a renderer: 24 M of the ymm form)
            (Op::Cvtps2pd, Operand::Xmm(dn), _) => {
                let b = self.src_lo(&s, if w256 { 16 } else { 8 }, addr);
                if self.cfg.exact_de {
                    if w256 {
                        self.de_check(false, false, &[b], false, false);
                    } else {
                        self.a.fmov_d(VT, b);
                        self.de_check(false, false, &[VT], false, false);
                    }
                }
                if w256 {
                    let h = self.ytmp();
                    self.a.fcvtl2_2d(h, b);
                    self.a.fcvtl_2d(dn as V, b);
                    self.st_hi(h, dn);
                } else {
                    self.a.fcvtl_2d(dn as V, b);
                    self.zero_hi(dn);
                }
            }
            // VPMOVSX/VPMOVZX ymm, xmm/m: the source's low half widened into the low lane, its
            // high half into the upper one (a renderer: 12 M VPMOVSXWD)
            (Op::Pmovx { signed, from, to }, Operand::Xmm(dn), _) if w256 => {
                let n = 32 * from / to;
                let b = self.src_lo(&s, n, addr);
                let f0 = from.trailing_zeros();
                let steps = (to / from).trailing_zeros();
                let h = self.ytmp();
                self.a.ext(h, b, b, n as u32 / 2);
                for k in 0..steps {
                    self.a.xtl(signed, f0 + k, h, h);
                }
                let mut cur = b;
                for k in 0..steps {
                    self.a.xtl(signed, f0 + k, dn as V, cur);
                    cur = dn as V;
                }
                self.st_hi(h, dn);
            }
            // VADDSUBPS/PD xmm/ymm: as the legacy forms, each half one FADD with the even lanes
            // of the source negated; a NaN in any result lane re-runs the instruction in the
            // interpreter (x86's NaN propagation), DE on the fast path
            (Op::Vx(v @ (Vx::AddsubPs | Vx::AddsubPd)), Operand::Xmm(dn), _) => {
                let dbl = v == Vx::AddsubPd;
                let b0 = self.src_lo(&s, 16, addr);
                let hi = w256.then(|| (self.hi(i.vreg), self.src_hi(&s, addr)));
                let a0 = i.vreg as V;
                let m = self.ytmp();
                self.addsub_mask(dbl, m);
                let t = if self.cfg.vra { VB } else { self.ytmp() };
                self.a.veor(t, b0, m);
                self.a.fadd_v(dbl, VT, a0, t);
                let r1 = hi.map(|(a1, b1)| {
                    let r = self.ytmp();
                    self.a.veor(r, b1, m);
                    self.a.fadd_v(dbl, r, a1, r);
                    r
                });
                let p = self.any_nan2(dbl, VT, r1);
                self.de_check(dbl, false, &[a0, b0], false, false);
                if let Some((a1, b1)) = hi {
                    self.de_check(dbl, false, &[a1, b1], false, false);
                }
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
                self.escape(addr, i, &[p], None);
            }
            // BZHI: the source with the bits from the index (vvvv's low byte) up cleared, the
            // whole source when the index is the width or more; SF/ZF/PF of the result, OF and
            // AF clear, CF = index >= width (crate::interp::avx's bmi_flags). The lazy LOGIC
            // kind has CF clear; when CF is read the kind is chosen at run time: SHR by 1 of 1
            // gives the same flags with CF set (OF = the old sign bit, clear; SF/ZF/PF of the
            // result; every condition, signed ones too, reads them so: review finding, a SUB
            // record's conditions come from its operands)
            (Op::Bzhi, Operand::Gpr { num, .. }, _) => {
                let sz = i.size;
                let sf = sz == 8;
                let bits = 8 * sz as u32;
                let v = self.read(&s, sz, X16);
                self.a.and_imm(false, X17, gp(i.vreg), 0xff);
                self.a.movn(true, T1, 0, 0);
                self.a.lslv(sf, T1, T1, X17);
                self.a.bic(sf, T2, v, T1);
                self.a.cmp_imm(false, X17, bits);
                self.a.csel(sf, gp(num), T2, v, Cond::Lo);
                if live & fl::CF != 0 && !self.elide {
                    let r = gp(num);
                    self.a.movz(true, FOP, flag_op(LOGIC, sz) as u32, 0);
                    self.a.movz(true, T1, flag_op(SHR, sz) as u32, 0);
                    self.a.csel(true, FOP, FOP, T1, Cond::Lo);
                    self.a.mov(sf, FRES, r);
                    self.a.movz(true, FS1, 1, 0);
                    self.a.movz(true, FS2, 1, 0);
                    self.known = None;
                    self.fop_stale = false;
                } else {
                    let r = gp(num);
                    self.set_flags(live, LOGIC, sz, r, r, Src::I(0));
                }
            }
            // ANDN: the source AND NOT vvvv (BIC); SF/ZF/PF of the result, CF, OF and AF clear:
            // the LOGIC kind (a renderer: 3.5 M of r32 and 1.4 M of r64 through the helper, 10.33)
            (Op::Andn, Operand::Gpr { num, .. }, _) => {
                let sz = i.size;
                let v = self.read(&s, sz, X16);
                let r = gp(num);
                self.a.bic(sz == 8, r, v, gp(i.vreg));
                self.set_flags(live, LOGIC, sz, r, r, Src::I(0));
            }
            // MULX: RDX times the source, unsigned; the low half to vvvv, then the high half to
            // the destination (the high half when both are one register); no flags (a renderer:
            // 1.7 M of r64 through the helper)
            (Op::Mulx, Operand::Gpr { num, .. }, _) => {
                let sz = i.size;
                let sf = sz == 8;
                let v = self.read(&s, sz, X16);
                let rdx = gp(reg::RDX as u8);
                if sf {
                    self.a.mul(true, T1, rdx, v);
                    self.a.umulh(T2, rdx, v);
                } else {
                    self.a.umull(T1, rdx, v);
                    self.a.lsr_imm(true, T2, T1, 32);
                }
                self.a.mov(sf, gp(i.vreg), T1);
                self.a.mov(sf, gp(num), T2);
            }
            // VCVTPD2PS xmm, xmm/m128 or ymm/m256: FCVTN (FCVTN2 for the source's upper half) as
            // the legacy form: rounded by FPCR (to nearest, as the interpreter), OE/UE/PE/IE from
            // the host, NaN payloads as x86, DE for a denormal lane; YMM's upper half zeroed
            // (a renderer: 11.9 M of the xmm form through the helper, 10.33)
            (Op::Cvtpd2ps, Operand::Xmm(dn), _) => {
                let b0 = self.src_lo(&s, 16, addr);
                let b1 = w256.then(|| self.src_hi(&s, addr));
                self.de_check(true, false, &[b0], false, false);
                if let Some(b1) = b1 {
                    self.de_check(true, false, &[b1], false, false);
                }
                self.a.fcvtn_2s(VT, b0);
                if let Some(b1) = b1 {
                    self.a.fcvtn2_4s(VT, b1);
                }
                self.a.vmov(dn as V, VT);
                self.zero_hi(dn);
            }
            // VCVTPH2PS x/ymm, xmm/m64/m128: FCVTL (FCVTL2 for the upper four halves). Exact;
            // an SNaN is quieted with its payload kept and raises IE (IOC), as x86; a denormal
            // half becomes a normal single with no flag (FPCR.FZ16 does not apply to
            // conversions), as the interpreter (a renderer: 4.2 G in a
            // ten-minute profile window through the helper, 10.37)
            (Op::Cvtph2ps, Operand::Xmm(dn), _) => {
                let b = self.src_lo(&s, if w256 { 16 } else { 8 }, addr);
                if w256 {
                    let h = self.ytmp();
                    self.a.fcvtl2_4s_h(h, b);
                    self.a.fcvtl_4s_h(dn as V, b);
                    self.st_hi(h, dn);
                } else {
                    self.a.fcvtl_4s_h(dn as V, b);
                    self.zero_hi(dn);
                }
            }
            // VCVTPS2PH xmm/m64/m128, x/ymm, imm8: FCVTN (FCVTN2 for the upper four singles),
            // rounded by FPCR, which holds MXCSR.RC (jit::fpcr_stub): imm8 0 or imm8 bit 2 with
            // MXCSR.RC nearest (a directed RC re-runs the instruction in the interpreter, for
            // imm8 0 too; a directed imm8 takes the helper). FPCR.FZ (MXCSR.DAZ) flushes
            // denormal singles as DAZ does; half results are not flushed (FZ16 clear), as x86
            // ignores FTZ here. Tininess before rounding, OE/UE/PE/IE from the host and NaN payloads as
            // the interpreter's f32_to_f16; DE for a denormal lane under exact_de. A register
            // destination's bits 64..127 (xmm source) and upper YMM half are zeroed (the xmm form,
            // rounding by MXCSR.RC: 1.0 G in a renderer's profile window, 10.37)
            (Op::Cvtps2ph, Operand::Xmm(_) | Operand::Mem(_), Operand::Xmm(sn))
                if imm & 4 != 0 || imm & 3 == 0 =>
            {
                let p = Some(self.rc_not_nearest());
                let h = w256.then(|| self.hi(sn));
                self.de_check(false, false, &[sn as V], false, false);
                if let Some(h) = h {
                    self.de_check(false, false, &[h], false, false);
                }
                self.a.fcvtn_4h(VT, sn as V);
                if let Some(h) = h {
                    self.a.fcvtn2_8h(VT, h);
                }
                match d {
                    Operand::Xmm(dn) => {
                        self.a.vmov(dn as V, VT);
                        self.zero_hi(dn);
                    }
                    Operand::Mem(m) => self.vst(if w256 { 16 } else { 8 }, VT, &m, false, addr),
                    _ => unreachable!("matched above"),
                }
                if let Some(p) = p {
                    self.escape(addr, i, &[p], None);
                }
            }
            // VHADDPS/PD x/ymm: as the legacy forms, FADDP per 128-bit half; a NaN in any result
            // lane re-runs the instruction in the interpreter (x86's NaN order), DE on the fast
            // path (a renderer: VHADDPS xmm 0.28 G in the profile window, 10.37)
            (Op::Vx(v @ (Vx::HaddPs | Vx::HaddPd)), Operand::Xmm(dn), _) => {
                let dbl = v == Vx::HaddPd;
                let b0 = self.src_lo(&s, 16, addr);
                let hi = w256.then(|| (self.hi(i.vreg), self.src_hi(&s, addr)));
                let a0 = i.vreg as V;
                self.a.faddp_v(dbl, VT, a0, b0);
                let r1 = hi.map(|(a1, b1)| {
                    let r = self.ytmp();
                    self.a.faddp_v(dbl, r, a1, b1);
                    r
                });
                let p = self.any_nan2(dbl, VT, r1);
                self.de_check(dbl, false, &[a0, b0], false, false);
                if let Some((a1, b1)) = hi {
                    self.de_check(dbl, false, &[a1, b1], false, false);
                }
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
                self.escape(addr, i, &[p], None);
            }
            // VPSLLVD/Q, VPSRLVD/Q, VPSRAVD: each lane shifted by the source's lane as an unsigned
            // count. USHL/SSHL read only a lane's low byte, signed: logical shifts by a count
            // above the lane's top bit are zeroed by a CMHI mask (whatever USHL made of the low
            // byte), the arithmetic one takes the count clamped to 31 (UMIN), so larger ones fill
            // with the sign (a renderer: 1.4 M of VPSRLVQ xmm through the helper, 10.33)
            (Op::P4(p @ (P4::ShlE(w) | P4::ShrE(w) | P4::SarE(w))), Operand::Xmm(dn), _) => {
                let sz = if w == 8 { 3 } else { 2 };
                let b0 = self.src_lo(&s, 16, addr);
                let hi = w256.then(|| (self.hi(i.vreg), self.src_hi(&s, addr)));
                let vra = self.cfg.vra;
                let (lim, cnt, msk) = if vra {
                    (self.ytmp(), VB, VB)
                } else {
                    (18, 19, 20)
                };
                self.a.mov_imm(false, X16, w as u64 * 8 - 1);
                self.a.dup_gpr(w == 8, lim, X16);
                let lane = move |t: &mut Self, vd: V, a: V, b: V| match p {
                    P4::SarE(_) => {
                        t.a.umin(2, cnt, b, lim);
                        t.a.neg_v(2, cnt, cnt);
                        t.a.shl_reg_v(true, 2, vd, a, cnt);
                    }
                    P4::ShlE(_) => {
                        t.a.cmhi_v(sz, msk, b, lim);
                        t.a.shl_reg_v(false, sz, vd, a, b);
                        t.a.vbic(vd, vd, msk);
                    }
                    _ if vra => {
                        if t.pool_exhausted.is_some() {
                            return;
                        }
                        // vd is VT (lane 0) or fresh ytmp (lane 1), distinct from b and lim;
                        // compute shift using VB first, then reuse VB for the b > lim mask.
                        assert!(vd != b && vd != lim && b != VB && a != VB);
                        t.a.neg_v(sz, VB, b);
                        t.a.shl_reg_v(false, sz, vd, a, VB);
                        t.a.cmhi_v(sz, VB, b, lim);
                        t.a.vbic(vd, vd, VB);
                    }
                    _ => {
                        t.a.cmhi_v(sz, msk, b, lim);
                        t.a.neg_v(sz, cnt, b);
                        t.a.shl_reg_v(false, sz, vd, a, cnt);
                        t.a.vbic(vd, vd, msk);
                    }
                };
                lane(self, VT, i.vreg as V, b0);
                let r1 = hi.map(|(a1, b1)| {
                    let r = self.ytmp();
                    lane(self, r, a1, b1);
                    r
                });
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
            }
            // VPTEST, VTESTPS, VTESTPD x/ymm, x/ymm/m: ZF and CF of both halves, of every bit
            // or of the lanes' sign bits (Tr::ptest_flags; a renderer: VPTEST 0.8 M through the
            // helper, 10.33; VTESTPS/PD 0.57 M, 85 % of what was left, 10.35)
            (Op::Ptest(k), Operand::Xmm(dn), _) => {
                let b0 = self.src_lo(&s, 16, addr);
                let hi = w256.then(|| (self.hi(dn), self.src_hi(&s, addr)));
                self.ptest_flags(k, dn as V, b0, hi, live);
            }
            // RORX r, r/m, imm8: EXTR of the source with itself; no flags (a renderer: 13.6 K
            // through the helper, 10.35)
            (Op::Rorx, Operand::Gpr { num, .. }, _) => {
                let sf = i.size == 8;
                let v = self.read(&s, i.size, X16);
                self.a
                    .extr(sf, gp(num), v, v, imm & if sf { 63 } else { 31 });
            }
            // SHLX / SARX / SHRX: the count (vvvv) masked to the width by the host's shift
            (Op::Shx(k), Operand::Gpr { num, .. }, _) => {
                let sf = i.size == 8;
                let v = self.read(&s, i.size, X16);
                let c = gp(i.vreg);
                match k {
                    0 => self.a.asrv(sf, gp(num), v, c),
                    1 => self.a.lslv(sf, gp(num), v, c),
                    _ => self.a.lsrv(sf, gp(num), v, c),
                }
            }
            (Op::Pcmpstr(2), Operand::Xmm(_), _) if !w256 => {
                return self.pcmpistri(addr, i, live);
            }
            (Op::Fma(k, order, ty), Operand::Xmm(dn), _) => {
                return self.fma(addr, i, k, order, ty, dn);
            }
            (
                Op::Fp(
                    op @ (FpOp::Add | FpOp::Sub | FpOp::Mul | FpOp::Div),
                    ty @ (FpTy::Ps | FpTy::Pd),
                ),
                Operand::Xmm(dn),
                _,
            ) => self.fp_packed(addr, i, op, ty == FpTy::Pd, dn),
            // Config::native_forms (x86-emulator.md 10.47, XC1 lever (c)): VCVTPS2DQ x/ymm under
            // a nearest MXCSR.RC (Tr::cvt_ps2dq per 128-bit half; a directed RC re-runs the
            // instruction in the interpreter)
            (Op::Cvtps2dq(false), Operand::Xmm(dn), _) if self.cfg.native_forms => {
                let p = self.rc_not_nearest();
                let b0 = self.src_lo(&s, 16, addr);
                let r1 = if w256 {
                    let b1 = self.src_hi(&s, addr);
                    let r = self.ytmp();
                    self.cvt_ps2dq(false, r, b1);
                    Some(r)
                } else {
                    None
                };
                self.cvt_ps2dq(false, dn as V, b0);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
                self.escape(addr, i, &[p], None);
            }
            // VDPPS x/ymm (per 128-bit half) and VDPPD xmm: Tr::dp; a NaN sum in either half
            // re-runs the instruction in the interpreter (Config::native_forms)
            (Op::Dp(dbl), Operand::Xmm(dn), _) if self.cfg.native_forms && !self.cfg.exact_de => {
                let b0 = self.src_lo(&s, 16, addr);
                let hi = w256.then(|| (self.hi(i.vreg), self.src_hi(&s, addr)));
                let mut ps = vec![self.dp(dbl, imm, VT, i.vreg as V, b0)];
                let r1 = match hi {
                    Some((a1, b1)) => {
                        let r = self.ytmp();
                        ps.push(self.dp(dbl, imm, r, a1, b1));
                        Some(r)
                    }
                    None => None,
                };
                self.a.vmov(dn as V, VT);
                match r1 {
                    Some(r) => self.st_hi(r, dn),
                    None => self.zero_hi(dn),
                }
                self.escape(addr, i, &ps, None);
            }
            _ if lane_ok(i, self.cfg.native_forms, self.cfg.avxq & AVXQ_FORMS != 0)
                && matches!(d, Operand::Xmm(_)) =>
            {
                return self.lanes(addr, i, live);
            }
            _ => return false,
        }
        true
    }

    /// The source's low 128 bits (`size`-byte memory loaded into a pool register) as a
    /// register.
    fn src_lo(&mut self, s: &Operand, size: u8, addr: u64) -> V {
        match *s {
            Operand::Xmm(n) => n as V,
            Operand::Mem(m) => {
                let t = self.ytmp();
                self.vld(size, t, &m, false, addr);
                t
            }
            _ => self.ytmp(),
        }
    }

    /// The source's upper 128 bits in a register (read only).
    fn src_hi(&mut self, s: &Operand, addr: u64) -> V {
        match *s {
            Operand::Xmm(n) => self.hi(n),
            Operand::Mem(m) => {
                let t = self.ytmp();
                self.vld(16, t, &plus(&m, 16, 16), false, addr);
                t
            }
            _ => self.ytmp(),
        }
    }

    /// Source low (and optional high) 128-bit registers, using a single `vld256` for 256-bit
    /// memory operands.
    fn src_pair(&mut self, s: &Operand, w256: bool, addr: u64) -> (V, Option<V>) {
        if self.cfg.avx2_fast
            && w256
            && let Operand::Mem(m) = *s
        {
            let (t0, t1) = (self.ytmp(), self.ytmp());
            self.vld256(t0, t1, &m, false, true, addr);
            (t0, Some(t1))
        } else {
            let b0 = self.src_lo(s, 16, addr);
            (b0, w256.then(|| self.src_hi(s, addr)))
        }
    }

    /// `vd` = the low `e`-byte element of `vn` in every lane.
    fn bcast(&mut self, e: u8, vd: V, vn: V) {
        if e == 4 {
            self.a.dup_s(vd, vn, 0);
        } else {
            if vd != vn {
                self.a.vmov(vd, vn);
            }
            self.a.ins(8, vd, 1, vd, 0);
        }
    }

    /// VADD/VSUB/VMUL/VDIVPS/PD: the legacy translation's arithmetic, DE check and x86 NaN
    /// results, with one NaN check for both lanes (the out-of-line fixup does each lane).
    fn fp_packed(&mut self, addr: u64, i: &Inst, op: FpOp, dbl: bool, dn: u8) {
        let s = i.ops[1];
        let w256 = i.vex == 2;
        // every memory operand first
        let b0 = self.src_lo(&s, 16, addr);
        let hi = w256.then(|| (self.hi(i.vreg), self.src_hi(&s, addr)));
        let a0 = i.vreg as V;
        let div = op == FpOp::Div;
        self.de_check(dbl, false, &[a0, b0], false, div);
        if let Some((a1, b1)) = hi {
            self.de_check(dbl, false, &[a1, b1], false, div);
        }
        let arith = |a: &mut Asm, vd: V, x: V, y: V| match op {
            FpOp::Add => a.fadd_v(dbl, vd, x, y),
            FpOp::Sub => a.fsub_v(dbl, vd, x, y),
            FpOp::Mul => a.fmul_v(dbl, vd, x, y),
            _ => a.fdiv_v(dbl, vd, x, y),
        };
        arith(&mut self.a, VT, a0, b0);
        let r1 = hi.map(|(a1, b1)| {
            let r = self.ytmp();
            arith(&mut self.a, r, a1, b1);
            r
        });
        if self.cfg.exact_nan && self.defer_acc(dbl, VT, r1) {
            // (a deferred run: checked once at its end, 10.38)
        } else if self.cfg.exact_nan {
            let p = self.any_nan2(dbl, VT, r1);
            let ret = self.a.pos();
            match (hi, r1) {
                (Some((a1, b1)), Some(r)) => self.nan_slow2.push(NanSlow2 {
                    p,
                    ret,
                    dbl,
                    lo: (a0, b0),
                    hi: (a1, b1, r),
                }),
                _ => self.nan_slow.push((p, ret, dbl, Some(a0), b0)),
            }
        }
        self.a.vmov(dn as V, VT);
        match r1 {
            Some(r) => self.st_hi(r, dn),
            None => self.zero_hi(dn),
        }
    }

    /// `Config::avxq` (AVXQ_LANES, AVXQ_FORMS): a lane operation [`l3`] names as three-operand
    /// NEON straight into the destination and a fresh pool register, without first copying
    /// vvvv into a scratch register (as [`Tr::lanes`] does for the legacy translator's
    /// two-operand forms). Memory operands are loaded first; nothing can fault after them.
    /// False (nothing emitted) for other forms.
    fn lanes3(&mut self, addr: u64, i: &Inst) -> bool {
        let Some(k) = l3_with(
            i,
            self.cfg.avxq,
            self.cfg.vra,
            self.cfg.native_forms,
            self.cfg.avx2_fast,
        ) else {
            return false;
        };
        let [d, s, _] = i.ops;
        let Operand::Xmm(dn) = d else {
            debug_assert!(false, "lanes3: {i:?}");
            return false;
        };
        let shift = matches!(k, L3::Shift(..));
        if !shift && !matches!(s, Operand::Xmm(_) | Operand::Mem(_)) {
            debug_assert!(false, "lanes3: {i:?}");
            return false;
        }
        let w256 = i.vex == 2;
        if self.cfg.vra {
            return self.lanes3_vra(addr, i, k, dn, s, w256, shift);
        }
        // (Config::maddubs_keep: checked before anything of this instruction is emitted)
        let keep =
            (matches!(k, L3::Maddubs) && self.cfg.maddubs_keep).then(|| self.mb_take(addr, &s));
        let unary = matches!(k, L3::Abs(_));
        // every memory operand first
        let (b0, b1) = if shift {
            (VB, None)
        } else {
            self.src_pair(&s, w256, addr)
        };
        if matches!(k, L3::Maddubs) && !keep.is_some_and(|(lo, hi)| lo || hi) {
            self.a.movi_mask_2d(18, 0x55);
        }
        if matches!(k, L3::Pshufb) {
            self.a.movi_16b(19, 0x8f);
        }
        let a0 = i.vreg as V;
        // OPT-X64 Item 3(b): reuse `a1` (when `dn == i.vreg` and `a1` is solely held by `dn` and
        // unprotected) or `b1` (fresh memory load temp, or `sn == dn` sole unprotected holder) in
        // place instead of allocating a fresh `ytmp()`, avoiding unnecessary pool evictions and
        // 128-bit STLF stalls (e.g. a loop with 8 live 256-bit vectors in the pool).
        let sole_dn = |yc: &YCache, v: V| {
            yc.pool_index(v).is_some_and(|k| {
                yc.held[k] == 1 << (dn & 15) && yc.mm[k] == 0 && yc.protect & 1 << k == 0
            })
        };
        let fresh_tmp = |yc: &YCache, v: V| {
            yc.pool_index(v)
                .is_some_and(|k| yc.held[k] == 0 && yc.mm[k] == 0 && yc.protect & 1 << k == 0)
        };
        let hi = w256.then(|| {
            let a1 = if unary { VB } else { self.hi(i.vreg) };
            let t = if self.cfg.avx2_fast && !unary && dn == i.vreg && sole_dn(&self.yc, a1) {
                a1
            } else if self.cfg.avx2_fast
                && matches!(s, Operand::Mem(_))
                && let Some(b1) = b1
                && fresh_tmp(&self.yc, b1)
            {
                b1
            } else if self.cfg.avx2_fast
                && matches!(s, Operand::Xmm(sn) if sn == dn)
                && let Some(b1) = b1
                && sole_dn(&self.yc, b1)
            {
                b1
            } else {
                self.ytmp()
            };
            (a1, t)
        });
        if self.pool_exhausted.is_some() {
            return true;
        }
        if let (Some((a1, t)), Some(b1)) = (hi, b1.or(shift.then_some(VB))) {
            match keep {
                Some((_, have)) => self.maddubs_lane(t, a1, b1, 18, MB_HI, have),
                None => self.lane3(k, 1, t, a1, b1, 18),
            }
        }
        match keep {
            Some((have, _)) => self.maddubs_lane(dn as V, a0, b0, 18, MB_LO, have),
            None => self.lane3(k, 0, dn as V, a0, b0, 18),
        }
        match hi {
            Some((_, t)) => self.st_hi(t, dn),
            None => self.zero_hi(dn),
        }
        if let Some((_, had_hi)) = keep {
            self.mb_note(addr + i.len as u64, &s, dn, w256 || had_hi, None);
        }
        true
    }

    /// `Config::vra` path of [`Tr::lanes3`]: zero hardcoded `v18..v23` scratch; `maddubs_keep`
    /// only for register multipliers on a hit or confirmed 1-instruction lookahead, with dynamic
    /// evictable hint registers.
    #[allow(
        clippy::too_many_arguments,
        reason = "split out of lanes3 with its already-decoded operands"
    )]
    fn lanes3_vra(
        &mut self,
        addr: u64,
        i: &Inst,
        k: L3,
        dn: u8,
        s: Operand,
        w256: bool,
        shift: bool,
    ) -> bool {
        let unary = matches!(k, L3::Abs(_));
        // For Maddubs with a register multiplier under maddubs_keep: enter MbKeep only if
        // mb_take hits, or 1-inst lookahead confirms the next instruction is a matching VEX
        // Pmaddubsw and enough unprotected pool slots exist.
        let mut keep_vra: Option<(bool, bool, MbRegs)> = None;
        if matches!(k, L3::Maddubs)
            && self.cfg.maddubs_keep
            && let Operand::Xmm(b_num) = s
        {
            if let Some((lo_h, hi_h, mut r)) = self.mb_take_vra(addr, &s) {
                self.yc.pin_reg(r.mask);
                self.yc.pin_reg(r.lo.0);
                self.yc.pin_reg(r.lo.1);
                if let Some((h0, h1)) = r.hi {
                    self.yc.pin_reg(h0);
                    self.yc.pin_reg(h1);
                }
                if w256 && r.hi.is_none() {
                    r.hi = Some((self.ytmp(), self.ytmp()));
                }
                keep_vra = Some((lo_h, hi_h, r));
            } else if self.next_maddubs == Some(b_num) && dn != b_num && self.mb_paths_ok() {
                // Fault exactness: register-operand VPMADDUBSW has `keeps_dirty == true` and
                // `ywb_raises == false` (`yc.protect == 0`) and emits only integer NEON + `[ST]`
                // stores, which cannot fault. Allowing dirty-slot eviction when `unbusy >= need`
                // and `clean >= min_clean` is therefore fault-exact: `ytmp()` -> `yalloc()` stores
                // any evicted dirty half to `[ST]` and clears its dirty bit before reuse, keeping
                // `CpuState` exact at the next instruction boundary. Touch `b_num` and `i.vreg`
                // first (moving them to MRU in the LRU and setting `yc.pinned` in `YCache::touch`)
                // so `yalloc()` never evicts this instruction's own inputs; safety comes from
                // `unbusy >= need` (at most `need` touches/allocations follow the check, so
                // nothing handed out in this instruction is evicted).
                let blocked = if self.yc.low_blocked {
                    self.yc.low_mask()
                } else {
                    0
                };
                let busy = self.yc.reserved | self.yc.protect | self.yc.pinned | blocked;
                let unbusy = (0..self.yc.len).filter(|&k| busy & (1 << k) == 0).count();
                let clean = (0..self.yc.len)
                    .filter(|&k| {
                        busy & (1 << k) == 0
                            && (self.yc.held[k] & self.yc.dirty) == 0
                            && (self.yc.mm[k] & self.yc.mm_dirty) == 0
                    })
                    .count();
                let need = if w256 { 8 } else { 4 };
                let min_clean = if w256 { 3 } else { 1 };
                if unbusy >= need && clean >= min_clean {
                    if w256 {
                        if let Some(k) = self.yc.find(b_num) {
                            self.yc.touch(k);
                        }
                        if let Some(k) = self.yc.find(i.vreg) {
                            self.yc.touch(k);
                        }
                    }
                    let mask = self.ytmp();
                    self.a.movi_mask_2d(mask, 0x55);
                    let lo = (self.ytmp(), self.ytmp());
                    let hi = w256.then(|| (self.ytmp(), self.ytmp()));
                    keep_vra = Some((false, false, MbRegs { mask, lo, hi }));
                }
            }
        }
        // every memory operand first
        let (b0, b1) = if shift {
            (VB, None)
        } else {
            let b0 = self.src_lo(&s, 16, addr);
            let b1 = w256.then(|| {
                if keep_vra.is_some_and(|(_, hi_h, _)| hi_h) {
                    VB
                } else {
                    self.src_hi(&s, addr)
                }
            });
            (b0, b1)
        };
        let madd_mask = if matches!(k, L3::Maddubs) && keep_vra.is_none() {
            let m = self.ytmp();
            self.a.movi_mask_2d(m, 0x55);
            m
        } else {
            0
        };
        let a0 = i.vreg as V;
        let hi = w256.then(|| {
            let a1 = if unary { VB } else { self.hi(i.vreg) };
            let inplace = !unary
                && self.yc.pool_index(a1).is_some_and(|k| {
                    (self.yc.protect | self.yc.reserved) & 1 << k == 0
                        && self.yc.mm[k] == 0
                        && self.yc.held[k] == 1 << (dn & 15)
                });
            let t = if inplace {
                #[cfg(debug_assertions)]
                self.yc.mark_handed_out(a1);
                if counted() {
                    VRA_INPLACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                a1
            } else {
                self.ytmp()
            };
            (a1, t)
        });
        if self.pool_exhausted.is_some() {
            return true;
        }
        if let (Some((a1, t)), Some(b1)) = (hi, b1.or(shift.then_some(VB))) {
            match keep_vra {
                Some((_, have, r)) if r.hi.is_some() => {
                    self.maddubs_lane(t, a1, b1, r.mask, r.hi.unwrap(), have);
                }
                _ => self.lane3(k, 1, t, a1, b1, madd_mask),
            }
        }
        match keep_vra {
            Some((have, _, r)) => {
                self.maddubs_lane(dn as V, a0, b0, r.mask, r.lo, have);
            }
            None => self.lane3(k, 0, dn as V, a0, b0, madd_mask),
        }
        match hi {
            Some((_, t)) => self.st_hi(t, dn),
            None => self.zero_hi(dn),
        }
        if let Some((_, had_hi, r)) = keep_vra {
            self.mb_note(addr + i.len as u64, &s, dn, w256 || had_hi, Some(r));
        }
        true
    }

    /// `Config::vra` version of [`Tr::mb_take`]: returns `(lo, hi, regs)` on hit, or `None` on
    /// miss.
    fn mb_take_vra(&mut self, addr: u64, s: &Operand) -> Option<(bool, bool, MbRegs)> {
        let p = self.mbk.take()?;
        let Operand::Xmm(n) = *s else { return None };
        let regs = p.regs?;
        if p.b == n
            && p.next == addr
            && (self.cfg.maddubs_keep_wide || p.end == self.a.code.len())
            && self.mb_paths_ok()
            && self.xjoin.binary_search(&addr).is_err()
        {
            if (p.lo || p.hi) && counted() {
                MADDKEEP_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Some((p.lo, p.hi, regs))
        } else {
            None
        }
    }

    /// `Config::maddubs_keep_wide`: before instruction `addr` in `Tr::one` (before `ywb_begin`),
    /// drop kept multiplier halves if anything outside `Tr::one` emitted code, control skipped
    /// past `p.next`, or `addr` is a join.
    pub(super) fn mb_enter(&mut self, addr: u64) {
        if let Some(p) = self.mbk
            && (p.next != addr
                || p.end != self.a.code.len()
                || self.xjoin.binary_search(&addr).is_ok())
        {
            self.mbk = None;
        }
    }

    /// `Config::maddubs_keep_wide`: advance `p.end` past pure GPR/store prologue work
    /// (`f2_canon`, `ywb_begin`, `yflush`, `mflush`) that writes no vector registers and makes
    /// no calls.
    pub(super) fn mb_sync_end(&mut self) {
        if let Some(mut p) = self.mbk {
            p.end = self.a.code.len();
            self.mbk = Some(p);
        }
    }

    /// `Config::maddubs_keep_wide`: after instruction `i` in `Tr::one`, keep the multiplier
    /// halves alive when `i` neither called out nor touched `v17, v18, v20, v22, v23` or `YMM[b]`.
    pub(super) fn mb_step(&mut self, next: u64, i: &Inst, called: bool) {
        let Some(mut p) = self.mbk else {
            return;
        };
        if called {
            self.mbk = None;
            return;
        }
        // (already updated by `mb_note` on this VPMADDUBSW)
        if p.next == next {
            return;
        }
        if self.mb_paths_ok()
            && mb_preserves(
                i,
                p.b,
                self.cfg.avxq,
                self.cfg.vra,
                self.cfg.native_forms,
                self.cfg.avx2_fast,
            )
        {
            p.next = next;
            p.end = self.a.code.len();
            self.mbk = Some(p);
        } else {
            self.mbk = None;
        }
    }

    /// `Config::maddubs_keep`: which of the multiplier's kept halves ([`MbKeep`]) the
    /// PMADDUBSW at `addr` with multiplier `s` may use (low, high): the last instruction was
    /// a PMADDUBSW with the same register multiplier, right before this one on its straight
    /// path (`addr` no join, `Tr::xjoin`), and nothing was emitted since (or, with
    /// `Config::maddubs_keep_wide`, only non-clobbering instructions ran since). Forgets them.
    pub(super) fn mb_take(&mut self, addr: u64, s: &Operand) -> (bool, bool) {
        let p = self.mbk.take();
        match (p, *s) {
            (Some(p), Operand::Xmm(n))
                if p.b == n
                    && p.next == addr
                    && (self.cfg.maddubs_keep_wide || p.end == self.a.code.len())
                    && self.mb_paths_ok()
                    && self.xjoin.binary_search(&addr).is_err() =>
            {
                if (p.lo || p.hi) && counted() {
                    MADDKEEP_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                (p.lo, p.hi)
            }
            _ => (false, false),
        }
    }

    /// `Config::maddubs_keep`: after a PMADDUBSW with multiplier `s` into XMM `dn`, what
    /// it leaves for the instruction at `next` (none for a memory multiplier, or one it wrote).
    fn mb_note(&mut self, next: u64, s: &Operand, dn: u8, hi: bool, regs: Option<MbRegs>) {
        self.mbk = match *s {
            Operand::Xmm(b) if b != dn && self.mb_paths_ok() => Some(MbKeep {
                b,
                lo: true,
                hi,
                end: self.a.code.len(),
                next,
                regs,
            }),
            _ => None,
        };
    }

    /// `Config::maddubs_keep` keeps the halves only in the block's own pass of straight-line
    /// tier-1 code whose joins `Tr::xjoin` lists (Config::shuf_single): no region, replayed
    /// run or x87 screen.
    fn mb_paths_ok(&self) -> bool {
        self.cfg.shuf_single
            && self.ymain
            && self.rg.is_none()
            && self.defer.is_none()
            && self.x87_scr.is_none()
    }

    /// One 128-bit lane of PMADDUBSW under `Config::maddubs_keep`: `vd` = `a`'s unsigned bytes
    /// times `b`'s signed ones, adjacent products added with signed saturation (each product
    /// fits 16 bits). `b`'s even and odd bytes sign-extended into `(be, bo)` first unless
    /// `have` (they hold them already); the 0x00ff mask in `mask`; `vd` written last.
    pub(super) fn maddubs_lane(
        &mut self,
        vd: V,
        a: V,
        b: V,
        mask: V,
        (be, bo): (V, V),
        have: bool,
    ) {
        let (t_odd, t_even) = if self.cfg.vra { (VT, VB) } else { (19, 21) };
        let x = &mut self.a;
        if !have {
            x.shl_v(2, be, b, 8);
            x.sshr_v(2, be, be, 8);
            x.sshr_v(2, bo, b, 8);
        }
        x.ushr_v(2, t_odd, a, 8);
        x.vmul(1, t_odd, t_odd, bo);
        x.vand(t_even, a, mask);
        x.vmul(1, t_even, t_even, be);
        x.sqadd(1, vd, t_even, t_odd);
    }

    /// One 128-bit lane (`lane` 0 or 1) of [`Tr::lanes3`]: `vd = f(a, b)`, `vd` written last
    /// (it may be `a` or `b`); scratch VT, VB (and v19..v21 when `!cfg.vra`; `mask`: PMADDUBSW's
    /// 0x00ff mask).
    fn lane3(&mut self, k: L3, lane: u32, vd: V, a: V, b: V, mask: V) {
        if self.pool_exhausted.is_some() {
            return;
        }
        let vra = self.cfg.vra;
        let x = &mut self.a;
        let mv = |x: &mut Asm, vd: V, vn: V| {
            if vd != vn {
                x.vmov(vd, vn);
            }
        };
        match k {
            L3::Vvv(f, sz) => f(x, sz, vd, a, b),
            L3::Logic(f) => f(x, vd, a, b),
            L3::AndN => x.vbic(vd, b, a),
            L3::Abs(sz) => x.abs_v(sz, vd, b),
            L3::Shift(kind, w, n) => {
                let bits = w as u32 * 8;
                match kind {
                    0 | 2 if n >= bits => x.vzero(vd),
                    0 | 2 if n == 0 => mv(x, vd, a),
                    0 => x.ushr_v(w, vd, a, n),
                    2 => x.shl_v(w, vd, a, n),
                    1 => match n.min(bits - 1) {
                        0 => mv(x, vd, a),
                        n => x.sshr_v(w, vd, a, n),
                    },
                    3 | 4 if n >= 16 => x.vzero(vd),
                    3 | 4 if n == 0 => mv(x, vd, a),
                    3 => {
                        x.vzero(VT);
                        x.ext(vd, a, VT, n);
                    }
                    _ => {
                        x.vzero(VT);
                        x.ext(vd, VT, a, 16 - n);
                    }
                }
            }
            L3::Mulhrs => {
                let t = if vra {
                    assert!(a != VB && b != VB && vd != VB);
                    VB
                } else {
                    19
                };
                x.mull(true, false, 1, VT, a, b);
                x.mull(true, true, 1, t, a, b);
                x.rshrn_h(false, vd, VT, 15);
                x.rshrn_h(true, vd, t, 15);
            }
            L3::MulHi(signed) => {
                let t = if vra {
                    assert!(a != VB && b != VB && vd != VB);
                    VB
                } else {
                    19
                };
                x.mull(signed, false, 1, VT, a, b);
                x.mull(signed, true, 1, t, a, b);
                x.uzp2(1, vd, VT, t);
            }
            L3::Maddwd => {
                let t = if vra {
                    assert!(a != VB && b != VB && vd != VB);
                    VB
                } else {
                    19
                };
                x.mull(true, false, 1, VT, a, b);
                x.mull(true, true, 1, t, a, b);
                x.addp(2, vd, VT, t);
            }
            L3::Sad => {
                x.abd(false, 0, VT, a, b);
                x.addlp(false, 0, VT, VT);
                x.addlp(false, 1, VT, VT);
                x.addlp(false, 2, vd, VT);
            }
            // the unsigned even bytes of a (AND 0x00ff) times the signed even bytes of b (SHL,
            // SSHR #8), the odd ones by USHR/SSHR #8: each product fits 16 bits; SQADD
            L3::Maddubs if vra => {
                assert!(a != VB && b != VB && vd != VB && vd != mask);
                x.ushr_v(2, VT, a, 8);
                x.sshr_v(2, VB, b, 8);
                x.vmul(1, VT, VT, VB);
                x.shl_v(2, VB, b, 8);
                x.sshr_v(2, VB, VB, 8);
                // b is dead; vand reads a before overwriting vd (safe even if vd == a or vd == b).
                x.vand(vd, a, mask);
                x.vmul(1, vd, vd, VB);
                x.sqadd(1, vd, vd, VT);
            }
            L3::Maddubs => {
                x.ushr_v(2, 19, a, 8);
                x.sshr_v(2, 20, b, 8);
                x.vmul(1, 19, 19, 20);
                x.shl_v(2, 20, b, 8);
                x.sshr_v(2, 20, 20, 8);
                x.vand(21, a, mask);
                x.vmul(1, 21, 21, 20);
                x.sqadd(1, vd, 21, 19);
            }
            L3::Blend(e, imm) => {
                let per = 16 / e as u32;
                let sel = if e == 2 { imm } else { imm >> (per * lane) };
                let mut bytes = 0u32;
                for el in 0..per {
                    if sel >> el & 1 != 0 {
                        bytes |= ((1 << e) - 1) << (el * e as u32);
                    }
                }
                let (lo, hi8) = (bytes & 0xff, bytes >> 8);
                let m = if vd != a && vd != b { vd } else { VT };
                x.movi_mask_2d(m, lo);
                if hi8 != lo {
                    x.movi_mask_2d(VB, hi8);
                    x.ins(8, m, 1, VB, 0);
                }
                if m == vd {
                    x.bsl(vd, b, a);
                } else if vd == a {
                    x.bit(vd, b, VT);
                } else {
                    x.bif(vd, a, VT);
                }
            }
            L3::Alignr(n) => match n {
                0 => mv(x, vd, b),
                1..16 => x.ext(vd, b, a, n),
                16 => mv(x, vd, a),
                17..32 => {
                    x.vzero(VT);
                    x.ext(vd, a, VT, n - 16);
                }
                _ => x.vzero(vd),
            },
            L3::Pack(sz, unsigned) => {
                let dst = if vd == b { VT } else { vd };
                if unsigned {
                    x.sqxtun(sz, false, dst, a);
                    x.sqxtun(sz, true, dst, b);
                } else {
                    x.sqxtn(sz, false, dst, a);
                    x.sqxtn(sz, true, dst, b);
                }
                if dst != vd {
                    x.vmov(vd, dst);
                }
            }
            L3::Pshufb => {
                if vra {
                    x.movi_16b(VT, 0x8f);
                    x.vand(VT, b, VT);
                } else {
                    // 0x8f mask hoisted into v19 by lanes3; TBL returns 0 for indices >= 16
                    x.vand(VT, b, 19);
                }
                x.tbl1(vd, a, VT);
            }
            L3::Psign(sz) => {
                if vra {
                    assert!(a != VB && b != VB && vd != VB);
                    if vd != a {
                        x.cmlt0_v(sz, VT, b);
                        x.cmeq0_v(sz, VB, b);
                        x.neg_v(sz, vd, a);
                        x.bif(vd, a, VT);
                        x.vbic(vd, vd, VB);
                    } else {
                        x.cmlt0_v(sz, VT, b);
                        x.neg_v(sz, VB, a);
                        x.bit(vd, VB, VT);
                        if b != a {
                            x.cmeq0_v(sz, VB, b);
                            x.vbic(vd, vd, VB);
                        }
                    }
                } else {
                    x.cmlt0_v(sz, 19, b);
                    x.cmeq0_v(sz, 21, b);
                    x.neg_v(sz, VT, a);
                    x.bif(VT, a, 19);
                    x.vbic(vd, VT, 21);
                }
            }
            L3::Phadd(sz, kind) => {
                if kind == 0 {
                    x.addp(sz, vd, a, b);
                } else {
                    let t = if vra {
                        assert!(a != VB && b != VB && vd != VB);
                        VB
                    } else {
                        19
                    };
                    x.uzp1(sz, VT, a, b);
                    x.uzp2(sz, t, a, b);
                    match kind {
                        1 => x.sqadd(sz, vd, VT, t),
                        3 => x.sqsub(sz, vd, VT, t),
                        _ => x.vsub(sz, vd, VT, t),
                    }
                }
            }
        }
    }

    /// A lane operation through the legacy translation (see the module comment).
    fn lanes(&mut self, addr: u64, i: &Inst, live: u64) -> bool {
        let [d, s, third] = i.ops;
        let Operand::Xmm(dn) = d else { return false };
        let w256 = i.vex == 2;
        let un = unary(i.op);
        let shift_by_count = matches!(i.op, Op::Pi(Pi::ShlV(_) | Pi::ShrV(_) | Pi::SarV(_)));
        // every memory operand first
        let src0 = match s {
            Operand::Xmm(n) => Operand::Xmm(n),
            Operand::Mem(m) if m.size >= 16 => {
                let t = self.ytmp();
                self.vld(16, t, &m, false, addr);
                Operand::Xmm(t as u8)
            }
            o => o,
        };
        let src1 = if w256 {
            match s {
                _ if shift_by_count => src0,
                Operand::Xmm(n) => Operand::Xmm(self.hi(n) as u8),
                Operand::Mem(m) => {
                    let t = self.ytmp();
                    self.vld(16, t, &plus(&m, 16, 16), false, addr);
                    Operand::Xmm(t as u8)
                }
                o => o,
            }
        } else {
            N
        };
        // lane 1 into a1 (a copy of vvvv's upper half), stored after lane 0. A small memory
        // source (scalar, m64 half moves, VCVTSI2SS m) is loaded by the legacy code itself,
        // into r with vvvv's value, so the destination changes only after the load.
        let mut a1 = None;
        if w256 {
            let t = self.ytmp();
            if !un {
                self.ld_hi(t, i.vreg);
            }
            // (VSHUFPD: lane 1 takes imm8 bits 2..3)
            let th1 = match (i.op, third) {
                (Op::Shufpd, Operand::Imm(v)) => Operand::Imm(v >> 2),
                (_, o) => o,
            };
            if !self.sse(addr, &legacy(i, [Operand::Xmm(t as u8), src1, th1]), live) {
                return false;
            }
            a1 = Some(t);
        }
        // lane 0. With `Config::fp_exceptions`, an operation that can raise an SSE exception
        // changes the destination only after the point where it can trap or exit (a trap or exit
        // must find the destination as before the instruction): packed MIN and MAX read vvvv
        // in place (`Tr::lane_a`; the legacy translation writes the destination last), the
        // others are computed into a temporary first. Operations that raise none copy vvvv
        // into the destination first, as without the switch.
        let fpx = self.cfg.fp_exceptions != crate::fpx::Switch::Off;
        let ok = if un || dn == i.vreg {
            self.sse(addr, &legacy(i, [Operand::Xmm(dn), src0, third]), live)
        } else if fpx && matches!(i.op, Op::Fp(FpOp::Min | FpOp::Max, FpTy::Ps | FpTy::Pd)) {
            self.lane_a = Some(i.vreg as V);
            let ok = self.sse(addr, &legacy(i, [Operand::Xmm(dn), src0, third]), live);
            self.lane_a = None;
            ok
        } else if src0 != Operand::Xmm(dn)
            && !matches!(src0, Operand::Mem(_))
            && !(fpx && raises(i.op))
        {
            self.a.vmov(dn as V, i.vreg as V);
            self.sse(addr, &legacy(i, [Operand::Xmm(dn), src0, third]), live)
        } else {
            let r = self.ytmp();
            self.a.vmov(r, i.vreg as V);
            let ok = self.sse(addr, &legacy(i, [Operand::Xmm(r as u8), src0, third]), live);
            self.a.vmov(dn as V, r);
            ok
        };
        // (lane_ok lists only forms the legacy translator takes; were one refused here after
        // lane 1 and the copy of vvvv, the helper that follows would still be exact: the
        // destination is not a source on these paths)
        match a1 {
            Some(t) => self.st_hi(t, dn),
            None => self.zero_hi(dn),
        }
        ok
    }

    /// FMA3: FMLA/FMLS (FMADD family for scalars) into scratch registers. A NaN addend (in any
    /// lane) takes the interpreter before any arithmetic: Arm's FMA raises IOC for
    /// inf * 0 + QNaN where x86 raises nothing, and nothing else differs in the flags. A NaN in
    /// any result lane (NaN operands, inf * 0, inf - inf: x86's propagation and default NaN
    /// differ from Arm's) re-runs the instruction in the interpreter instead of writing the
    /// results; the flags the arithmetic raised then are x86's too.
    fn fma(&mut self, addr: u64, i: &Inst, k: FmaK, order: u8, ty: FpTy, dn: u8) -> bool {
        if matches!(k, FmaK::Maddsub | FmaK::Msubadd) {
            return false;
        }
        let dbl = matches!(ty, FpTy::Pd | FpTy::Sd);
        let scalar = matches!(ty, FpTy::Ss | FpTy::Sd);
        let esz = if dbl { 8 } else { 4 };
        let w256 = i.vex == 2 && !scalar;
        let s = i.ops[1];
        // every memory operand first
        let x3 = self.src_lo(&s, if scalar { esz } else { 16 }, addr);
        let hi = w256.then(|| {
            let b1 = self.src_hi(&s, addr);
            (self.hi(dn), self.hi(i.vreg), b1)
        });
        let (x1, x2) = (dn as V, i.vreg as V);
        let pick = |x1: V, x2: V, x3: V| match order {
            132 => (x1, x3, x2),
            213 => (x2, x1, x3),
            _ => (x2, x3, x1),
        };
        let neg_p = matches!(k, FmaK::Nmadd | FmaK::Nmsub);
        let neg_c = matches!(k, FmaK::Msub | FmaK::Nmsub);
        let (a, b, c) = pick(x1, x2, x3);
        let hi3 = hi.map(|(c1, a1, b1)| pick(c1, a1, b1));
        let mut nan = Vec::new();
        // VFMADD231 / VFNMADD231 packed (the accumulator is the destination): accumulated in
        // place, so a chain of them waits on the FMAs only. The destination's old low half
        // goes to VT first, for the escape (both of its branches); its upper-half copy is
        // changed in place when no other register shares it (the state in memory still holds
        // the old value, and the escape reloads the copies from the state the helper leaves).
        // (not with exact_de: DE is decided from the original operands after the last NaN
        // branch, which an in-place FMA has overwritten by then)
        let inplace = !scalar && order == 231 && !neg_c && !self.cfg.exact_de;
        if inplace {
            self.a.vmov(VT, c);
        }
        // the addend: a NaN in any of its lanes goes to the interpreter
        if scalar {
            self.a.fcmp_s(dbl, c, c);
            nan.push(self.a.bcond_fwd(Cond::Vs));
        } else {
            nan.push(self.any_nan2(dbl, c, hi3.map(|h| h.2)));
        }
        // DE (exact_de) only on the fast path, after the last NaN branch and before any write:
        // the interpreter decides it on an escape (inf * 0 with a denormal addend raises IE
        // and no DE there)
        let de = |t: &mut Self| {
            if let Some((a1, b1, c1)) = hi3 {
                t.de_check(dbl, false, &[a1, b1, c1], false, false);
            }
            t.de_check(dbl, scalar, &[a, b, c], false, false);
        };
        let mut restore = None;
        let r1 = hi3.map(|(a1, b1, c1)| {
            // (Config::ywb: never a copy the state record names, whose value the state lacks)
            let only_dn = self.yc.pool_index(c1).is_some_and(|k| {
                self.yc.held[k] == 1 << (dn & 15) && self.yc.protect & 1 << k == 0
            });
            let r = if inplace && only_dn {
                #[cfg(debug_assertions)]
                self.yc.mark_handed_out(c1);
                c1
            } else {
                let r = self.ytmp();
                self.a.vmov(r, c1);
                r
            };
            if neg_c {
                self.a.fneg_v(dbl, r, r);
            }
            if neg_p {
                self.a.fmls_v(dbl, r, a1, b1);
            } else {
                self.a.fmla_v(dbl, r, a1, b1);
            }
            r
        });
        if scalar {
            let kk = match (neg_p, neg_c) {
                (false, false) => 0,
                (true, false) => 1,
                (true, true) => 2,
                (false, true) => 3,
            };
            self.a.fma_s(kk, dbl, VT, a, b, c);
            self.a.fcmp_s(dbl, VT, VT);
            nan.push(self.a.bcond_fwd(Cond::Vs));
            de(self);
            self.a.ins(esz, dn as V, 0, VT, 0);
            self.zero_hi(dn);
        } else if inplace {
            // (c is the destination's register, its old value in VT)
            restore = Some((c, VT));
            if neg_p {
                self.a.fmls_v(dbl, c, a, b);
            } else {
                self.a.fmla_v(dbl, c, a, b);
            }
            nan.push(self.any_nan2(dbl, c, r1));
        } else {
            self.fma_v(dbl, VT, a, b, c, neg_p, neg_c);
            nan.push(self.any_nan2(dbl, VT, r1));
            de(self);
            self.a.vmov(dn as V, VT);
        }
        if !scalar {
            match r1 {
                Some(r) => self.st_hi(r, dn),
                None => self.zero_hi(dn),
            }
        }
        self.escape(addr, i, &nan, restore);
        true
    }

    /// `vd` = ±(a * b) ± c with one rounding (vd distinct from a, b, c).
    #[allow(
        clippy::too_many_arguments,
        reason = "one fused multiply-add: precision, destination, three sources and two negations"
    )]
    fn fma_v(&mut self, dbl: bool, vd: V, a: V, b: V, c: V, neg_p: bool, neg_c: bool) {
        if neg_c {
            self.a.fneg_v(dbl, vd, c);
        } else {
            self.a.vmov(vd, c);
        }
        if neg_p {
            self.a.fmls_v(dbl, vd, a, b);
        } else {
            self.a.fmla_v(dbl, vd, a, b);
        }
    }

    /// The out-of-line x86 NaN results of a 256-bit [`Tr::fp_packed`]: lane 0 in VT, lane 1
    /// in `hi.2`, each fixed from its operands (VB keeps lane 0's meanwhile).
    pub(super) fn nan_fixup2(&mut self, n: &NanSlow2, sc: [V; 5]) {
        self.nan_fixup_with(n.dbl, Some(n.lo.0), n.lo.1, sc);
        self.a.vmov(VB, VT);
        self.a.vmov(VT, n.hi.2);
        self.nan_fixup_with(n.dbl, Some(n.hi.0), n.hi.1, sc);
        self.a.vmov(n.hi.2, VT);
        self.a.vmov(VT, VB);
    }
}

/// A 256-bit packed operation's NaN fixup ([`Tr::nan_fixup2`]): the B.VS position, where it
/// resumes, double lanes, lane 0's operands (result in VT), lane 1's operands and result.
pub(super) struct NanSlow2 {
    pub p: usize,
    pub ret: usize,
    pub dbl: bool,
    pub lo: (V, V),
    pub hi: (V, V, V),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn victim_returns_none_when_all_pool_slots_unavailable() {
        for vra in [false, true] {
            let mut yc = YCache::new(vra);
            yc.pinned = (1u16 << yc.len) - 1;
            assert_eq!(yc.victim(), None, "vra={vra}: all pinned must return None");

            let mut yc = YCache::new(vra);
            yc.reserved = (1u16 << yc.len) - 1;
            assert_eq!(
                yc.victim(),
                None,
                "vra={vra}: all reserved must return None"
            );
        }

        // Under VRA with low_blocked, blocking v18..v23 and pinning v24..v31 also yields None.
        let mut yc = YCache::new(true);
        yc.low_blocked = true;
        yc.pinned = ((1u16 << yc.len) - 1) & !yc.low_mask();
        assert_eq!(yc.victim(), None);
    }
}
